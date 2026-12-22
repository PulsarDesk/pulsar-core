//! How fast file data may leave: below video, audio and input on the same path.
//!
//! The copy watches the round trip its own packets see. As long as they do not queue it speeds up;
//! once they wait longer than a small target it slows down below what gets through, well before the
//! stream's own controller (`adapt`) reacts, so the stream keeps the link and the copy takes what
//! is left. While a stream runs the target is tighter and the growth slower.
//!
//! Wi-Fi also loses packets at random, which is no reason to slow down, and a policer drops without
//! any queue, which is. Told apart by trying: when loss rises, the rate goes down for a moment. The
//! loss stays: it is the link's, and is ignored from then on. It goes away: it was ours.
//!
//! Pure: every call takes the time.

use super::pipe::Us;

/// Queueing the copy may cause (µs), alone and next to a stream.
const TARGET_ALONE: f64 = 25_000.0;
const TARGET_STREAM: f64 = 8_000.0;
pub const RATE_MIN: f64 = 64.0 * 1024.0;
const RATE_MAX: f64 = 400e6;
const RATE_START: f64 = 1e6;
/// The shortest time between two decisions.
const EPOCH: Us = 40_000;
/// The uncongested round trip is the least one of the last one to two of these.
const BASE_WINDOW: Us = 15_000_000;
/// Loss that counts as the link's own at most.
const LOSS_OWN_MAX: f64 = 0.25;
/// Room for an oversleeping timer (15.6 ms on Windows).
const BURST_MAX: Us = 16_000;

#[derive(Default)]
struct Epoch {
	start: Us,
	sent: u64,
	bytes: u64,
	rtt: Option<Us>,
	samples: u32,
}

enum LossTest {
	Watch,
	/// The rate was cut at loss `loss`; packets sent before `from` say nothing about it.
	Try {
		loss: f64,
		rate: f64,
		from: Us,
	},
}

pub struct Cc {
	rate: f64,
	cap: f64,
	tokens: f64,
	refilled: Us,
	streaming: bool,
	startup: bool,
	epoch: Epoch,
	/// Least round trip of the previous and the current window.
	base: [Us; 2],
	base_from: Us,
	/// Half speed until then, so the queue drains and `base` can be seen.
	drain_until: Us,
	/// About the rate that worked before the last cuts: up to near it the way back is short.
	good: f64,
	/// Queueing (µs) seen last.
	queue: f64,
	/// No further cut before this.
	cut_until: Us,
	/// No growth before this.
	hold_until: Us,
	pkts: u32,
	lost: u32,
	loss_from: Us,
	loss_own: f64,
	test: LossTest,
}

impl Cc {
	pub fn new(now: Us) -> Self {
		Self {
			rate: RATE_START,
			cap: RATE_MAX,
			tokens: 0.0,
			refilled: now,
			streaming: false,
			startup: true,
			epoch: Epoch {
				start: now,
				..Epoch::default()
			},
			base: [Us::MAX; 2],
			base_from: now,
			drain_until: 0,
			good: 0.0,
			queue: 0.0,
			cut_until: 0,
			hold_until: 0,
			pkts: 0,
			lost: 0,
			loss_from: now,
			loss_own: 0.0,
			test: LossTest::Watch,
		}
	}

	/// Bytes per second at the moment, and the loss taken for the link's own, for the log.
	pub fn state(&self) -> (f64, f64) {
		(self.pace(), self.loss_own)
	}

	pub fn streaming(&self) -> bool {
		self.streaming
	}

	pub fn set_streaming(&mut self, on: bool, now: Us) {
		if on && !self.streaming {
			// The stream is finding its rate just now.
			self.rate = (self.rate / 2.0).max(RATE_MIN);
			self.hold_until = now + 1_000_000;
			// Nothing was copied yet: the first copy still finds its rate quickly.
			self.startup &= self.epoch.sent == 0;
		}
		self.streaming = on;
	}

	/// A limit from outside: the relay's, less what the stream takes of it.
	pub fn set_cap(&mut self, bytes_per_s: Option<f64>) {
		self.cap = bytes_per_s.unwrap_or(RATE_MAX).clamp(RATE_MIN, RATE_MAX);
	}

	fn pace(&self) -> f64 {
		self.rate.min(self.cap)
	}

	/// The stream on this path lost this share of its packets for good: make room at once, unless
	/// the link itself loses that much.
	pub fn stream_suffers(&mut self, loss: f64, now: Us) {
		if loss > self.loss_own && now >= self.hold_until {
			self.rate = (self.rate * 0.6).max(RATE_MIN);
			self.hold_until = now + 2_000_000;
			self.startup = false;
		}
	}

	fn base(&self) -> Us {
		self.base[0].min(self.base[1])
	}

	fn target(&self) -> f64 {
		if self.streaming {
			TARGET_STREAM
		} else {
			TARGET_ALONE
		}
	}

	/// Bytes that may be on their way: two targets' worth of queue and some slack for late
	/// acknowledgements. Keeps a stalled link from filling up.
	pub fn window(&self) -> u64 {
		let base = if self.base() == Us::MAX {
			100_000
		} else {
			self.base()
		};
		(self.pace() * (base as f64 + 2.0 * self.target() + 30_000.0) / 1e6) as u64 + 32 * 1024
	}

	fn refill(&mut self, now: Us) {
		let dt = now.saturating_sub(self.refilled).min(BURST_MAX) as f64 / 1e6;
		self.refilled = now;
		let rate = if now < self.drain_until {
			self.pace() / 2.0
		} else {
			self.pace()
		};
		self.tokens =
			(self.tokens + rate * dt).min((self.pace() * BURST_MAX as f64 / 1e6).max(4800.0));
	}

	/// May a packet leave now? Otherwise: when.
	pub fn ready(&mut self, now: Us) -> Result<(), Us> {
		self.refill(now);
		if self.tokens > 0.0 {
			return Ok(());
		}
		Err(now + ((1.0 - self.tokens) / self.pace() * 1e6) as Us + 1)
	}

	/// Nothing to send: an unused pace is not saved up.
	pub fn idle(&mut self) {
		self.tokens = self.tokens.min(self.pace() * 0.002);
	}

	pub fn on_sent(&mut self, bytes: usize) {
		self.tokens -= bytes as f64;
		self.epoch.sent += bytes as u64;
	}

	pub fn on_ack(&mut self, a: &super::pipe::Acked, now: Us) {
		self.epoch.bytes += a.bytes;
		if let Some(r) = a.rtt {
			self.epoch.rtt = Some(self.epoch.rtt.map_or(r, |e| e.min(r)));
			self.epoch.samples += 1;
			self.base[1] = self.base[1].min(r);
		}
		if now >= self.loss_from {
			self.pkts += a.pkts + a.lost;
			self.lost = (self.lost + a.lost).saturating_sub(a.not_lost);
			self.judge_loss(now);
		}
		let len = now.saturating_sub(self.epoch.start);
		let rtt = if self.base() == Us::MAX {
			0
		} else {
			self.base()
		};
		// The least of a few: one late answer on a busy machine or a Wi-Fi link is no queue.
		if len >= EPOCH.max(rtt) && (self.epoch.samples >= 5 || len >= 200_000) {
			if let Some(r) = self.epoch.rtt {
				self.judge_delay(r, len, now);
				self.epoch = Epoch {
					start: now,
					..Epoch::default()
				};
			}
		}
		if now.saturating_sub(self.base_from) >= BASE_WINDOW {
			self.base = [self.base[1], Us::MAX];
			self.base_from = now;
			self.drain_until = now + (2 * self.base()).clamp(60_000, 400_000);
		}
	}

	fn judge_delay(&mut self, rtt: Us, len: Us, now: Us) {
		let queue = (rtt - self.base().min(rtt)) as f64;
		let target = self.target();
		let through = self.epoch.bytes as f64 * 1e6 / len as f64;
		let before = std::mem::replace(&mut self.queue, queue);
		if queue > target {
			// A few small packets (the receiving side's reports) neither cause a queue nor say much
			// about it.
			if (self.epoch.sent as f64) * 1e6 / (len as f64) < 0.1 * self.pace()
				&& self.rate > 0.25 * RATE_START
			{
				return;
			}
			// The last cut is still working its way through the queue.
			if now < self.cut_until || (queue < 0.85 * before && !self.startup) {
				return;
			}
			self.cut_until = now + rtt + EPOCH;
			let over = ((queue - target) / target).min(1.0);
			let to = self.rate.min(through.max(self.rate / 2.0)) * (0.95 - 0.25 * over);
			self.good = (self.good * 0.9).max(self.rate);
			self.rate = to.max(RATE_MIN);
			self.startup = false;
			return;
		}
		if self.startup && queue > target / 2.0 {
			self.startup = false;
		}
		// Growth means something only while the pace is really used.
		let used = self.epoch.sent as f64 * 1e6 / len as f64 > 0.7 * self.rate;
		if !used
			|| now < self.hold_until
			|| now < self.drain_until
			|| matches!(self.test, LossTest::Try { .. })
		{
			return;
		}
		let step = if self.startup {
			if self.streaming {
				0.25
			} else {
				0.5
			}
		} else {
			let g = match self.streaming {
				_ if self.rate < 0.6 * self.good => 0.1,
				true => 0.03,
				false => 0.05,
			};
			g * (1.0 - queue / target) * (len as f64 / EPOCH as f64).min(3.0)
		};
		self.rate = (self.rate * (1.0 + step)).min(self.cap);
	}

	fn judge_loss(&mut self, now: Us) {
		let took = now.saturating_sub(self.loss_from);
		if self.pkts < 40 || took < 100_000 || (self.pkts < 300 && took < 1_000_000) {
			return;
		}
		let (n, loss) = (self.pkts as f64, self.lost as f64 / self.pkts as f64);
		(self.pkts, self.lost, self.loss_from) = (0, 0, now);
		match self.test {
			LossTest::Try {
				loss: before,
				rate,
				from,
			} => {
				if now < from {
					return;
				}
				self.test = LossTest::Watch;
				if loss > 0.6 * before {
					self.loss_own = loss.min(LOSS_OWN_MAX);
					self.rate = self.rate.max(rate * 0.95).min(self.cap);
				} else {
					self.hold_until = now + if self.streaming { 2_500_000 } else { 1_000_000 };
				}
			}
			LossTest::Watch => {
				let noise = (self.loss_own.max(0.005) * (1.0 - self.loss_own) / n).sqrt();
				if loss > self.loss_own + 0.015 + 2.5 * noise {
					self.test = LossTest::Try {
						loss,
						rate: self.rate,
						from: now,
					};
					self.rate = (self.rate * 0.75f64.min(1.0 - loss)).max(RATE_MIN);
					self.startup = false;
					// The packets already on their way were sent at the old rate.
					let rtt = if self.base() == Us::MAX {
						100_000
					} else {
						self.base()
					};
					self.loss_from = now + rtt * 2 + 50_000;
				} else if loss < self.loss_own {
					self.loss_own += (loss - self.loss_own) * 0.1;
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::super::pipe::Acked;
	use super::*;
	use std::collections::VecDeque;

	/// A bottleneck shared with a constant stream, in 1 ms steps of 1000-byte packets.
	struct Net {
		mbit: f64,
		/// Tail drop beyond this much queue (ms).
		queue_ms: f64,
		loss: f64,
		stream_mbit: f64,
	}

	struct Seen {
		/// Mean rate that got through over the second half (Mbit/s).
		through: f64,
		/// Queueing delay (ms): median and 95 % over the second half.
		p50: f64,
		p95: f64,
		stream_lost: f64,
	}

	fn run(net: Net, secs: u64) -> Seen {
		let mut cc = Cc::new(0);
		cc.set_streaming(net.stream_mbit > 0.0, 0);
		let mut rng = 9u64;
		let mut roll = move || {
			rng = rng
				.wrapping_mul(6364136223846793005)
				.wrapping_add(1442695040888963407);
			(rng >> 33) as f64 / (1u64 << 31) as f64
		};
		let per_ms = net.mbit * 125.0;
		let mut backlog = 0.0f64;
		let mut acks: VecDeque<(Us, Us, bool)> = VecDeque::new();
		let (mut flying, mut stream_due) = (0u64, 0.0);
		let (mut through, mut queues) = (0u64, Vec::new());
		let (mut st, mut sl) = (0u32, 0u32);
		let half = secs * 500_000;
		for ms in 0..secs * 1000 {
			let now = ms * 1000;
			backlog = (backlog - per_ms).max(0.0);
			stream_due += net.stream_mbit * 125.0;
			while stream_due >= 1000.0 {
				stream_due -= 1000.0;
				st += 1;
				if backlog / per_ms > net.queue_ms {
					sl += 1;
				} else {
					backlog += 1000.0;
				}
			}
			while flying * 1000 < cc.window() && cc.ready(now).is_ok() {
				cc.on_sent(1000);
				flying += 1;
				let q = backlog / per_ms;
				let ok = q <= net.queue_ms && roll() >= net.loss;
				if ok {
					backlog += 1000.0;
				}
				// A loss shows when the next packet arrives.
				acks.push_back((now + 10_000 + (q * 1000.0) as Us, now, ok));
			}
			let mut a = Acked::default();
			while acks.front().is_some_and(|x| x.0 <= now) {
				let (at, sent, ok) = acks.pop_front().unwrap();
				flying -= 1;
				if ok {
					a.pkts += 1;
					a.bytes += 1000;
					a.rtt = Some(at - sent);
				} else {
					a.lost += 1;
				}
			}
			if a != Acked::default() {
				cc.on_ack(&a, now);
			}
			if now > half {
				through += a.bytes;
				queues.push(backlog / per_ms);
			}
		}
		queues.sort_by(f64::total_cmp);
		Seen {
			through: through as f64 * 8.0 / half as f64,
			p50: queues[queues.len() / 2],
			p95: queues[queues.len() * 95 / 100],
			stream_lost: sl as f64 / st.max(1) as f64,
		}
	}

	const LINK: Net = Net {
		mbit: 100.0,
		queue_ms: 200.0,
		loss: 0.0,
		stream_mbit: 0.0,
	};

	#[test]
	fn alone_it_fills_the_link_without_filling_its_queue() {
		for mbit in [10.0, 100.0, 500.0] {
			let s = run(Net { mbit, ..LINK }, 30);
			eprintln!("{} {} {}", s.through, s.p50, s.p95);
			assert!(s.through > 0.85 * mbit, "{mbit}: {} Mbit/s", s.through);
			assert!(s.p95 < 60.0, "{mbit}: queue {} ms", s.p95);
		}
	}

	#[test]
	fn next_to_a_stream_it_takes_what_is_left() {
		for stream_mbit in [5.0, 20.0, 60.0] {
			let s = run(
				Net {
					stream_mbit,
					..LINK
				},
				40,
			);
			eprintln!("{} {} {}", s.through, s.p50, s.p95);
			assert!(
				s.through > 0.7 * (100.0 - stream_mbit),
				"{stream_mbit}: {} Mbit/s",
				s.through
			);
			assert!(
				s.p50 < 10.0 && s.p95 < 20.0,
				"{stream_mbit}: queue {} / {} ms",
				s.p50,
				s.p95
			);
			assert_eq!(s.stream_lost, 0.0);
		}
	}

	#[test]
	fn random_loss_does_not_slow_it_down() {
		for loss in [0.01, 0.03, 0.05, 0.10] {
			let s = run(Net { loss, ..LINK }, 40);
			eprintln!("{} {} {}", s.through, s.p50, s.p95);
			assert!(
				s.through > 0.65 * 100.0 * (1.0 - loss),
				"{loss}: {} Mbit/s",
				s.through
			);
		}
	}

	/// No queue to feel, only drops: the copy must not push the stream's packets out.
	#[test]
	fn a_policer_is_noticed_by_its_loss() {
		let s = run(
			Net {
				mbit: 50.0,
				queue_ms: 2.0,
				stream_mbit: 20.0,
				..LINK
			},
			60,
		);
		eprintln!("{} {} {}", s.through, s.p50, s.p95);
		assert!(s.through > 15.0, "{} Mbit/s", s.through);
		assert!(s.stream_lost < 0.02, "stream loss {}", s.stream_lost);
	}

	#[test]
	fn a_dead_link_does_not_fill_up() {
		let mut cc = Cc::new(0);
		let mut sent = 0;
		for now in (0..5_000_000).step_by(1000) {
			while sent < cc.window() && cc.ready(now).is_ok() {
				cc.on_sent(1000);
				sent += 1000;
			}
		}
		assert!(sent < 1_000_000, "{sent}");
	}
}
