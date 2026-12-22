//! Re-sending of requests that are one datagram: on a lossy link the request, or the answer to
//! it, can simply be lost. A request is repeated with a growing gap until it is answered.

use tokio::time::{Duration, Instant};

use crate::service::media::{TAG_AUDIO, TAG_VIDEO};

/// The first gap, after the first send, and the longest one: each gap is twice the last.
const FIRST_GAP: Duration = Duration::from_millis(800);
const MAX_GAP: Duration = Duration::from_millis(3200);
/// A session request is repeated at most this long after its first send (5 copies). Must stay
/// under the 20 s a host waits for a password confirmation (`service::pake`): a copy that came
/// after it would start a second password check. The copies must also stay well under the 16
/// messages that wait reads.
const LIMIT: Duration = Duration::from_secs(15);

/// When to send again: `first` after the start, then after twice the last gap, never past `limit`.
pub(super) struct Backoff {
	next: Instant,
	gap: Duration,
	end: Instant,
}

impl Backoff {
	pub(super) fn new(first: Duration, limit: Duration) -> Self {
		let now = Instant::now();
		Self {
			next: now + first,
			gap: first,
			end: now + limit,
		}
	}

	/// The time of the next copy; `None` once `limit` is over.
	pub(super) fn due(&self) -> Option<Instant> {
		(self.next < self.end).then_some(self.next)
	}

	/// A copy goes out now.
	pub(super) fn sent(&mut self) {
		self.gap = (self.gap * 2).min(MAX_GAP);
		self.next = Instant::now() + self.gap;
	}
}

/// What ends the repeats of a session request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
	/// The host's verdict; `service::auth` calls [`Resend::stop`].
	Verdict,
	/// The host's `Ok`, or its first media packet. Not repeated after either: a second
	/// `StartStream` can restart the capture of a host that is still starting it.
	Stream,
}

struct Pending {
	msgs: Vec<Vec<u8>>,
	backoff: Backoff,
	until: Until,
}

/// The password attempt that is waiting for its verdict.
pub(crate) struct Attempt {
	pub(crate) password: String,
	pub(crate) since: Instant,
}

/// The session's unanswered request. `Session::recv` sends the copies, so they go out only while
/// the caller reads the session and nothing is waiting to be read.
#[derive(Default)]
pub(crate) struct Resend {
	pending: Option<Pending>,
	/// Client: see [`Attempt`]. Kept after the last copy, until the verdict.
	pub(crate) attempt: Option<Attempt>,
	/// Host: the last password offer checked, to know a copy of it.
	pub(crate) last_offer: Option<crate::service::pake::Offer>,
	/// Empty access probes sent as copies, each good for one more `NeedPassword` than the caller
	/// asked for (see [`Resend::is_extra_ask`]).
	extra_probes: u32,
	/// `Launch` requests whose `Ok` is still to come: it looks like the one to `StartStream`.
	launches: u32,
}

impl Resend {
	fn start(&mut self, msgs: Vec<Vec<u8>>, until: Until) {
		self.pending = Some(Pending {
			msgs,
			backoff: Backoff::new(FIRST_GAP, LIMIT),
			until,
		});
	}

	pub(crate) fn until_verdict(&mut self, msgs: Vec<Vec<u8>>) {
		self.start(msgs, Until::Verdict);
	}

	pub(crate) fn until_stream(&mut self, msg: Vec<u8>) {
		self.start(vec![msg], Until::Stream);
	}

	pub(crate) fn launched(&mut self) {
		self.launches += 1;
	}

	/// The verdict is in.
	pub(crate) fn stop(&mut self) {
		self.pending = None;
		self.attempt = None;
	}

	/// The messages of the unanswered request, to send again.
	pub(crate) fn copies(&mut self) -> Vec<Vec<u8>> {
		let msgs = self
			.pending
			.as_ref()
			.map(|p| p.msgs.clone())
			.unwrap_or_default();
		if msgs.iter().any(|m| m == crate::service::PROBE_BYTES) {
			self.extra_probes += 1;
		}
		msgs
	}

	/// Whether a `NeedPassword` only answers one of our copies, and must not reach the caller:
	/// it would read it as the refusal of a password it sent since. `offered` = a password offer
	/// is out and the host has not replied to it, so it cannot have refused it yet.
	pub(crate) fn is_extra_ask(&mut self, offered: bool) -> bool {
		let extra = self.extra_probes > 0 && (offered || self.pending.is_none());
		if extra {
			self.extra_probes -= 1;
		}
		extra
	}

	pub(super) fn due(&self) -> Option<Instant> {
		self.pending.as_ref()?.backoff.due()
	}

	/// The copies to send now.
	pub(super) fn take_due(&mut self) -> Vec<Vec<u8>> {
		if let Some(p) = &mut self.pending {
			p.backoff.sent();
		}
		self.copies()
	}

	/// Look at a received payload: does it answer the stream request?
	pub(super) fn on_inbound(&mut self, bytes: &[u8]) {
		let waiting = self
			.pending
			.as_ref()
			.is_some_and(|p| p.until == Until::Stream);
		if !waiting && self.launches == 0 {
			return;
		}
		match bytes {
			[TAG_VIDEO | TAG_AUDIO, _, ..] => self.launches = 0,
			crate::service::OK_BYTES if self.launches > 0 => {
				self.launches -= 1;
				return;
			}
			crate::service::OK_BYTES => {}
			_ => return,
		}
		if waiting {
			self.pending = None;
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const VIDEO: &[u8] = &[TAG_VIDEO, 0x80];

	#[tokio::test(start_paused = true)]
	async fn copies_are_spaced_out_and_bounded() {
		let mut r = Resend::default();
		let t0 = Instant::now();
		r.until_stream(vec![1]);
		let mut at = Vec::new();
		while let Some(due) = r.due() {
			tokio::time::sleep_until(due).await;
			assert_eq!(r.take_due(), [vec![1]]);
			at.push((Instant::now() - t0).as_millis());
		}
		assert_eq!(at, [800, 2400, 5600, 8800, 12_000]);
	}

	#[tokio::test]
	async fn media_or_the_answer_ends_a_stream_request() {
		for answer in [VIDEO, crate::service::OK_BYTES] {
			let mut r = Resend::default();
			r.until_stream(vec![1]);
			// A pong and a bandwidth-probe packet say nothing about the request.
			r.on_inbound(b"\"Pong\"");
			r.on_inbound(&[crate::service::media::TAG_PROBE, 0]);
			assert!(r.due().is_some());
			r.on_inbound(answer);
			assert!(r.due().is_none());
		}
	}

	#[tokio::test]
	async fn the_answer_to_a_launch_is_not_the_one_to_the_stream_request() {
		let mut r = Resend::default();
		r.launched();
		r.until_stream(vec![1]);
		r.on_inbound(crate::service::OK_BYTES);
		assert!(r.due().is_some());
		r.on_inbound(crate::service::OK_BYTES);
		assert!(r.due().is_none());
	}

	#[tokio::test]
	async fn only_the_answers_to_copies_are_held_back() {
		let mut r = Resend::default();
		r.until_verdict(vec![crate::service::PROBE_BYTES.to_vec()]);
		assert!(!r.is_extra_ask(false));
		r.take_due();
		// The first answer is the caller's, the one to the copy is not, the next one is again.
		assert!(!r.is_extra_ask(false));
		r.stop();
		assert!(r.is_extra_ask(false));
		assert!(!r.is_extra_ask(false));
		// A refusal is never held back: the host replied to the offer before.
		r.until_verdict(vec![crate::service::PROBE_BYTES.to_vec()]);
		r.take_due();
		assert!(!r.is_extra_ask(false));
	}

	#[tokio::test]
	async fn a_stream_answer_does_not_end_a_password_check() {
		let mut r = Resend::default();
		r.until_verdict(vec![vec![1]]);
		r.on_inbound(crate::service::OK_BYTES);
		r.on_inbound(VIDEO);
		assert!(r.due().is_some());
		r.stop();
		assert!(r.due().is_none());
	}
}
