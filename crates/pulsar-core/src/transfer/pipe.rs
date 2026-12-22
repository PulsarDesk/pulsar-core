//! One reliable, ordered byte stream each way over lossy, reordering datagrams (a small TCP):
//! numbered segments, acknowledgements with a bitmap of what is there, time-based loss detection
//! and a receive window. Pure: every call takes the time, nothing here sends or sleeps. How fast
//! segments may leave is [`super::cc`]'s business.

use std::collections::VecDeque;

use super::wire::{Frame, SEGMENT, WINDOW_MAX};

/// Microseconds on the engine's own clock.
pub type Us = u64;

/// Extra wait for reordered packets before one counts as lost, and its ceiling once it had to grow.
const REORDER_MIN: Us = 2_000;
const REORDER_MAX: Us = 150_000;
/// Nothing acknowledged for this long at least: send the oldest segment again.
const PTO_MIN: Us = 60_000;
/// ... at most this far apart on a dead link, so a copy goes on soon after it is back.
const PTO_MAX: Us = 1_000_000;
/// The receiver acknowledges after this many segments, or this long after the first.
const ACK_EVERY: u32 = 16;
const ACK_DELAY: Us = 5_000;

/// Round trip as seen by the acknowledgements, shared by the pipes of a session.
#[derive(Clone, Copy, Debug)]
pub struct Rtt {
	pub smooth: Us,
	pub var: Us,
	pub min: Us,
}

impl Default for Rtt {
	fn default() -> Self {
		Self {
			smooth: 100_000,
			var: 50_000,
			min: Us::MAX,
		}
	}
}

impl Rtt {
	pub fn sample(&mut self, rtt: Us) {
		if self.min == Us::MAX {
			(self.smooth, self.var) = (rtt, rtt / 2);
		} else {
			self.var = (3 * self.var + self.smooth.abs_diff(rtt)) / 4;
			self.smooth = (7 * self.smooth + rtt) / 8;
		}
		self.min = self.min.min(rtt);
	}

	fn pto(&self) -> Us {
		(self.smooth + 4 * self.var + ACK_DELAY).max(PTO_MIN)
	}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Seg {
	Flying,
	/// Queued to go out again.
	Lost,
	Here,
}

struct Sent {
	data: Vec<u8>,
	at: Us,
	state: Seg,
	again: bool,
}

/// What one acknowledgement told.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Acked {
	/// Packets and bytes newly known to have arrived / to be lost.
	pub pkts: u32,
	pub bytes: u64,
	pub lost: u32,
	/// Earlier losses that were none (the packet was only late).
	pub not_lost: u32,
	pub rtt: Option<Us>,
}

/// The sending half.
pub struct Tx {
	/// Bytes not cut into segments yet.
	pending: VecDeque<Vec<u8>>,
	/// Read position in the first of them, and how many bytes there are in all.
	head: usize,
	queued: usize,
	/// Number of the first segment in `sent`.
	base: u64,
	sent: VecDeque<Sent>,
	lost: VecDeque<u64>,
	/// The receiver takes segments below this.
	limit: u64,
	flying: u64,
	/// Send time of the newest packet known to have arrived.
	newest: Us,
	reorder: Us,
	/// When the last probe / progress was, and how many timeouts in a row.
	quiet_since: Us,
	timeouts: u32,
}

impl Default for Tx {
	fn default() -> Self {
		Self {
			pending: VecDeque::new(),
			head: 0,
			queued: 0,
			base: 0,
			sent: VecDeque::new(),
			lost: VecDeque::new(),
			// Enough for the opening records; the first acknowledgement brings the real one.
			limit: 64,
			flying: 0,
			newest: 0,
			reorder: REORDER_MIN,
			quiet_since: 0,
			timeouts: 0,
		}
	}
}

impl Tx {
	pub fn write(&mut self, bytes: Vec<u8>) {
		if !bytes.is_empty() {
			self.queued += bytes.len();
			self.pending.push_back(bytes);
		}
	}

	/// Bytes waiting to be sent for the first time.
	pub fn queued(&self) -> usize {
		self.queued
	}

	/// Everything written has arrived.
	pub fn idle(&self) -> bool {
		self.queued == 0 && self.sent.is_empty()
	}

	pub fn flying(&self) -> u64 {
		self.flying
	}

	fn next_seq(&self) -> u64 {
		self.base + self.sent.len() as u64
	}

	/// Is there anything to send now, apart from the pace?
	pub fn ready(&self) -> bool {
		!self.lost.is_empty() || (self.queued > 0 && self.next_seq() < self.limit)
	}

	/// Data waits only for the receiver's window.
	fn shut(&self) -> bool {
		self.queued > 0 && self.sent.is_empty() && self.next_seq() >= self.limit
	}

	/// The next datagram: repairs first.
	pub fn next(&mut self, pipe: u32, now: Us) -> Option<Vec<u8>> {
		while let Some(seq) = self.lost.pop_front() {
			let Some(i) = seq.checked_sub(self.base) else {
				continue;
			};
			let Some(s) = self.sent.get_mut(i as usize) else {
				continue;
			};
			if s.state != Seg::Lost {
				continue;
			}
			(s.state, s.at, s.again) = (Seg::Flying, now, true);
			self.flying += s.data.len() as u64;
			return Some(
				Frame::Data {
					pipe,
					seq,
					ts: now as u32,
					data: &s.data,
				}
				.encode(),
			);
		}
		if self.queued == 0 || self.next_seq() >= self.limit {
			return None;
		}
		let mut data = Vec::with_capacity(self.queued.min(SEGMENT));
		while data.len() < SEGMENT {
			let Some(b) = self.pending.front() else { break };
			let n = (b.len() - self.head).min(SEGMENT - data.len());
			data.extend_from_slice(&b[self.head..self.head + n]);
			self.head += n;
			if self.head == b.len() {
				self.pending.pop_front();
				self.head = 0;
			}
		}
		self.queued -= data.len();
		if self.sent.is_empty() {
			self.quiet_since = now;
		}
		let frame = Frame::Data {
			pipe,
			seq: self.next_seq(),
			ts: now as u32,
			data: &data,
		}
		.encode();
		self.flying += data.len() as u64;
		self.sent.push_back(Sent {
			data,
			at: now,
			state: Seg::Flying,
			again: false,
		});
		Some(frame)
	}

	/// `None`: an acknowledgement of something never sent.
	#[allow(clippy::too_many_arguments)] // The fields of one frame.
	pub fn on_ack(
		&mut self,
		cum: u64,
		limit: u64,
		ts: u32,
		held: u32,
		bits: &[u8],
		rtt: &mut Rtt,
		now: Us,
	) -> Option<Acked> {
		if cum > self.next_seq() {
			return None;
		}
		// Never lowered, and never beyond what a receiver of ours can mean.
		self.limit = self.limit.max(limit.min(cum + WINDOW_MAX));
		let mut out = Acked::default();
		let sent_at = now.saturating_sub((now as u32).wrapping_sub(ts) as Us);
		let here = |s: &mut Sent, flying: &mut u64, reorder: &mut Us, out: &mut Acked| {
			if s.state == Seg::Here {
				return;
			}
			// It came sooner than its second copy could have: the first was only late.
			let early = s.again && now.saturating_sub(s.at) < rtt.min.saturating_mul(3) / 4;
			if s.state == Seg::Lost || early {
				out.not_lost += 1;
				*reorder = (*reorder * 3 / 2).clamp(REORDER_MIN, REORDER_MAX);
			}
			if s.state == Seg::Flying {
				*flying -= s.data.len() as u64;
			}
			out.pkts += 1;
			out.bytes += s.data.len() as u64;
			s.state = Seg::Here;
		};
		while self.base < cum {
			let mut s = self.sent.pop_front()?;
			here(&mut s, &mut self.flying, &mut self.reorder, &mut out);
			self.base += 1;
		}
		// An older acknowledgement that was overtaken: its bitmap starts lower.
		let skip = (self.base - cum) as i64 - 1;
		for (i, byte) in bits.iter().enumerate().filter(|(_, b)| **b != 0) {
			for bit in 0..8 {
				if byte & (1 << bit) != 0 {
					let at = (i * 8 + bit) as i64 - skip;
					if let Some(s) = usize::try_from(at)
						.ok()
						.and_then(|at| self.sent.get_mut(at))
					{
						here(s, &mut self.flying, &mut self.reorder, &mut out);
					}
				}
			}
		}
		if sent_at > self.newest && out.pkts > 0 {
			self.newest = sent_at;
			let r = (now - sent_at).saturating_sub(held as Us).max(1);
			rtt.sample(r);
			out.rtt = Some(r);
		}
		if out.pkts > 0 {
			(self.quiet_since, self.timeouts) = (now, 0);
		}
		// Lost: sent well before a packet that has arrived.
		let before = self
			.newest
			.saturating_sub(self.reorder.max((rtt.min / 4).min(REORDER_MAX)));
		for (i, s) in self.sent.iter_mut().enumerate() {
			if s.state == Seg::Flying && s.at < before {
				s.state = Seg::Lost;
				self.flying -= s.data.len() as u64;
				self.lost.push_back(self.base + i as u64);
				out.lost += 1;
			}
		}
		Some(out)
	}

	/// When [`Self::on_timeout`] is due.
	pub fn timeout(&self, rtt: &Rtt) -> Option<Us> {
		(self.flying > 0 || self.shut())
			.then(|| self.quiet_since + (rtt.pto() << self.timeouts.min(6)).min(PTO_MAX))
	}

	/// Nothing came back in time. True: ask for an acknowledgement; otherwise the oldest segments
	/// are up for sending again.
	pub fn on_timeout(&mut self, now: Us) -> bool {
		self.quiet_since = now;
		self.timeouts += 1;
		if self.shut() {
			return true;
		}
		let (base, lost, flying) = (self.base, &mut self.lost, &mut self.flying);
		for (i, s) in self
			.sent
			.iter_mut()
			.enumerate()
			.filter(|(_, s)| s.state == Seg::Flying)
			.take(2)
		{
			s.state = Seg::Lost;
			*flying -= s.data.len() as u64;
			lost.push_back(base + i as u64);
		}
		false
	}
}

/// The receiving half.
pub struct Rx {
	/// Next segment to hand on.
	next: u64,
	/// Those after it that are here already.
	ring: VecDeque<Option<Vec<u8>>>,
	window: u64,
	/// Newest `ts` received, and when.
	ts: Option<(u32, Us)>,
	/// Segments since the last acknowledgement, and when the first of them came.
	unacked: u32,
	since: Option<Us>,
	told_limit: u64,
}

impl Rx {
	pub fn new(window: u64) -> Self {
		Self {
			next: 0,
			ring: VecDeque::new(),
			window: window.clamp(16, WINDOW_MAX),
			ts: None,
			unacked: 0,
			since: None,
			told_limit: 0,
		}
	}

	/// Take a segment in; those now in order go to `out`. `used`: how many handed-on segments the
	/// reader is done with. What lies outside the window is dropped: memory stays bounded.
	pub fn on_data(
		&mut self,
		seq: u64,
		ts: u32,
		data: &[u8],
		used: u64,
		now: Us,
		out: &mut Vec<Vec<u8>>,
	) {
		self.unacked += 1;
		self.since.get_or_insert(now);
		if self.ts.is_none_or(|(t, _)| ts.wrapping_sub(t) as i32 > 0) {
			self.ts = Some((ts, now));
		}
		if seq < self.next || seq >= used + self.window || data.is_empty() || data.len() > SEGMENT {
			return;
		}
		let at = (seq - self.next) as usize;
		if at >= self.ring.len() {
			self.ring.resize_with(at + 1, || None);
		}
		self.ring[at].get_or_insert_with(|| data.to_vec());
		while let Some(Some(d)) = self.ring.front_mut().map(Option::take) {
			out.push(d);
			self.ring.pop_front();
			self.next += 1;
		}
	}

	/// Did anything arrive?
	pub fn heard(&self) -> bool {
		self.next > 0
	}

	/// Answer the next [`Self::ack`] at once.
	pub fn ask(&mut self) {
		self.unacked = ACK_EVERY;
	}

	/// When an acknowledgement is due (0 = now).
	pub fn ack_due(&self, used: u64) -> Option<Us> {
		let reopened = used + self.window >= self.told_limit + self.window / 4;
		if self.unacked >= ACK_EVERY || (reopened && self.ts.is_some()) {
			return Some(0);
		}
		self.since.map(|t| t + ACK_DELAY)
	}

	pub fn ack(&mut self, pipe: u32, used: u64, now: Us) -> Vec<u8> {
		(self.unacked, self.since) = (0, None);
		self.told_limit = used + self.window;
		let mut bits = vec![0u8; self.ring.len().saturating_sub(1).div_ceil(8)];
		for (i, _) in self
			.ring
			.iter()
			.skip(1)
			.enumerate()
			.filter(|(_, s)| s.is_some())
		{
			bits[i / 8] |= 1 << (i % 8);
		}
		let (ts, held) = self
			.ts
			.map_or((0, 0), |(ts, at)| (ts, now.saturating_sub(at) as u32));
		Frame::Ack {
			pipe,
			cum: self.next,
			limit: self.told_limit,
			ts,
			held_us: held,
			bits: &bits,
		}
		.encode()
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::cmp::Reverse;
	use std::collections::BinaryHeap;

	/// Send `total` bytes over a link; returns (time needed, packets sent, received bytes).
	struct Sim {
		loss: u64,
		reorder: u64,
		cut: std::ops::Range<Us>,
		/// The reader takes this many segments per ms.
		read: u64,
		window: u64,
	}

	impl Sim {
		fn run(&self, total: usize) -> (Us, u32) {
			let mut rng = 1u64;
			let mut hit = move |per_mille: u64| {
				rng = rng
					.wrapping_mul(6364136223846793005)
					.wrapping_add(1442695040888963407);
				(rng >> 33) % 1000 < per_mille
			};
			let (mut tx, mut rx, mut rtt) = (Tx::default(), Rx::new(self.window), Rtt::default());
			let src: Vec<u8> = (0..total).map(|i| (i * 7 + i / 251) as u8).collect();
			for c in src.chunks(PIECE) {
				tx.write(c.to_vec());
			}
			#[allow(clippy::type_complexity)] // (due, tie-break, direction, frame)
			let mut wire: BinaryHeap<Reverse<(Us, u32, bool, Vec<u8>)>> = BinaryHeap::new();
			let (mut now, mut n, mut got, mut segs, mut used) =
				(1_000_000, 0, Vec::new(), 0u64, 0u64);
			let t0 = now;
			while !tx.idle() {
				assert!(
					now < t0 + 120_000_000,
					"stuck: got {} of {total}",
					got.len()
				);
				let mut put = |forth: bool, f: Vec<u8>, now: Us| {
					n += 1;
					if !hit(self.loss) && !self.cut.contains(&(now - t0)) {
						let late = if hit(self.reorder) { 30_000 } else { 0 };
						wire.push(Reverse((now + 5_000 + late, n, forth, f)));
					}
				};
				// 8 packets per ms, 300 in flight.
				for _ in 0..8 {
					if tx.flying() < 300 * SEGMENT as u64 {
						if let Some(f) = tx.next(1, now) {
							put(true, f, now);
						}
					}
				}
				if tx.timeout(&rtt).is_some_and(|t| t <= now) && tx.on_timeout(now) {
					put(true, Frame::Probe { pipe: 1 }.encode(), now);
				}
				used = segs.min(used + self.read);
				if rx.ack_due(used).is_some_and(|t| t <= now) {
					put(false, rx.ack(1, used, now), now);
				}
				while wire.peek().is_some_and(|w| w.0 .0 <= now) {
					let Reverse((_, _, _, f)) = wire.pop().unwrap();
					match Frame::decode(&f).unwrap() {
						Frame::Data { seq, ts, data, .. } => {
							let mut out = Vec::new();
							rx.on_data(seq, ts, data, used, now, &mut out);
							segs += out.len() as u64;
							got.extend(out.into_iter().flatten());
							assert!(rx.ring.len() as u64 <= self.window);
						}
						Frame::Ack {
							cum,
							limit,
							ts,
							held_us,
							bits,
							..
						} => {
							tx.on_ack(cum, limit, ts, held_us, bits, &mut rtt, now)
								.unwrap();
						}
						Frame::Probe { .. } => rx.ask(),
						f => panic!("{f:?}"),
					}
				}
				now += 1_000;
			}
			assert!(got == src, "the stream arrived whole and in order");
			assert_eq!(tx.flying(), 0);
			(now - t0, n)
		}
	}

	use super::super::wire::PIECE;
	const PERFECT: Sim = Sim {
		loss: 0,
		reorder: 0,
		cut: 0..0,
		read: 1000,
		window: 4096,
	};
	const MB: usize = 1 << 20;

	#[test]
	fn a_clean_link_sends_nothing_twice() {
		let (_, n) = PERFECT.run(2 * MB);
		let segs = (2 * MB).div_ceil(SEGMENT) as u32;
		assert!(n < segs + segs / 8 + 20, "{n} packets for {segs} segments");
	}

	#[test]
	fn loss_and_reordering_are_repaired() {
		for loss in [10, 50, 100, 300] {
			Sim { loss, ..PERFECT }.run(MB);
		}
		let (_, n) = Sim {
			reorder: 100,
			..PERFECT
		}
		.run(4 * MB);
		let segs = (4 * MB).div_ceil(SEGMENT) as u32;
		// The wait for late packets is learned, so most of them are not sent again.
		assert!(n < segs * 130 / 100, "{n} packets for {segs} segments");
		Sim {
			loss: 50,
			reorder: 200,
			..PERFECT
		}
		.run(MB);
	}

	#[test]
	fn a_cut_link_goes_on_soon_after() {
		let (clean, _) = PERFECT.run(2 * MB);
		let (t, _) = Sim {
			cut: 100_000..5_100_000,
			..PERFECT
		}
		.run(2 * MB);
		assert!(
			t < clean + 5_000_000 + 1_500_000,
			"{t} us, {clean} without the cut"
		);
	}

	#[test]
	fn a_slow_reader_holds_the_sender_back_even_with_lost_window_updates() {
		Sim {
			read: 1,
			window: 64,
			loss: 200,
			..PERFECT
		}
		.run(MB / 2);
	}

	#[test]
	fn nonsense_from_the_peer_is_harmless() {
		let mut tx = Tx::default();
		let mut rtt = Rtt::default();
		assert_eq!(tx.on_ack(5, 10, 0, 0, &[], &mut rtt, 1000), None);
		tx.write(vec![1; 5000]);
		while tx.next(1, 1000).is_some() {}
		assert!(tx
			.on_ack(
				0,
				u64::MAX,
				999_999,
				u32::MAX,
				&[0xff; 1024],
				&mut rtt,
				2000
			)
			.is_some());
		assert!(tx.limit <= WINDOW_MAX);

		let mut rx = Rx::new(32);
		let mut out = Vec::new();
		rx.on_data(u64::MAX, 0, &[1], 0, 0, &mut out);
		rx.on_data(32, 0, &[1], 0, 0, &mut out);
		rx.on_data(1, 0, &[0; SEGMENT + 1], 0, 0, &mut out);
		assert!(out.is_empty() && rx.ring.is_empty());
	}
}
