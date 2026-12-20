//! When DualSense traffic goes out: the host's `Ds5Output` (sent on change, re-sent every
//! [`STATE_REFRESH`] so a lost datagram does not leave triggers / lightbar stale) and the
//! client's `Ds5Input` (≤ 250 Hz, latest wins, [`INPUT_KEEPALIVE`] while unchanged).
//!
//! Pure gates over `(last sent, when)`; the caller sends and then records the send, so a
//! failed send is retried on the next poll.

use std::time::{Duration, Instant};

/// The host re-sends the merged pad state (`Ds5Output`) at least this often.
pub const STATE_REFRESH: Duration = Duration::from_millis(500);

/// Least gap between two `Ds5Input` sends (250 Hz).
pub const INPUT_GAP: Duration = Duration::from_millis(4);
/// Send the input at least this often even if unchanged (keepalive, like `GamepadSlot`).
pub const INPUT_KEEPALIVE: Duration = Duration::from_secs(1);

/// Send a value when it changed or when the last send is [`refresh`](Self::new) old.
#[derive(Clone, Debug)]
pub struct ChangeOrRefresh<T> {
	sent: Option<(T, Instant)>,
	refresh: Duration,
}

impl<T: PartialEq + Copy> ChangeOrRefresh<T> {
	pub fn new(refresh: Duration) -> Self {
		Self {
			sent: None,
			refresh,
		}
	}

	/// Whether `v` should go out now: nothing sent yet, a change, or the refresh is due.
	pub fn due(&self, v: &T, now: Instant) -> bool {
		match &self.sent {
			Some((last, at)) => last != v || now.saturating_duration_since(*at) >= self.refresh,
			None => true,
		}
	}

	/// `v` went out at `now`.
	pub fn mark_sent(&mut self, v: T, now: Instant) {
		self.sent = Some((v, now));
	}

	/// The last value sent, if any.
	pub fn last(&self) -> Option<T> {
		self.sent.map(|(v, _)| v)
	}
}

impl<T: PartialEq + Copy> Default for ChangeOrRefresh<T> {
	/// The host's `Ds5Output` cadence ([`STATE_REFRESH`]).
	fn default() -> Self {
		Self::new(STATE_REFRESH)
	}
}

/// Pad input pacing: a changed report goes out once the send gap passed, an unchanged one
/// is repeated as a keepalive.
#[derive(Clone, Debug)]
pub struct InputPacer<T> {
	sent: Option<(T, Instant)>,
	gap: Duration,
	keepalive: Duration,
}

impl<T: PartialEq + Copy> InputPacer<T> {
	/// `gap` = least time between two sends; `keepalive` = resend an unchanged value this
	/// often (expected to be ≥ `gap`).
	pub fn new(gap: Duration, keepalive: Duration) -> Self {
		Self {
			sent: None,
			gap,
			keepalive,
		}
	}

	/// Whether `v` should go out now: nothing sent yet, or the send gap passed and `v`
	/// changed or the keepalive is due.
	pub fn due(&self, v: &T, now: Instant) -> bool {
		match &self.sent {
			Some((last, at)) => {
				let e = now.saturating_duration_since(*at);
				e >= self.gap && (last != v || e >= self.keepalive)
			}
			None => true,
		}
	}

	/// `v` went out at `now`.
	pub fn mark_sent(&mut self, v: T, now: Instant) {
		self.sent = Some((v, now));
	}

	/// The last value sent, if any.
	pub fn last(&self) -> Option<T> {
		self.sent.map(|(v, _)| v)
	}
}

impl<T: PartialEq + Copy> Default for InputPacer<T> {
	/// The DualSense input cadence ([`INPUT_GAP`], [`INPUT_KEEPALIVE`]).
	fn default() -> Self {
		Self::new(INPUT_GAP, INPUT_KEEPALIVE)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn change_or_refresh_sends_changes_at_once_and_repeats_slowly() {
		let mut g = ChangeOrRefresh::<u8>::default();
		let t0 = Instant::now();
		assert!(g.due(&1, t0), "first value");
		g.mark_sent(1, t0);
		assert!(!g.due(&1, t0 + Duration::from_millis(10)));
		assert!(
			g.due(&2, t0 + Duration::from_millis(1)),
			"a change goes at once"
		);
		assert!(g.due(&1, t0 + STATE_REFRESH), "refresh");
		assert_eq!(g.last(), Some(1));
	}

	#[test]
	fn input_pacer_holds_the_gap_and_keeps_alive() {
		let mut p = InputPacer::<u8>::default();
		let t0 = Instant::now();
		assert!(p.due(&1, t0));
		p.mark_sent(1, t0);
		assert!(!p.due(&2, t0 + Duration::from_millis(1)), "inside the gap");
		assert!(p.due(&2, t0 + INPUT_GAP), "changed, gap passed");
		assert!(!p.due(&1, t0 + Duration::from_millis(500)), "unchanged");
		assert!(p.due(&1, t0 + INPUT_KEEPALIVE), "keepalive");
		assert_eq!(p.last(), Some(1));
	}
}
