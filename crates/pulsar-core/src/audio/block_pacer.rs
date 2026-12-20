//! Host side: a wall clock that hands out fixed audio blocks at a steady sample rate, for a
//! pacer thread that drains a buffer into the encoder (no bursts, no drift).

use std::time::{Duration, Instant};

/// Counts the blocks of `block` frames due at `rate` frames/s since `start`. A backlog of more
/// than `max_stall` (the thread stalled) is not burst out: the clock resumes from now, on the
/// block grid.
#[derive(Debug, Clone)]
pub struct BlockClock {
	start: Instant,
	rate: u32,
	block: u64,
	/// `max_stall` in frames.
	stall_frames: u64,
	/// Frames handed out so far.
	sent: u64,
}

impl BlockClock {
	/// A clock starting at `start` with nothing sent.
	pub fn new(start: Instant, rate: u32, block: usize, max_stall: Duration) -> Self {
		Self {
			start,
			rate,
			block: block as u64,
			stall_frames: max_stall.as_micros() as u64 * rate as u64 / 1_000_000,
			sent: 0,
		}
	}

	/// The blocks due at `now`, counted as sent: produce exactly this many.
	pub fn blocks_due(&mut self, now: Instant) -> u64 {
		let due = (now.saturating_duration_since(self.start).as_secs_f64() * self.rate as f64) as u64;
		if due > self.sent + self.stall_frames {
			// The thread stalled: don't burst the backlog out; resume from now.
			self.sent = due - due % self.block;
		}
		let n = due.saturating_sub(self.sent) / self.block;
		self.sent += n * self.block;
		n
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn blocks_come_at_the_sample_rate() {
		let t0 = Instant::now();
		let mut c = BlockClock::new(t0, 48_000, 240, Duration::from_millis(200));
		assert_eq!(c.blocks_due(t0), 0);
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(4)), 0, "a block is 5 ms");
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(5)), 1);
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(5)), 0, "already sent");
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(22)), 3, "a late wake catches up");
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(25)), 1);
	}

	#[test]
	fn a_stall_resumes_from_now_without_a_burst() {
		let t0 = Instant::now();
		let mut c = BlockClock::new(t0, 48_000, 240, Duration::from_millis(200));
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(200)), 40, "200 ms is not a stall yet");
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(1_002)), 0, "a stall: nothing burst");
		assert_eq!(c.blocks_due(t0 + Duration::from_millis(1_007)), 1, "back on the block grid");
	}
}
