//! Client side: drive a physical DualSense from the host's DualSense stream.
//!
//! Platform-free logic only; the app supplies HID I/O through [`HidIo`] (SDL3's
//! `SDL_hid_*` on the desktop) and calls [`Pad::poll`] from its pad thread. On USB the
//! pad's haptics/speaker play through its own audio device (the app does that), so
//! [`Pad`] only writes state reports; on Bluetooth it also paces the audio reports
//! (0x32 / 0x39) on a steady 10.667 ms-per-frame clock.
//!
//! Pacing, prebuffering, the ±3 % drift trim, the 8-frame FIFO and "state before
//! audio" follow ZerkSense5 `AudioBridge` / `DualSenseBt` (MIT).

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use super::bt_audio::{AudioReports, OpusFrame, SpeakerOut, SPEAKER_OPUS_LEN};
use super::haptics::{Frame, FRAME_BYTES};
use super::report::{
	parse_bt_input, scale_motor, BtInput, BtSeq, SetState, SET_STATE_USED, USB_INPUT_ID,
	USB_INPUT_LEN,
};
use super::rumble::HapticsRumble;
use super::wire::Ds5Transport;
use super::Ds5Features;

/// Minimal HID access to one physical pad. `buf[0]` is always the report id.
pub trait HidIo {
	/// Write an output report.
	fn write(&mut self, buf: &[u8]) -> io::Result<usize>;
	/// Read feature report `id` (`len` bytes incl. the id).
	fn get_feature(&mut self, id: u8, len: usize) -> io::Result<Vec<u8>>;
}

/// Feature reports read at connect, in this order (ZerkSense5 / DS5Dongle), with their
/// sizes. Reading 0x05 (calibration) is also what moves a BT pad to full 0x31 reports.
pub const INIT_FEATURES: [(u8, usize); 4] = [(0x09, 20), (0x20, 64), (0x22, 64), (0x05, 41)];

/// Milliseconds per BT haptics frame (32 samples at 3 kHz).
const FRAME: Duration = Duration::from_micros(10_667);
/// FIFO bound, in frames; the oldest is dropped when full.
const MAX_QUEUED: usize = 8;
/// Least gap between two state writes (coalescing; games may write 0x02 at 1 kHz).
/// The pad-side buffer length byte of the BT audio reports while the session audio plays on
/// the headphones ([`Pad::set_headset_route`]); the byte is valid 16..=128 (default 48).
pub const HEADSET_BUFFER_LEN: u8 = 96;
const STATE_MIN_GAP: Duration = Duration::from_millis(4);
/// Least gap between two rumble-fallback updates (ZerkSense5 sends rumble ≤ 1 per 10 ms).
const FALLBACK_GAP: Duration = Duration::from_millis(10);

/// What a physical pad reported.
#[derive(Debug, PartialEq, Eq)]
pub enum PadInput {
	/// Input state in the USB 0x01 layout.
	State([u8; USB_INPUT_LEN]),
	/// One pad-mic Opus packet (BT only).
	Mic(Vec<u8>),
}

/// One host slot waiting to be played.
#[derive(Debug, Clone)]
struct Slot {
	haptics: Frame,
	speaker: Option<(SpeakerOut, OpusFrame)>,
	/// Carries the session's audio for the headset jack (`super::headset`), not the
	/// game's pad-speaker stream alone.
	session: bool,
}

/// Write counters, for the client's auto-degrade policy and the stats log.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PadStats {
	pub state_writes: u64,
	pub audio_writes: u64,
	pub write_errors: u64,
	/// Slots dropped because the FIFO was full (the BT link can't keep up).
	pub overflows: u64,
	/// Times the FIFO ran dry while playing (host stream late or lost).
	pub underruns: u64,
	/// Longest single write, in microseconds.
	pub max_write_us: u64,
}

/// A physical DualSense being driven by the host.
pub struct Pad {
	transport: Ds5Transport,
	features: Ds5Features,
	seq: BtSeq,
	audio: AudioReports,
	/// Two frames per report (0x39 / double 0x32): half the BT reports. Default on.
	pub double: bool,
	/// Slots buffered before playback starts, and the level the ±3 % trim steers to.
	/// Default 2 reports' worth (local bridge); a streaming client sets more to absorb
	/// network jitter ([`Pad::set_jitter_buffer`]).
	prebuffer: usize,
	/// FIFO bound in slots; the oldest is dropped when full.
	max_queued: usize,
	pending_state: Option<SetState>,
	last_state: Option<Instant>,
	fifo: VecDeque<Slot>,
	playing: bool,
	next_due: Option<Instant>,
	mic_dirty: bool,
	stats: PadStats,
	/// Longest write since the last [`Pad::take_window_max_write_us`].
	win_max_write_us: u64,
	/// Haptics shed: drive the classic rumble motors from the haptics energy.
	fallback: bool,
	fb: HapticsRumble,
	/// Last rumble the fallback wrote (None = the host's own rumble is in charge).
	fb_sent: Option<(u8, u8)>,
	fb_at: Option<Instant>,
	/// The game's own classic rumble, from the latest host state.
	host_rumble: (u8, u8),
	/// Headphones are in the pad's jack: speaker audio goes to block 0x16.
	headphones: bool,
	/// Jack routing to merge into the next state write (`SetState::merge_jack_route`).
	route_dirty: Option<bool>,
	/// The session's audio plays on the jack: keep the headphones unmuted.
	headset_route: bool,
	/// Silent slots in a row (all-zero haptics, no speaker audio).
	quiet_slots: u32,
	/// Releases to merge into the next state write ([`Pad::release`]).
	release: Release,
	/// Vibration strength `0..=3` (off/weak/medium/strong): the classic motors are scaled by
	/// `level`/3.
	rumble_level: u8,
}

/// What [`Pad::release`] still has to write. Kept apart from `pending_state` so a host state
/// that replaces the pending one before the next write cannot drop it.
#[derive(Clone, Copy, Debug, Default)]
struct Release {
	triggers: bool,
	rumble: bool,
	leds: bool,
}

/// Silent slots still sent after the last audible one (the pad's actuators settle
/// on zeros); after that silence is not written at all. A game that keeps the pad's
/// audio endpoint open streams zeros forever, and every 0x32/0x39 report costs BT
/// airtime shared with a Bluetooth headset on the same radio (audible crackle).
const QUIET_SLOTS: u32 = 8;

impl Pad {
	/// Open the pad: read its feature reports (returned so the client can forward them
	/// to the host as `Ds5Feature`), and on BT announce the mic state.
	pub fn open(
		io: &mut impl HidIo,
		transport: Ds5Transport,
		features: Ds5Features,
	) -> io::Result<(Self, Vec<(u8, Vec<u8>)>)> {
		let mut feats = Vec::new();
		for (id, len) in INIT_FEATURES {
			match io.get_feature(id, len) {
				Ok(f) => feats.push((id, f)),
				// 0x22 is undocumented; tolerate a pad that refuses it.
				Err(e) if id == 0x22 => tracing::debug!("ds5: feature 0x22 unavailable ({e})"),
				Err(e) => return Err(e),
			}
		}
		let mut pad = Self {
			transport,
			features,
			seq: BtSeq::default(),
			audio: AudioReports::default(),
			double: true,
			prebuffer: 4,
			max_queued: MAX_QUEUED,
			pending_state: None,
			last_state: None,
			fifo: VecDeque::new(),
			playing: false,
			next_due: None,
			mic_dirty: transport == Ds5Transport::Bt,
			stats: PadStats::default(),
			win_max_write_us: 0,
			fallback: false,
			fb: HapticsRumble::default(),
			fb_sent: None,
			fb_at: None,
			host_rumble: (0, 0),
			headphones: false,
			route_dirty: None,
			headset_route: false,
			quiet_slots: 0,
			release: Release::default(),
			rumble_level: 3,
		};
		pad.audio.mic = transport == Ds5Transport::Bt && features.mic;
		Ok((pad, feats))
	}

	/// Size the audio FIFO for a jittery source: start after `prebuffer` slots
	/// (10.667 ms each), steer to that level, drop beyond `max` slots.
	pub fn set_jitter_buffer(&mut self, prebuffer: usize, max: usize) {
		self.prebuffer = prebuffer.max(1);
		self.max_queued = max.max(self.prebuffer + 2);
	}

	pub fn stats(&self) -> PadStats {
		self.stats
	}

	/// The longest write since the last call (per-window maximum for auto-degrade).
	pub fn take_window_max_write_us(&mut self) -> u64 {
		std::mem::take(&mut self.win_max_write_us)
	}

	/// Haptics are off (shed or turned off): play the haptics stream as classic rumble
	/// instead (any transport, fed by [`Pad::feed_rumble_fallback`]; needs the `rumble`
	/// feature). Turning it off hands the motors back to the game.
	pub fn set_rumble_fallback(&mut self, on: bool) {
		if self.fallback != on {
			self.fallback = on;
			self.fb.reset();
		}
	}

	/// Feed one host haptics frame to the rumble fallback (call for every host slot,
	/// whichever way its audio is played).
	pub fn feed_rumble_fallback(&mut self, haptics: Option<&Frame>) {
		if self.fallback && self.features.rumble && !self.features.haptics {
			if let Some(h) = haptics {
				self.fb.feed(h, Instant::now());
			}
		}
	}

	/// Undo what the game left on the pad: `triggers` = both adaptive triggers off,
	/// `rumble` = both motors stopped, `leds` = neutral light bar, player LEDs and mute light
	/// off. Merged into the next state write (whatever host state is pending then).
	pub fn release(&mut self, triggers: bool, rumble: bool, leds: bool) {
		if !(triggers || rumble || leds) {
			return;
		}
		self.release.triggers |= triggers;
		self.release.rumble |= rumble;
		self.release.leds |= leds;
		if rumble {
			self.host_rumble = (0, 0);
			self.fb_sent = None;
		}
		self.pending_state.get_or_insert_with(SetState::default);
	}

	/// Vibration strength `0..=3` (off/weak/medium/strong). A change is written at once, so
	/// "off" also stops a rumble already running.
	pub fn set_rumble_level(&mut self, level: u8) {
		let level = level.min(3);
		if self.rumble_level == level {
			return;
		}
		self.rumble_level = level;
		if self.features.rumble && (self.host_rumble != (0, 0) || self.fb_sent.is_some()) {
			let (h, l) = self.host_rumble;
			let s = self.pending_state.get_or_insert_with(SetState::default);
			s.0[0] |= super::report::flag::B0_RUMBLE_EMULATION;
			s.0[2] = scale_motor(l, level);
			s.0[3] = scale_motor(h, level);
			// The fallback (if active) re-merges at the new level on the next poll.
			self.fb_sent = None;
		}
	}

	/// Change which features reach the pad (a setting changed, or auto-degrade).
	/// Turning triggers, rumble or LEDs off also releases what the game left in force
	/// (masking only stops new effects).
	pub fn set_features(&mut self, f: Ds5Features) {
		let was = self.features;
		self.release(
			was.triggers && !f.triggers,
			was.rumble && !f.rumble,
			was.leds && !f.leds,
		);
		let mic = self.transport == Ds5Transport::Bt && f.mic;
		if mic != self.audio.mic {
			self.audio.mic = mic;
			self.mic_dirty = true;
		}
		if !f.haptics && !f.speaker {
			// Only the headset jack's session audio may still flow.
			self.fifo.retain_mut(|s| {
				s.haptics = [0; FRAME_BYTES];
				s.session
			});
			if self.fifo.is_empty() {
				self.playing = false;
			}
		}
		self.features = f;
	}

	/// Headphones plugged into / pulled out of the pad's jack (debounced by the caller).
	/// Plugged: every speaker frame plays on the jack (block 0x16), like a real pad on a
	/// console, and the pad's audio routing moves to the headphones (written with the next
	/// state, `SetState::merge_jack_route`). Pulled out: routing back to the speaker, and
	/// queued session audio (meant for the headphones only) is dropped.
	pub fn set_headphones(&mut self, plugged: bool) {
		if self.headphones == plugged {
			return;
		}
		self.headphones = plugged;
		self.route_dirty = Some(plugged);
		if !plugged {
			self.drop_session_audio();
		}
	}

	/// The session's audio is (or is no longer) played on the jack.
	///
	/// While routed, the BT audio reports ask the pad for a deeper buffer
	/// ([`HEADSET_BUFFER_LEN`]): session audio comes over the network in bursts, and with the
	/// default depth the headphones crackled now and then over Bluetooth (heard on a PS5 host
	/// session, 2026-12-01; clean over USB and with the deeper buffer).
	pub fn set_headset_route(&mut self, on: bool) {
		if self.headset_route != on {
			self.headset_route = on;
			if on {
				// A state write unmutes the headphones and gives them a volume
				// (`unmute_headphones` in `poll`); a host that only sends its state on change
				// (a PS5 host) may send none for a long time.
				self.pending_state.get_or_insert_with(SetState::default);
			}
			self.audio.buffer_len = if on {
				HEADSET_BUFFER_LEN
			} else {
				super::bt_audio::DEFAULT_BUFFER_LEN
			};
			if !on {
				self.drop_session_audio();
			}
		}
	}

	fn drop_session_audio(&mut self) {
		self.fifo.retain_mut(|s| {
			if s.session {
				s.session = false;
				s.speaker = None;
			}
			s.speaker.is_some() || s.haptics != [0; FRAME_BYTES]
		});
	}

	/// Queue one headset slot (BT only): the host slot's haptics with the session audio
	/// (+ the game's pad-speaker audio) as one Opus frame for the jack. Unlike
	/// [`Pad::push_slot`] the audio does not depend on the `speaker` feature: the headset
	/// route has its own setting and is shed last.
	pub fn push_headset_slot(&mut self, haptics: Option<Frame>, opus: Option<Vec<u8>>) {
		if self.transport != Ds5Transport::Bt || !self.headset_route {
			return;
		}
		let haptics = if self.features.haptics { haptics } else { None };
		let speaker = opus.and_then(|v| {
			let mut f = [0u8; SPEAKER_OPUS_LEN];
			let n = v.len().min(SPEAKER_OPUS_LEN);
			f[..n].copy_from_slice(&v[..n]);
			(n > 0).then_some((SpeakerOut::Headphone, f))
		});
		if haptics.is_none() && speaker.is_none() {
			return;
		}
		self.queue(Slot {
			haptics: haptics.unwrap_or([0; FRAME_BYTES]),
			session: speaker.is_some(),
			speaker,
		});
	}

	fn queue(&mut self, slot: Slot) {
		if self.fifo.len() >= self.max_queued {
			self.fifo.pop_front();
			self.stats.overflows += 1;
		}
		self.fifo.push_back(slot);
	}

	/// Decode one input report read from the pad.
	pub fn on_input(&self, buf: &[u8]) -> Option<PadInput> {
		match self.transport {
			Ds5Transport::Bt => match parse_bt_input(buf, true)? {
				BtInput::State(s) => Some(PadInput::State(s)),
				BtInput::Mic(opus) => Some(PadInput::Mic(opus.to_vec())),
			},
			Ds5Transport::Usb => {
				let r: [u8; USB_INPUT_LEN] = buf.get(..USB_INPUT_LEN)?.try_into().ok()?;
				(r[0] == USB_INPUT_ID).then_some(PadInput::State(r))
			}
		}
	}

	/// The host's latest output state; written on the next [`Pad::poll`] (coalesced).
	pub fn set_output(&mut self, mut s: SetState) {
		s.mask(&self.features);
		if let Some(r) = s.rumble() {
			self.host_rumble = r;
			// The game set the motors itself: the fallback re-merges on the next poll.
			self.fb_sent = None;
		}
		s.scale_rumble(self.rumble_level);
		self.pending_state = Some(s);
	}

	/// Queue one host slot (BT only; a USB pad plays audio through its audio device).
	pub fn push_slot(&mut self, haptics: Option<Frame>, speaker: Option<(SpeakerOut, Vec<u8>)>) {
		if self.transport != Ds5Transport::Bt {
			return;
		}
		let haptics = if self.features.haptics { haptics } else { None };
		let speaker = if self.features.speaker {
			speaker.and_then(|(o, v)| {
				let mut f = [0u8; SPEAKER_OPUS_LEN];
				let n = v.len().min(SPEAKER_OPUS_LEN);
				f[..n].copy_from_slice(&v[..n]);
				(n > 0).then_some((o, f))
			})
		} else {
			None
		};
		if haptics.is_none() && speaker.is_none() {
			return;
		}
		let silent = speaker.is_none() && haptics.is_none_or(|h| h.iter().all(|&b| b == 0));
		self.quiet_slots = if silent {
			self.quiet_slots.saturating_add(1)
		} else {
			0
		};
		if self.quiet_slots > QUIET_SLOTS {
			return;
		}
		self.queue(Slot {
			haptics: haptics.unwrap_or([0; FRAME_BYTES]),
			speaker,
			session: false,
		});
	}

	fn frames_per_report(&self) -> usize {
		if self.double {
			2
		} else {
			1
		}
	}

	/// Do whatever is due at `now`. Returns how long the caller may sleep before the
	/// next call (it should also wake on new input from the host).
	pub fn poll(&mut self, now: Instant, io: &mut impl HidIo) -> Duration {
		self.poll_fallback(now);
		if let Some(h) = self.route_dirty.take() {
			self.pending_state
				.get_or_insert_with(SetState::default)
				.merge_jack_route(h);
		}
		// State first: it never waits behind audio.
		if let Some(mut s) = self.pending_state {
			if self.headset_route {
				s.unmute_headphones();
			}
			let ready = self
				.last_state
				.is_none_or(|t| now.duration_since(t) >= STATE_MIN_GAP);
			if ready {
				// A release yields to what the state itself sets (the feature is on again).
				let rel = std::mem::take(&mut self.release);
				if rel.triggers && !s.has_triggers() {
					s.release_triggers();
				}
				if rel.rumble && s.rumble().is_none() {
					s.release_rumble();
				}
				if rel.leds && s.0[1] & super::report::flag::B1_LED_COLOR == 0 {
					s.release_leds();
				}
				self.pending_state = None;
				self.last_state = Some(now);
				match self.transport {
					Ds5Transport::Usb => {
						let r = s.usb_report();
						self.write(io, &r[..1 + SET_STATE_USED], false);
					}
					Ds5Transport::Bt => {
						let r = s.bt_report(&mut self.seq);
						self.write(io, &r, false);
					}
				}
			}
		}
		if self.mic_dirty && self.transport == Ds5Transport::Bt {
			self.mic_dirty = false;
			let r = self.audio.mic_status(&mut self.seq);
			self.write(io, &r, true);
		}
		let state_wait = match (self.pending_state, self.last_state) {
			(Some(_), Some(t)) => STATE_MIN_GAP.saturating_sub(now.duration_since(t)),
			_ => Duration::from_millis(50),
		};
		state_wait.min(self.poll_audio(now, io))
	}

	/// Merge the haptics-energy rumble into the next state write when it changed.
	fn poll_fallback(&mut self, now: Instant) {
		let active = self.fallback && self.features.rumble && !self.features.haptics;
		if !active && self.fb_sent.is_none() {
			return;
		}
		// Rumble turned off: the motors stop, the game's last level is not re-applied.
		let host = if self.features.rumble {
			self.host_rumble
		} else {
			(0, 0)
		};
		let want = if active {
			let (h, l) = self.fb.level(now);
			(h.max(host.0), l.max(host.1))
		} else {
			host
		};
		if self.fb_sent == Some(want) {
			return;
		}
		if self.pending_state.is_none()
			&& self
				.fb_at
				.is_some_and(|t| now.saturating_duration_since(t) < FALLBACK_GAP)
		{
			return;
		}
		let s = self.pending_state.get_or_insert_with(SetState::default);
		let lvl = self.rumble_level;
		if active {
			s.set_rumble(scale_motor(want.0, lvl), scale_motor(want.1, lvl));
			self.fb_sent = Some(want);
		} else {
			// Back to the game's rumble (and its HD haptics selection).
			s.0[0] |= super::report::flag::B0_RUMBLE_EMULATION;
			s.0[2] = scale_motor(want.1, lvl);
			s.0[3] = scale_motor(want.0, lvl);
			self.fb_sent = None;
		}
		self.fb_at = Some(now);
	}

	fn poll_audio(&mut self, now: Instant, io: &mut impl HidIo) -> Duration {
		let n = self.frames_per_report();
		if !self.playing {
			// Prebuffer two reports' worth before starting the clock.
			if self.fifo.len() < self.prebuffer.max(n) {
				return Duration::from_millis(50);
			}
			self.playing = true;
			self.next_due = Some(now);
		}
		let due = self.next_due.unwrap_or(now);
		if now < due {
			return due - now;
		}
		if self.fifo.len() < n {
			self.playing = false;
			self.next_due = None;
			self.stats.underruns += 1;
			return Duration::from_millis(50);
		}
		let slots: Vec<Slot> = self.fifo.drain(..n).collect();
		self.send_audio(&slots, io);
		// Steady clock with a ±3 % trim so the host's USB clock and our send clock
		// can't drift the FIFO empty or full; resync after a stall.
		let left = self.fifo.len();
		let target = self.prebuffer.max(n);
		let trim = if left > target {
			0.97
		} else if left < n {
			1.03
		} else {
			1.0
		};
		let period = FRAME.mul_f64(n as f64 * trim);
		let mut next = due + period;
		if now.saturating_duration_since(next) > period * 2 {
			next = now + period;
		}
		self.next_due = Some(next);
		next.saturating_duration_since(now)
	}

	fn send_audio(&mut self, slots: &[Slot], io: &mut impl HidIo) {
		let haptics: Vec<Frame> = slots.iter().map(|s| s.haptics).collect();
		let all_speaker = slots.iter().all(|s| s.speaker.is_some());
		let out = slots
			.iter()
			.find_map(|s| s.speaker.map(|(o, _)| o))
			.unwrap_or(SpeakerOut::Speaker);
		let out = if self.headphones {
			SpeakerOut::Headphone
		} else {
			out
		};
		match (slots.len(), all_speaker) {
			(2, true) => {
				let opus = [slots[0].speaker.unwrap().1, slots[1].speaker.unwrap().1];
				let r = self
					.audio
					.double(&[haptics[0], haptics[1]], &opus, out, &mut self.seq);
				self.write(io, &r, true);
			}
			(1, true) => {
				let opus = slots[0].speaker.unwrap().1;
				let r = self.audio.single(&haptics[0], &opus, out, &mut self.seq);
				self.write(io, &r, true);
			}
			// A slot without speaker audio: haptics-only (an empty Opus frame would click).
			_ => {
				let r = self.audio.haptics_only(&haptics, &mut self.seq);
				self.write(io, &r, true);
			}
		}
	}

	fn write(&mut self, io: &mut impl HidIo, buf: &[u8], audio: bool) {
		let t = Instant::now();
		match io.write(buf) {
			Ok(_) => {
				if audio {
					self.stats.audio_writes += 1;
				} else {
					self.stats.state_writes += 1;
				}
			}
			Err(e) => {
				self.stats.write_errors += 1;
				tracing::debug!("ds5: write of report 0x{:02x} failed: {e}", buf[0]);
			}
		}
		let us = t.elapsed().as_micros() as u64;
		self.stats.max_write_us = self.stats.max_write_us.max(us);
		self.win_max_write_us = self.win_max_write_us.max(us);
	}
}

#[cfg(test)]
mod tests {
	use super::super::{crc, report};
	use super::*;

	#[derive(Default)]
	struct Mock {
		writes: Vec<Vec<u8>>,
		refuse_0x22: bool,
	}

	impl HidIo for Mock {
		fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
			self.writes.push(buf.to_vec());
			Ok(buf.len())
		}
		fn get_feature(&mut self, id: u8, len: usize) -> io::Result<Vec<u8>> {
			if id == 0x22 && self.refuse_0x22 {
				return Err(io::Error::other("no"));
			}
			let mut v = vec![0u8; len];
			v[0] = id;
			Ok(v)
		}
	}

	fn bt_pad(io: &mut Mock) -> Pad {
		let (pad, feats) = Pad::open(io, Ds5Transport::Bt, Ds5Features::all()).unwrap();
		assert_eq!(
			feats.iter().map(|f| f.0).collect::<Vec<_>>(),
			vec![0x09, 0x20, 0x22, 0x05]
		);
		pad
	}

	#[test]
	fn the_headset_route_asks_the_pad_for_a_deeper_buffer() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		assert_eq!(pad.audio.buffer_len, super::super::bt_audio::DEFAULT_BUFFER_LEN);
		pad.set_headset_route(true);
		assert_eq!(pad.audio.buffer_len, HEADSET_BUFFER_LEN);
		pad.set_headset_route(false);
		assert_eq!(pad.audio.buffer_len, super::super::bt_audio::DEFAULT_BUFFER_LEN);
	}

	#[test]
	fn open_tolerates_missing_0x22_and_announces_mic() {
		let mut io = Mock {
			refuse_0x22: true,
			..Default::default()
		};
		let (mut pad, feats) = Pad::open(&mut io, Ds5Transport::Bt, Ds5Features::all()).unwrap();
		assert_eq!(feats.len(), 3);
		pad.poll(Instant::now(), &mut io);
		assert_eq!(io.writes.len(), 1);
		assert_eq!(&io.writes[0][..5], &[0x32, 0x00, 0x91, 1, 0x03], "mic on");
		assert!(crc::verify(crc::SEED_OUTPUT, &io.writes[0]));
	}

	#[test]
	fn state_is_masked_and_coalesced() {
		let mut io = Mock::default();
		let (mut pad, _) = Pad::open(
			&mut io,
			Ds5Transport::Usb,
			Ds5Features {
				triggers: false,
				..Ds5Features::all()
			},
		)
		.unwrap();
		let t0 = Instant::now();
		let mut s = SetState::default();
		s.0[0] = report::flag::B0_RIGHT_TRIGGER | report::flag::B0_RUMBLE_EMULATION;
		s.0[3] = 99;
		pad.set_output(s);
		pad.poll(t0, &mut io);
		assert_eq!(io.writes.len(), 1);
		let w = &io.writes[0];
		assert_eq!(w.len(), 48, "USB 0x02 = id + 47");
		assert_eq!(w[0], 0x02);
		assert_eq!(
			w[1] & report::flag::B0_RIGHT_TRIGGER,
			0,
			"triggers masked off"
		);
		assert_eq!(w[4], 99, "rumble kept");
		// Two more updates within 4 ms collapse into one write of the latest.
		s.0[3] = 10;
		pad.set_output(s);
		s.0[3] = 20;
		pad.set_output(s);
		let wait = pad.poll(t0 + Duration::from_millis(1), &mut io);
		assert_eq!(io.writes.len(), 1);
		assert!(wait <= Duration::from_millis(3));
		pad.poll(t0 + Duration::from_millis(5), &mut io);
		assert_eq!(io.writes.len(), 2);
		assert_eq!(io.writes[1][4], 20);
	}

	#[test]
	fn bt_audio_prebuffers_paces_and_prefers_state() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		let t0 = Instant::now();
		pad.poll(t0, &mut io);
		io.writes.clear(); // mic status
		let opus = vec![0x11u8; SPEAKER_OPUS_LEN];
		for _ in 0..3 {
			pad.push_slot(
				Some([1; FRAME_BYTES]),
				Some((SpeakerOut::Speaker, opus.clone())),
			);
		}
		pad.poll(t0, &mut io);
		assert!(
			io.writes.is_empty(),
			"needs 4 slots (2 double reports) before playing"
		);
		pad.push_slot(
			Some([2; FRAME_BYTES]),
			Some((SpeakerOut::Speaker, opus.clone())),
		);
		pad.set_output(SetState::default());
		let wait = pad.poll(t0, &mut io);
		assert_eq!(io.writes.len(), 2);
		assert_eq!(io.writes[0][0], 0x31, "state goes first");
		assert_eq!(io.writes[1][0], 0x39, "two slots with speaker = 0x39");
		assert_eq!(
			io.writes[1][1] >> 4,
			(io.writes[0][1] >> 4) + 1,
			"one shared seq"
		);
		assert!(wait > Duration::from_millis(20) && wait <= Duration::from_millis(22));
		// Not due yet.
		pad.poll(t0 + Duration::from_millis(10), &mut io);
		assert_eq!(io.writes.len(), 2);
		// Due: the second pair goes out.
		pad.poll(t0 + Duration::from_millis(22), &mut io);
		assert_eq!(io.writes.len(), 3);
		// FIFO empty at the next due time → underrun, playback stops.
		pad.poll(t0 + Duration::from_millis(45), &mut io);
		assert_eq!(pad.stats().underruns, 1);
		assert_eq!(pad.stats().audio_writes, 3, "mic status + two 0x39");
	}

	#[test]
	fn endless_silence_is_not_written_to_the_pad() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		pad.set_jitter_buffer(1, 1000);
		for _ in 0..100 {
			pad.push_slot(Some([0; FRAME_BYTES]), None);
		}
		assert_eq!(pad.fifo.len(), QUIET_SLOTS as usize, "only the settle tail");
		pad.push_slot(Some([5; FRAME_BYTES]), None);
		assert_eq!(pad.fifo.len(), QUIET_SLOTS as usize + 1, "haptics resume at once");
	}

	#[test]
	fn haptics_only_when_a_slot_has_no_speaker_and_overflow_drops_oldest() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		pad.set_features(Ds5Features {
			speaker: false,
			..Ds5Features::all()
		});
		for i in 0..10u8 {
			pad.push_slot(
				Some([i; FRAME_BYTES]),
				Some((SpeakerOut::Speaker, vec![1; 10])),
			);
		}
		assert_eq!(pad.stats().overflows, 2);
		let t0 = Instant::now();
		pad.poll(t0, &mut io);
		let a = io
			.writes
			.iter()
			.find(|w| w[0] == 0x32 && w[2] == 0x91 && w[3] == 4)
			.unwrap();
		assert_eq!(a[8], 0xD2, "double haptics-only");
		assert_eq!(a[10], 2, "slots 0 and 1 were dropped");
	}

	#[test]
	fn headphones_route_speaker_and_session_audio_to_the_jack() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		let t0 = Instant::now();
		pad.poll(t0, &mut io);
		io.writes.clear();
		pad.set_headphones(true);
		pad.poll(t0, &mut io);
		let st = &io.writes[0];
		assert_eq!(st[0], 0x31, "routing written as a state report");
		assert_ne!(st[3] & report::flag::B0_AUDIO_CONTROL, 0);
		assert_eq!(st[3 + 7] & 0x30, 0, "path 0: L/R to the headphones");
		// Headset slots need the route; they ignore the speaker feature.
		pad.push_headset_slot(None, Some(vec![7; SPEAKER_OPUS_LEN]));
		assert_eq!(pad.fifo.len(), 0, "route not on yet");
		pad.set_headset_route(true);
		pad.set_features(Ds5Features {
			speaker: false,
			haptics: false,
			..Ds5Features::all()
		});
		for _ in 0..3 {
			pad.push_headset_slot(Some([1; FRAME_BYTES]), Some(vec![7; SPEAKER_OPUS_LEN]));
		}
		// A plain host speaker slot is still masked (speaker off)...
		pad.push_slot(None, Some((SpeakerOut::Speaker, vec![1; 10])));
		assert_eq!(pad.fifo.len(), 3);
		pad.set_features(Ds5Features::all());
		// ...and with the speaker on, it goes to the jack too.
		pad.push_slot(None, Some((SpeakerOut::Speaker, vec![1; 10])));
		io.writes.clear();
		pad.poll(t0 + Duration::from_millis(10), &mut io);
		let a = io.writes.iter().find(|w| w[0] == 0x39).unwrap();
		assert_eq!(a[140], 0xD6, "headphone Opus block");
		assert_eq!(a[12], 0, "haptics feature was off for these slots");
		// Unplug: the queued session audio is dropped, the host's speaker slot stays and
		// goes back to the speaker; routing returns to the speaker.
		pad.set_headphones(false);
		assert_eq!(pad.fifo.len(), 1);
		io.writes.clear();
		pad.poll(t0 + Duration::from_millis(40), &mut io);
		let st = io.writes.iter().find(|w| w[0] == 0x31).unwrap();
		assert_eq!(st[3 + 7] & 0x30, 0x30, "path 3: speaker");
	}

	#[test]
	fn headset_route_keeps_the_headphones_unmuted() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		pad.set_headset_route(true);
		let mut s = SetState::default();
		s.0[1] = report::flag::B1_AUDIO_MUTE;
		s.0[9] = 0x60; // host: speaker + headphone mute
		pad.set_output(s);
		io.writes.clear();
		pad.poll(Instant::now(), &mut io);
		let st = io.writes.iter().find(|w| w[0] == 0x31).unwrap();
		assert_eq!(st[3 + 9], 0x20, "speaker stays muted, headphones play");
	}

	#[test]
	fn usb_ignores_audio_slots_and_parses_input() {
		let mut io = Mock::default();
		let (mut pad, _) = Pad::open(&mut io, Ds5Transport::Usb, Ds5Features::all()).unwrap();
		pad.push_slot(Some([1; FRAME_BYTES]), None);
		pad.poll(Instant::now(), &mut io);
		assert!(io.writes.is_empty());
		let r = report::neutral_usb_input();
		assert_eq!(pad.on_input(&r), Some(PadInput::State(r)));
		assert_eq!(pad.on_input(&[0x31; 78]), None);
	}

	#[test]
	fn shed_haptics_fall_back_to_rumble_and_hand_back() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		let t0 = Instant::now();
		pad.poll(t0, &mut io);
		io.writes.clear();
		pad.set_features(Ds5Features {
			haptics: false,
			speaker: false,
			..Ds5Features::all()
		});
		pad.set_rumble_fallback(true);
		let mut loud = [0u8; FRAME_BYTES];
		for (i, b) in loud.iter_mut().enumerate() {
			*b = if i % 2 == 0 { 120 } else { 0 };
		}
		pad.feed_rumble_fallback(Some(&loud));
		pad.push_slot(Some(loud), None);
		pad.poll(Instant::now(), &mut io);
		let st: Vec<_> = io.writes.iter().filter(|w| w[0] == 0x31).collect();
		assert_eq!(st.len(), 1, "one rumble state write, no audio");
		let w = st[0];
		assert_eq!(w[3] & 0x03, 0x03, "rumble emulation + rumble over haptics");
		assert!(w[3 + 3] > 200, "heavy motor from the left channel");
		assert_eq!(w[3 + 2], 0, "right channel silent");
		assert!(io.writes.iter().all(|w| w[0] != 0x32), "haptics not sent");
		// Restored: one write hands the motors back to the game's rumble (none).
		pad.set_features(Ds5Features::all());
		pad.set_rumble_fallback(false);
		io.writes.clear();
		pad.poll(Instant::now() + Duration::from_millis(20), &mut io);
		let w = &io.writes[0];
		assert_eq!(w[0], 0x31);
		assert_eq!((w[3 + 2], w[3 + 3]), (0, 0));
		assert_eq!(w[3] & 0x02, 0, "HD haptics selected again");
		io.writes.clear();
		pad.poll(Instant::now() + Duration::from_millis(40), &mut io);
		assert!(io.writes.is_empty(), "nothing more to send");
		assert!(pad.take_window_max_write_us() < 1_000_000);
		assert_eq!(pad.take_window_max_write_us(), 0);
	}

	fn loud_frame() -> [u8; FRAME_BYTES] {
		let mut loud = [0u8; FRAME_BYTES];
		for (i, b) in loud.iter_mut().enumerate() {
			*b = if i % 2 == 0 { 120 } else { 0 };
		}
		loud
	}

	#[test]
	fn usb_pads_get_the_rumble_fallback_too() {
		let mut io = Mock::default();
		let (mut pad, _) = Pad::open(&mut io, Ds5Transport::Usb, Ds5Features::all()).unwrap();
		pad.set_features(Ds5Features {
			haptics: false,
			..Ds5Features::all()
		});
		pad.set_rumble_fallback(true);
		pad.feed_rumble_fallback(Some(&loud_frame()));
		pad.poll(Instant::now(), &mut io);
		let w = io.writes.iter().find(|w| w[0] == 0x02).expect("state write");
		assert_eq!(w[1] & 0x03, 0x03);
		assert!(w[1 + 3] > 200, "heavy motor driven");
	}

	#[test]
	fn a_release_survives_a_host_state_that_replaces_the_pending_one() {
		let mut io = Mock::default();
		let (mut pad, _) = Pad::open(&mut io, Ds5Transport::Usb, Ds5Features::all()).unwrap();
		let t0 = Instant::now();
		let mut s = SetState::default();
		s.set_rumble(200, 200);
		s.0[0] |= report::flag::B0_RIGHT_TRIGGER;
		s.0[10] = 0x21;
		pad.set_output(s);
		pad.poll(t0, &mut io);
		// Triggers and rumble turned off live; a host state (LEDs only) lands before the
		// next write.
		pad.set_features(Ds5Features {
			triggers: false,
			rumble: false,
			..Ds5Features::all()
		});
		let mut led = SetState::default();
		led.0[1] = report::flag::B1_LED_COLOR;
		led.0[44] = 255;
		pad.set_output(led);
		io.writes.clear();
		pad.poll(t0 + Duration::from_millis(5), &mut io);
		let w = &io.writes[0];
		assert_eq!(w[1] & 0x0C, 0x0C, "both triggers written");
		assert_eq!((w[1 + 10], w[1 + 21]), (0x05, 0x05), "trigger effect off");
		assert_eq!(w[1] & 0x01, 0x01, "rumble written");
		assert_eq!((w[1 + 2], w[1 + 3]), (0, 0), "motors stopped");
		assert_eq!(w[1 + 44], 255, "the host's light bar kept");
		// Nothing re-applies the game's old rumble afterwards.
		io.writes.clear();
		pad.poll(t0 + Duration::from_millis(30), &mut io);
		assert!(io.writes.is_empty());
	}

	#[test]
	fn turning_leds_off_puts_the_light_bar_back() {
		let mut io = Mock::default();
		let (mut pad, _) = Pad::open(&mut io, Ds5Transport::Usb, Ds5Features::all()).unwrap();
		pad.set_features(Ds5Features {
			leds: false,
			..Ds5Features::all()
		});
		pad.poll(Instant::now(), &mut io);
		let w = &io.writes[0];
		assert_ne!(w[1 + 1] & report::flag::B1_LED_COLOR, 0);
		assert_eq!(&w[1 + 43..1 + 47], &[0, 0, 0, 0x40]);
	}

	#[test]
	fn rumble_level_scales_host_and_fallback_rumble_and_applies_live() {
		let mut io = Mock::default();
		let (mut pad, _) = Pad::open(&mut io, Ds5Transport::Usb, Ds5Features::all()).unwrap();
		let t0 = Instant::now();
		pad.set_rumble_level(1);
		let mut s = SetState::default();
		s.set_rumble(240, 30);
		pad.set_output(s);
		pad.poll(t0, &mut io);
		assert_eq!((io.writes[0][1 + 3], io.writes[0][1 + 2]), (80, 10), "weak = 1/3");
		// Off while the motors run: written at once.
		pad.set_rumble_level(0);
		io.writes.clear();
		pad.poll(t0 + Duration::from_millis(5), &mut io);
		assert_eq!((io.writes[0][1 + 3], io.writes[0][1 + 2]), (0, 0));
		// Strong again: the game's level comes back without a new host state.
		pad.set_rumble_level(3);
		io.writes.clear();
		pad.poll(t0 + Duration::from_millis(10), &mut io);
		assert_eq!((io.writes[0][1 + 3], io.writes[0][1 + 2]), (240, 30));
	}

	#[test]
	fn turning_the_headset_route_on_writes_a_state() {
		let mut io = Mock::default();
		let mut pad = bt_pad(&mut io);
		pad.poll(Instant::now(), &mut io);
		io.writes.clear();
		pad.set_headset_route(true);
		pad.poll(Instant::now() + Duration::from_millis(5), &mut io);
		let st = io.writes.iter().find(|w| w[0] == 0x31).expect("state write");
		assert_ne!(st[3] & report::flag::B0_HEADPHONE_VOLUME, 0);
	}
}
