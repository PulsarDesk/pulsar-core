//! When a host tells the client its input does not reach this host
//! (`DataMsg::InputUnavailable`), and when it retries the failed injector or the preflight.
//!
//! Pure per-session state: the caller runs the preflight / opens the injector and sends the
//! notice; [`NoticeGate`] only decides when.
//!
//! * The client hears one cause at most every [`NOTICE_REPEAT`] (another cause at once).
//! * A desktop injector that failed to open is retried at most every [`OPEN_RETRY`], so a
//!   fix (the uinput rule) also heals the running session.
//! * The preflight runs until it passes once; while it fails, at most every
//!   [`NOTICE_REPEAT`].

use std::time::{Duration, Instant};

use super::InputFailure;

/// The client hears the same cause at most this often (a still-failing preflight, a failed
/// injector open).
pub const NOTICE_REPEAT: Duration = Duration::from_secs(60);
/// A desktop injector that failed to open is retried at most this often (on input).
pub const OPEN_RETRY: Duration = Duration::from_secs(5);

/// Whether the client may hear about `f` now, given `told` (the last cause it heard, and
/// when); records it if so. Another cause at once, the same one after [`NOTICE_REPEAT`].
pub fn notice_due(
	told: &mut Option<(InputFailure, Instant)>,
	f: InputFailure,
	now: Instant,
) -> bool {
	match *told {
		Some((g, t)) if g == f && now.duration_since(t) < NOTICE_REPEAT => false,
		_ => {
			*told = Some((f, now));
			true
		}
	}
}

/// One session's input-notice cadence.
#[derive(Clone, Debug, Default)]
pub struct NoticeGate {
	/// The last cause the client heard, and when ([`notice_due`]).
	told: Option<(InputFailure, Instant)>,
	/// The preflight passed in this session (it is not run again).
	preflight_ok: bool,
	preflight_at: Option<Instant>,
	/// The desktop injector's last failed open (retried after [`OPEN_RETRY`]).
	open_failed_at: Option<Instant>,
}

impl NoticeGate {
	pub fn new() -> Self {
		Self::default()
	}

	/// Whether the client may hear about `f` now (and if so, records it).
	pub fn notice_due(&mut self, f: InputFailure, now: Instant) -> bool {
		notice_due(&mut self.told, f, now)
	}

	/// Whether to (re)try opening the desktop injector now: never tried, or the last failure
	/// is [`OPEN_RETRY`] old (a fixed permission then heals the running session).
	pub fn open_due(&self, now: Instant) -> bool {
		self.open_failed_at
			.is_none_or(|t| now.duration_since(t) >= OPEN_RETRY)
	}

	/// The desktop injector opened. Returns true when it had failed before (the cause was
	/// fixed meanwhile): the notice and preflight state start over.
	pub fn opened(&mut self) -> bool {
		if self.open_failed_at.take().is_some() {
			self.told = None;
			self.preflight_ok = false;
			self.preflight_at = None;
			true
		} else {
			false
		}
	}

	/// The desktop injector could not be created at `now`.
	pub fn open_failed(&mut self, now: Instant) {
		self.open_failed_at = Some(now);
	}

	/// Whether to run the preflight now (and if so, records the run): not once it passed,
	/// and while it fails at most every [`NOTICE_REPEAT`].
	pub fn preflight_due(&mut self, now: Instant) -> bool {
		if self.preflight_ok
			|| self
				.preflight_at
				.is_some_and(|t| now.duration_since(t) < NOTICE_REPEAT)
		{
			return false;
		}
		self.preflight_at = Some(now);
		true
	}

	/// The preflight passed: it is not run again in this session.
	pub fn preflight_passed(&mut self) {
		self.preflight_ok = true;
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn client_hears_a_cause_once_a_minute_and_another_cause_at_once() {
		let mut told = None;
		let t0 = Instant::now();
		assert!(notice_due(&mut told, InputFailure::UinputDenied, t0));
		// The failed injector open right after the preflight (same cause): not twice.
		assert!(!notice_due(
			&mut told,
			InputFailure::UinputDenied,
			t0 + Duration::from_secs(5)
		));
		assert!(notice_due(
			&mut told,
			InputFailure::Other,
			t0 + Duration::from_secs(6)
		));
		assert!(notice_due(
			&mut told,
			InputFailure::UinputDenied,
			t0 + Duration::from_secs(7)
		));
		assert!(notice_due(
			&mut told,
			InputFailure::UinputDenied,
			t0 + Duration::from_secs(7) + NOTICE_REPEAT
		));
	}

	#[test]
	fn failed_open_is_retried_slowly_and_a_fix_starts_over() {
		let mut g = NoticeGate::new();
		let t0 = Instant::now();
		assert!(g.open_due(t0));
		assert!(!g.opened(), "no failure before");
		g.open_failed(t0);
		assert!(g.notice_due(InputFailure::UinputDenied, t0));
		assert!(!g.open_due(t0 + Duration::from_secs(1)));
		assert!(g.open_due(t0 + OPEN_RETRY));
		assert!(g.opened(), "fixed meanwhile");
		assert!(
			g.notice_due(InputFailure::UinputDenied, t0 + OPEN_RETRY),
			"told state cleared"
		);
	}

	#[test]
	fn preflight_runs_until_it_passes_and_retries_slowly() {
		let mut g = NoticeGate::new();
		let t0 = Instant::now();
		assert!(g.preflight_due(t0));
		assert!(!g.preflight_due(t0 + Duration::from_secs(1)));
		assert!(g.preflight_due(t0 + NOTICE_REPEAT));
		g.preflight_passed();
		assert!(!g.preflight_due(t0 + NOTICE_REPEAT * 3));
	}
}
