//! A headless client on the real `pulsar-core` client path: `connect`, auth, the repair tracker,
//! the adaptive controller, keepalives and the side channels. A verifying sink stands in for the
//! decoder, the display and the speakers.
//!
//! The loop follows `pulsar-desktop` `play/hold.rs`, which owns it in the product. A change
//! there is NOT caught here. Unlike the desktop it has no reference-frame invalidation: a loss
//! nothing repairs freezes the picture until the next keyframe.

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pulsar_core::adapt::pong::{ping_gap_ms, PongMatcher};
use pulsar_core::adapt::repair::{
	rtp_timestamp, FrameClock, KeyframePacer, RepairTracker, KF_GAP_MAX_FROZEN,
};
use pulsar_core::adapt::{Config, Controller};
use pulsar_core::audio::{AudioRepair, Repaired};
use pulsar_core::input::held::HeldInput;
use pulsar_core::service::{
	self, decode_data, is_bye, is_pong, media, request_stream, send_bye, send_data, send_input,
	send_input_held, send_keepalive, ClientStats, DataMsg, InputEvent, StreamReq,
};
use pulsar_core::transfer::{self, Transfers};
use pulsar_core::{Session, Transport, VCodec};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::host::Files;
use crate::synth::{verify, Tag};

/// Desktop `play/hold.rs` SILENT_ANY: nothing at all from the host for this long ends the session.
const SILENT_ANY: Duration = Duration::from_secs(5);
/// A real window is 2 s in the product; kept, so the controller sees what it sees there.
const WINDOW: Duration = Duration::from_secs(2);
/// What a decoder would sit out before it gives up on a hole.
const AUDIO_HOLD: Duration = Duration::from_millis(60);

enum Cmd {
	Input(InputEvent),
	Data(DataMsg),
	Bye,
}

/// One controller window: seconds since the start, requested encoder kbit/s, goodput kbit/s,
/// raw loss (per mille) and why the controller changed something.
#[derive(Clone, Copy)]
pub struct WindowLog(pub f32, pub u32, pub u32, pub u32, pub &'static str);

impl std::fmt::Debug for WindowLog {
	fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
		write!(
			f,
			"{:.0}s {}k got {}k lost {}‰ {}",
			self.0, self.1, self.2, self.3, self.4
		)
	}
}

#[derive(Default)]
pub struct ClientLog {
	pub video_packets: AtomicU64,
	/// Media packets whose content is not what the host sent. Must stay 0.
	pub corrupt: AtomicU64,
	/// Frames a decoder could have shown: complete, with an unbroken chain from a keyframe.
	pub frames: AtomicU32,
	last_frame_at: Mutex<Option<Instant>>,
	/// Frame number the decoder is at.
	pub frame_no: AtomicU32,
	/// The longest time between two shown frames (ms).
	pub longest_gap_ms: AtomicU64,
	pub audio_ok: AtomicU32,
	pub audio_lost: AtomicU32,
	pub fec_rebuilt: AtomicU32,
	pub nacks: AtomicU32,
	pub nack_ok: AtomicU32,
	pub keyframe_requests: AtomicU32,
	pub pongs: AtomicU32,
	pub windows: Mutex<Vec<WindowLog>>,
	pub clipboard: Mutex<Vec<String>>,
	pub chat: Mutex<Vec<String>>,
	pub files: Mutex<Files>,
	/// Lines of the host's file list.
	pub listed: Mutex<Vec<String>>,
	pub relayed: AtomicBool,
	/// Why the loop ended.
	pub ended: Mutex<Option<&'static str>>,
}

impl ClientLog {
	pub fn frames(&self) -> u32 {
		self.frames.load(Relaxed)
	}
	pub fn corrupt(&self) -> u64 {
		self.corrupt.load(Relaxed)
	}
	pub fn kbps(&self) -> u32 {
		self.windows.lock().unwrap().last().map_or(0, |w| w.1)
	}
	pub fn ended(&self) -> Option<&'static str> {
		*self.ended.lock().unwrap()
	}
	pub fn on_relay(&self) -> bool {
		self.relayed.load(Relaxed)
	}
	/// One line for a failed assertion or a `--nocapture` run.
	pub fn summary(&self) -> String {
		let v = |a: &AtomicU32| a.load(Relaxed);
		format!(
			"frames {}/{} gap {} ms corrupt {} audio {}+{} lost, fec {} nack {}/{} kf {} relayed {} ended {:?} windows {:?}",
			self.frames(),
			v(&self.frame_no),
			self.longest_gap_ms.load(Relaxed),
			self.corrupt(),
			v(&self.audio_ok),
			v(&self.audio_lost),
			v(&self.fec_rebuilt),
			v(&self.nack_ok),
			v(&self.nacks),
			v(&self.keyframe_requests),
			self.on_relay(),
			self.ended(),
			self.windows.lock().unwrap(),
		)
	}
}

#[derive(Clone, Copy, Debug)]
pub struct Play {
	pub cap_kbps: u32,
	pub start_kbps: u32,
	pub adaptive: bool,
}

impl Play {
	/// A fixed-rate stream: for tests that are not about adaptation.
	pub fn fixed(kbps: u32) -> Self {
		Self {
			cap_kbps: kbps,
			start_kbps: kbps,
			adaptive: false,
		}
	}
	pub fn adaptive(start_kbps: u32, cap_kbps: u32) -> Self {
		Self {
			cap_kbps,
			start_kbps,
			adaptive: true,
		}
	}
}

pub struct Client {
	pub log: Arc<ClientLog>,
	/// `None`: a client from before `pulsar_core::transfer`.
	pub transfers: Option<Transfers>,
	cmd: mpsc::UnboundedSender<Cmd>,
	task: JoinHandle<()>,
}

impl Drop for Client {
	fn drop(&mut self) {
		self.task.abort();
		// Shown for a failed test, or with `--nocapture`.
		let test = std::thread::current()
			.name()
			.unwrap_or_default()
			.to_string();
		eprintln!("client in {test}: {}", self.log.summary());
	}
}

impl Client {
	/// Start the stream on an accepted session.
	pub async fn play(session: Session, play: Play) -> Self {
		Self::with_files(session, play, None).await
	}
	pub async fn with_files(
		mut session: Session,
		play: Play,
		files: Option<transfer::Config>,
	) -> Self {
		let caps = service::query_stream_caps(&mut session)
			.await
			.expect("host caps");
		assert!(
			media::encrypted_media(&caps.features),
			"the host offers media inside the session"
		);
		let transfers = match files {
			Some(c) => Some(Transfers::start(&session, c).await),
			None => None,
		};
		let log = Arc::new(ClientLog::default());
		let (cmd, rx) = mpsc::unbounded_channel();
		let task = tokio::spawn(run(session, play, rx, log.clone(), transfers.clone()));
		Self {
			log,
			transfers,
			cmd,
			task,
		}
	}
	pub fn input(&self, ev: InputEvent) {
		let _ = self.cmd.send(Cmd::Input(ev));
	}
	pub fn data(&self, m: DataMsg) {
		let _ = self.cmd.send(Cmd::Data(m));
	}
	/// Leave properly.
	pub fn bye(&self) {
		let _ = self.cmd.send(Cmd::Bye);
	}
}

pub fn stream_request(kbps: u32, w: u32, h: u32, fps: u32) -> StreamReq {
	serde_json::from_value(serde_json::json!({
		"port": 0, "codec": "h264", "encoder": "auto", "width": w, "height": h, "fps": fps,
		"game_mode": true, "bitrate_kbps": kbps, "media_over_session": true,
		"fec": true, "fec_rs": true, "audio_fec": true,
	}))
	.expect("a valid stream request")
}

/// The decoder model: a frame shows when it is complete and follows the frame shown last, or
/// is a complete keyframe.
#[derive(Default)]
struct Decoder {
	shown: Option<u32>,
	partial: BTreeMap<u32, (u16, bool, HashSet<u16>)>,
}

impl Decoder {
	fn push(&mut self, t: Tag, log: &ClientLog) {
		if self.shown.is_some_and(|s| t.frame <= s) {
			return;
		}
		self.partial
			.entry(t.frame)
			.or_insert_with(|| (t.count, t.key, HashSet::new()))
			.2
			.insert(t.idx);
		while let Some(f) = self.partial.iter().find(|(f, (count, key, got))| {
			got.len() == *count as usize && (*key || self.shown.is_some_and(|s| **f == s + 1))
		}) {
			let f = *f.0;
			self.shown = Some(f);
			self.partial = self.partial.split_off(&(f + 1));
			let now = Instant::now();
			if let Some(prev) = log.last_frame_at.lock().unwrap().replace(now) {
				log.longest_gap_ms
					.fetch_max((now - prev).as_millis() as u64, Relaxed);
			}
			log.frames.fetch_add(1, Relaxed);
			log.frame_no.store(f, Relaxed);
		}
	}
}

async fn run(
	mut sess: Session,
	play: Play,
	mut cmds: mpsc::UnboundedReceiver<Cmd>,
	log: Arc<ClientLog>,
	transfers: Option<Transfers>,
) {
	let end = |why| *log.ended.lock().unwrap() = Some(why);
	let t0 = Instant::now();
	let ms = |t: Instant| (t - t0).as_secs_f64() * 1000.0;
	let mut cfg = Config::new(VCodec::H264, play.cap_kbps);
	cfg.native = (1280, 720, 60);
	cfg.start_kbps = play.start_kbps;
	cfg.startup_windows = 0;
	cfg.ladder = true;
	(cfg.min_fps, cfg.min_height, cfg.last_resort) = (60, 720, Some((720, 30)));
	let mut ctl = Controller::new(cfg);
	let mut point = ctl.point();
	let mut kbps = if play.adaptive {
		ctl.encoder_kbps()
	} else {
		play.start_kbps
	};

	let mut repair = RepairTracker::new();
	let mut clock = FrameClock::default();
	// `Decoder` freezes until a keyframe, like the mobile and PS5 clients.
	let mut keyframes = KeyframePacer::with_max(t0, KF_GAP_MAX_FROZEN);
	let mut decoder = Decoder::default();
	let mut audio = AudioRepair::new();
	let mut pong = PongMatcher::new();
	let mut held = HeldInput::new();
	let mut pings = 0u64;
	let (mut next_ping, mut last_heard) = (t0, t0);
	let mut sweep = tokio::time::interval(Duration::from_millis(50));
	sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	let mut held_tick = tokio::time::interval(Duration::from_millis(250));
	held_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
	let mut window_at = t0;
	let mut settle_until = t0;

	macro_rules! ask {
		() => {
			if request_stream(
				&mut sess,
				&stream_request(kbps, point.width, point.height, point.fps),
			)
			.await
			.is_err()
			{
				return end("send failed");
			}
		};
	}
	macro_rules! nack {
		($seqs:expr) => {
			let seqs = $seqs;
			if !seqs.is_empty() {
				let _ = send_data(&sess, &DataMsg::MediaNack(seqs)).await;
			}
		};
	}
	ask!();
	let mut asked_at = t0;

	loop {
		tokio::select! {
			m = sess.recv() => {
				let Some(b) = m else { return end("session closed") };
				let now = Instant::now();
				last_heard = now;
				if transfers.as_ref().is_some_and(|t| t.on_payload(&b)) {
					continue;
				}
				match media::parse(&b) {
					Some((media::TAG_VIDEO, rtp)) => {
						let Some(seq) = media::rtp_seq(rtp) else { continue };
						if let Some((ts, at)) = rtp_timestamp(rtp).and_then(|ts| clock.on_packet(ts, ms(now))) {
							ctl.on_frame(ts, at);
						}
						let out = repair.on_video(seq, rtp, now, true, point.fps);
						if out.restart {
							ctl.on_stream_restart();
							clock.reset();
						}
						nack!(out.nacks);
						on_video(rtp, &mut decoder, &log);
					}
					Some((media::TAG_FEC_RS, body)) => {
						let out = repair.on_rs_parity(body, now, true);
						for (_, rtp) in &out.rebuilt {
							on_video(rtp, &mut decoder, &log);
						}
						nack!(out.nacks);
					}
					Some((media::TAG_AUDIO, rtp)) => audio.push(rtp.to_vec(), now),
					Some((media::TAG_AUDIO_FEC, body)) => audio.push_parity(body, now),
					Some(_) => {}
					None if is_pong(&b) => {
						log.pongs.fetch_add(1, Relaxed);
						if let Some(rtt) = pong.on_pong(now) {
							repair.on_rtt(rtt);
							ctl.on_rtt(rtt, ms(now));
						}
					}
					None if is_bye(&b) => return end("host said goodbye"),
					None => match decode_data(&b) {
						Some(DataMsg::Clipboard(s)) => log.clipboard.lock().unwrap().push(s),
						Some(DataMsg::Chat(s)) => log.chat.lock().unwrap().push(s),
						Some(DataMsg::FsEntries { entries, .. }) => {
							log.listed.lock().unwrap().extend(entries.into_iter().map(|e| e.name));
						}
						Some(m) => match &transfers {
							Some(t) => t.on_legacy(m),
							None => log.files.lock().unwrap().on(m),
						},
						None => {}
					},
				}
				play_audio(&mut audio, now, &log);
			}
			c = cmds.recv() => match c {
				Some(Cmd::Input(ev)) => {
					held.observe(&ev);
					let _ = send_input(&mut sess, &ev).await;
				}
				Some(Cmd::Data(m)) => {
					let _ = send_data(&sess, &m).await;
				}
				Some(Cmd::Bye) | None => {
					let _ = send_bye(&mut sess).await;
					return end("left");
				}
			},
			_ = held_tick.tick() => {
				if held.snapshot_due(Duration::from_secs(2)) {
					let (k, b) = held.snapshot();
					let _ = send_input_held(&mut sess, k, b).await;
				}
			}
			_ = sweep.tick() => {
				let now = Instant::now();
				if now - last_heard > SILENT_ANY {
					return end("host silent");
				}
				play_audio(&mut audio, now, &log);
				if now >= next_ping {
					pong.on_ping(now);
					next_ping = now + Duration::from_millis(ping_gap_ms(pings));
					pings += 1;
					let _ = send_keepalive(&mut sess).await;
				}
				// The request is one datagram. The product relies on the user retrying; here a lost
				// one must not fail a test about something else.
				if log.video_packets.load(Relaxed) == 0 && now - asked_at > Duration::from_secs(1) {
					asked_at = now;
					ask!();
				}
				let out = repair.sweep(now, point.fps, false, true);
				nack!(out.nacks);
				let stuck = log.last_frame_at.lock().unwrap().is_none_or(|t| now - t > Duration::from_millis(500));
				let flowing = log.video_packets.load(Relaxed) > 0;
				if (out.expired > 0 || (stuck && flowing))
					&& keyframes.try_request(now, Duration::ZERO, repair.rtt().median(50.0))
				{
					log.keyframe_requests.fetch_add(1, Relaxed);
					nack!(vec![0]);
				}
				if let Some(d) = play.adaptive.then(|| ctl.poll_fast(ms(now))).flatten() {
					if let Some(k) = d.bitrate {
						kbps = k;
						log.windows.lock().unwrap().push(WindowLog((ms(now) / 1000.0) as f32, kbps, 0, 0, d.reason));
						ask!();
					}
				}
				if now - window_at < WINDOW {
					continue;
				}
				let window_ms = (now - window_at).as_millis() as u32;
				window_at = now;
				let relayed = sess.live_transport().await == Transport::Relay;
				if log.relayed.swap(relayed, Relaxed) != relayed {
					// 0 = the relay announced no cap.
					let relay_cap = Some(sess.rate_cap_kbps()).filter(|k| relayed && *k > 0);
					ctl.path_changed(relay_cap.unwrap_or(play.cap_kbps).min(play.cap_kbps));
				}
				let win = repair.take_window();
				repair.update_fec_share(&mut ctl, now, &win);
				let s = win.sample(window_ms);
				log.fec_rebuilt.fetch_add(win.fec_ok, Relaxed);
				log.nacks.fetch_add(win.nack_sent, Relaxed);
				log.nack_ok.fetch_add(win.nack_ok, Relaxed);
				let (mut changed, mut why) = (false, "");
				if now >= settle_until {
					let d = ctl.tick(&s);
					why = d.reason;
					if play.adaptive {
						if let Some(k) = d.bitrate {
							(kbps, changed) = (k, true);
						}
						if let Some(p) = d.point {
							(point, changed) = (p, true);
							settle_until = now + Duration::from_millis(2500);
						}
					}
				}
				let sig = ctl.last();
				let goodput = (win.recv_bytes * 8 / window_ms.max(1) as u64) as u32;
				let lost = (sig.raw_loss * 1000.0) as u32;
				log.windows.lock().unwrap().push(WindowLog((ms(now) / 1000.0) as f32, kbps, goodput, lost, why));
				let stats = ClientStats {
					v: ClientStats::VERSION,
					loss: sig.loss,
					rtt_ms: sig.rtt_ms,
					jitter_ms: sig.jitter_ms,
					kbps,
					recovery: Default::default(),
					nack_sent: s.nack_sent,
					nack_ok: s.nack_ok,
					fec_ok: s.fec_ok,
					point: point.label(),
				};
				let _ = send_data(&sess, &DataMsg::Stats(stats.to_json())).await;
				if changed {
					ask!();
				}
			}
		}
	}
}

fn on_video(rtp: &[u8], decoder: &mut Decoder, log: &ClientLog) {
	log.video_packets.fetch_add(1, Relaxed);
	match verify(rtp) {
		Some(tag) => decoder.push(tag, log),
		None => {
			log.corrupt.fetch_add(1, Relaxed);
		}
	}
}

fn play_audio(audio: &mut AudioRepair, now: Instant, log: &ClientLog) {
	while let Some(r) = audio.pop(now, AUDIO_HOLD) {
		match r {
			Repaired::Packet(p) if verify(&p).is_some() => log.audio_ok.fetch_add(1, Relaxed),
			Repaired::Packet(_) => log.corrupt.fetch_add(1, Relaxed) as u32,
			Repaired::Lost(n) => log.audio_lost.fetch_add(n as u32, Relaxed),
			Repaired::Restart => 0,
		};
	}
}
