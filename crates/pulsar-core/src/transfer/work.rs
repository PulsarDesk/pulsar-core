//! What the threads that read and write files share: their ends of a pipe, stopping, and reports.
//!
//! Files are read and written on plain threads, one per transfer and side, so a slow disk never
//! holds up the session. The queues between them and the network are bounded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{mpsc as std_mpsc, Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify};

use super::store::{self, Progress};
use super::wire::{Control, Problem, Record, Records};
use super::{Config, Question, Reason, State, Status, PROBLEMS_KEPT, SAVED_KEPT};

/// Tells a worker to end, and why.
#[derive(Default)]
pub struct Stop {
	on: AtomicBool,
	/// The worker is about to tell its last status.
	over: AtomicBool,
	asked: AtomicBool,
	why: Mutex<Option<Reason>>,
}

impl Stop {
	/// The first reason counts.
	pub fn stop(&self, why: Reason) {
		self.why.lock().unwrap().get_or_insert(why);
		self.on.store(true, SeqCst);
	}
	/// The other side ended it to ask its user (see [`Asked`]).
	pub fn asked(&self) {
		self.asked.store(true, SeqCst);
		self.stop(Reason::Other);
	}
	pub fn was_asked(&self) -> bool {
		self.asked.load(SeqCst)
	}
	pub fn on(&self) -> bool {
		self.on.load(SeqCst)
	}
	/// It ends, or has ended: too late to tell it anything.
	pub fn ending(&self) -> bool {
		self.on() || self.over.load(SeqCst)
	}
	pub fn why(&self) -> Reason {
		self.why.lock().unwrap().unwrap_or(Reason::Disconnected)
	}
}

/// How a worker's transfer ended, for the pump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
	Done,
	Stopped(Reason),
	/// It waits for an answer, see [`Asked`]. `told`: the peer knows what that is.
	Asked {
		told: bool,
	},
	/// Its thread panicked, in a callback of the app most likely.
	Crashed,
}

/// A transfer that waits for an answer, on either side.
#[derive(Clone, Debug)]
pub struct Asked {
	pub question: Question,
	pub name: String,
	pub outgoing: bool,
}

static ASKED: LazyLock<Mutex<HashMap<(String, String), Asked>>> = LazyLock::new(Mutex::default);

impl Asked {
	pub fn set(self, peer: &str, id: &str) {
		ASKED.lock().unwrap().insert((peer.into(), id.into()), self);
	}
	pub fn get(peer: &str, id: &str) -> Option<Self> {
		let key = (peer.to_string(), id.to_string());
		ASKED.lock().unwrap().get(&key).cloned()
	}
	pub fn forget(peer: &str) {
		ASKED.lock().unwrap().retain(|k, _| k.0 != peer);
	}
	pub fn take(peer: &str, id: &str) -> Option<Self> {
		let key = (peer.to_string(), id.to_string());
		ASKED.lock().unwrap().remove(&key)
	}
}

/// A worker's end of its pipe.
pub struct Port {
	pub out: mpsc::Sender<Vec<u8>>,
	pub input: std_mpsc::Receiver<Vec<u8>>,
	/// Segments taken from `input` and dealt with: what opens the receive window.
	pub used: Arc<AtomicU64>,
	pub wake: Arc<Notify>,
	pub stop: Arc<Stop>,
	pub records: Records,
}

impl Port {
	/// Queue records for the peer. Waits while the network is behind.
	pub fn send(&self, r: Record) -> Result<(), Reason> {
		let mut bytes = r.encode();
		loop {
			if self.stop.on() {
				return Err(self.stop.why());
			}
			match self.out.try_send(bytes) {
				Ok(()) => {
					self.wake.notify_one();
					return Ok(());
				}
				// Not a blocking send: nothing may be taken out any more once it is stopped.
				Err(mpsc::error::TrySendError::Full(b)) => bytes = b,
				Err(mpsc::error::TrySendError::Closed(_)) => return Err(self.stop.why()),
			}
			std::thread::sleep(Duration::from_millis(1));
		}
	}

	pub fn control(&self, c: Control) -> Result<(), Reason> {
		self.send(Record::Control(c))
	}

	/// The next record; `None` after `wait` without one.
	pub fn next(&mut self, wait: Duration) -> Result<Option<Record>, Reason> {
		let end = Instant::now() + wait;
		loop {
			if self.stop.on() {
				return Err(self.stop.why());
			}
			if let Some(r) = self.records.next().map_err(|_| Reason::Protocol)? {
				return Ok(Some(r));
			}
			let left = end
				.saturating_duration_since(Instant::now())
				.min(Duration::from_millis(100));
			match self.input.recv_timeout(left) {
				Ok(bytes) => {
					self.records.push(&bytes);
					// Wakes the pump for each quarter of a small window at the latest.
					if self.used.fetch_add(1, SeqCst) % 64 == 63 {
						self.wake.notify_one();
					}
				}
				Err(std_mpsc::RecvTimeoutError::Timeout) if Instant::now() < end => {}
				Err(std_mpsc::RecvTimeoutError::Timeout) => {
					self.wake.notify_one();
					return Ok(None);
				}
				Err(std_mpsc::RecvTimeoutError::Disconnected) => return Err(self.stop.why()),
			}
		}
	}
}

/// Collects the state of a transfer and tells the app about it, not too often.
pub struct Reporter {
	pub status: Status,
	/// It ended to ask this.
	pub question: Option<Question>,
	/// The peer knows the update records.
	pub modern: bool,
	config: Config,
	told: Option<Instant>,
	/// (time, bytes) for the speed.
	mark: (Instant, u64),
	/// When how far a send is was written down.
	noted: Instant,
}

impl Reporter {
	pub fn new(config: Config, id: &str, peer: &str, outgoing: bool, name: &str) -> Self {
		Self {
			status: Status {
				id: id.into(),
				peer: peer.into(),
				outgoing,
				name: name.into(),
				confirmed: true,
				..Status::default()
			},
			question: None,
			modern: true,
			config,
			told: None,
			mark: (Instant::now(), 0),
			noted: Instant::now(),
		}
	}

	pub fn set(&mut self, state: State) {
		if self.status.state != state {
			if state == State::Running {
				self.mark = (Instant::now(), self.status.bytes);
			} else {
				self.status.bytes_per_s = 0;
			}
			(self.status.state, self.status.question) = (state, None);
			self.tell();
		}
	}

	pub fn tell(&mut self) {
		self.told = Some(Instant::now());
		(self.config.on_status)(self.status.clone());
	}

	/// Something moved: tell at most four times a second.
	pub fn tick(&mut self) {
		if self
			.told
			.is_some_and(|t| t.elapsed() < Duration::from_millis(250))
		{
			return;
		}
		let dt = self.mark.0.elapsed();
		if dt >= Duration::from_secs(1) {
			let v =
				(self.status.bytes.saturating_sub(self.mark.1) as f64 / dt.as_secs_f64()) as u64;
			let old = self.status.bytes_per_s;
			// (Of an outgoing copy the peer says how far it is: any number.)
			self.status.bytes_per_s = if old == 0 { v } else { old / 3 * 2 + v / 3 };
			self.mark = (Instant::now(), self.status.bytes);
		}
		if self.status.outgoing && self.noted.elapsed() > Duration::from_secs(15) {
			self.noted = Instant::now();
			Progress::save(&self.config.state_dir, &self.status);
		}
		self.tell();
	}

	/// This file or folder at the top of the transfer is here.
	pub fn saved(&mut self, here: PathBuf) {
		self.status.saved_count += 1;
		if self.status.saved.len() < SAVED_KEPT {
			self.status.saved.push(here);
		}
	}

	pub fn problem(&mut self, p: Problem) {
		self.status.problem_count += 1;
		if self.status.problems.len() < PROBLEMS_KEPT {
			self.status.problems.push(p);
		}
	}

	pub fn finish(&mut self, r: Result<(), Reason>, stop: &Stop) -> End {
		// Before the app hears of it: what it says next is for after this worker.
		stop.over.store(true, SeqCst);
		if let (Some(question), Err(Reason::Other)) = (self.question.take(), &r) {
			let s = &mut self.status;
			let (name, outgoing) = (s.name.clone(), s.outgoing);
			(s.state, s.bytes_per_s, s.question) = (State::Waiting, 0, Some(question.clone()));
			if question.answer_here {
				store::wait_for_answer(&self.config.state_dir, &s.peer, &s.id, &question.folders);
			}
			Asked {
				question,
				name,
				outgoing,
			}
			.set(&s.peer, &s.id);
			self.tell();
			return End::Asked { told: self.modern };
		}
		// First on disk, then told: the app may look there at once, or end.
		let dir = &self.config.state_dir;
		store::settle(dir, &self.status.peer, &self.status.id, r.err());
		match r {
			Ok(()) => {
				self.set(State::Done);
				End::Done
			}
			Err(why) => {
				if self.status.outgoing && why.resumable() {
					Progress::save(&self.config.state_dir, &self.status);
				}
				self.set(if why.resumable() {
					State::Paused(why)
				} else {
					State::Failed(why)
				});
				End::Stopped(why)
			}
		}
	}
}

/// The transfers that run in this process, whatever session they belong to: after a quick
/// reconnect the old session's worker may still hold the partial file. Those for one place are in
/// the order they were started, and the first of them has it.
static RUNNING: Mutex<Vec<(Place, Arc<Stop>)>> = Mutex::new(Vec::new());

/// Which transfer: the state folder (each role has its own), the peer, the id, and which end.
#[derive(Clone, PartialEq, Eq)]
pub struct Place {
	dir: PathBuf,
	peer: String,
	id: String,
	outgoing: bool,
}

/// Holds the place of a transfer, or one in the line for it.
pub struct Claim(Arc<Stop>);

/// Does this one run, in whatever session, and is not about to end?
pub fn running(dir: &Path, peer: &str, id: &str) -> bool {
	any(dir, peer, id, |stop| !stop.ending())
}

/// Is there one, in whatever session, that is about to end? It may still change what is stored.
pub fn ending(dir: &Path, peer: &str, id: &str) -> bool {
	any(dir, peer, id, Stop::ending)
}

fn any(dir: &Path, peer: &str, id: &str, is: impl Fn(&Stop) -> bool) -> bool {
	let g = RUNNING.lock().unwrap();
	g.iter()
		.any(|(p, stop)| p.dir == dir && p.peer == peer && p.id == id && is(stop))
}

/// Does any worker still use its files and what is stored of it?
pub fn in_use(dir: &Path, peer: &str, id: &str) -> bool {
	any(dir, peer, id, |_| true)
}

/// End what runs with this peer, and wait until it has let go of its files.
pub fn end_all(dir: &Path, peer: &str) {
	let end = Instant::now() + Duration::from_secs(5);
	loop {
		let mut left = false;
		for (_, stop) in RUNNING
			.lock()
			.unwrap()
			.iter()
			.filter(|(p, _)| p.dir == dir && p.peer == peer)
		{
			stop.stop(Reason::Cancelled);
			left = true;
		}
		if !left || Instant::now() > end {
			return;
		}
		std::thread::sleep(Duration::from_millis(10));
	}
}

/// Stop it in whatever session it runs. `false`: it does not.
pub fn stop(dir: &Path, peer: &str, id: &str, why: Reason) -> bool {
	let g = RUNNING.lock().unwrap();
	let this = |p: &Place| p.dir == dir && p.peer == peer && p.id == id;
	let mut any = false;
	for (_, stop) in g.iter().filter(|(p, s)| this(p) && !s.ending()) {
		stop.stop(why);
		any = true;
	}
	any
}

impl Claim {
	/// Get in line, before the worker's thread runs: that may take a while to begin, and by then
	/// there may be a successor.
	pub fn reserve(dir: &Path, peer: &str, id: &str, outgoing: bool, stop: &Arc<Stop>) -> Self {
		let place = Place {
			dir: dir.into(),
			peer: peer.into(),
			id: id.into(),
			outgoing,
		};
		RUNNING.lock().unwrap().push((place, stop.clone()));
		Self(stop.clone())
	}

	/// Take over from the workers before this one: they are stopped and waited for. `None`: its
	/// place is reserved, and whoever did that lets go of it.
	pub fn take(
		dir: &Path,
		peer: &str,
		id: &str,
		outgoing: bool,
		stop: &Arc<Stop>,
	) -> Result<Option<Self>, Reason> {
		let this = |s: &Arc<Stop>| Arc::ptr_eq(s, stop);
		let reserved = RUNNING.lock().unwrap().iter().any(|(_, s)| this(s));
		let claim = (!reserved).then(|| Self::reserve(dir, peer, id, outgoing, stop));
		let end = Instant::now() + Duration::from_secs(20);
		loop {
			// (Looked at first: one that is stopped itself takes nothing over.)
			let stopped = stop.on();
			{
				let g = RUNNING.lock().unwrap();
				let place = g.iter().find(|(_, s)| this(s)).map(|(p, _)| p);
				let before = g.iter().take_while(|(_, s)| !this(s));
				let mut before = before.filter(|(p, _)| Some(p) == place).peekable();
				if before.peek().is_none() {
					return Ok(claim);
				}
				if !stopped {
					before.for_each(|(_, s)| s.stop(Reason::Disconnected));
				}
			}
			if stopped {
				return Err(stop.why());
			}
			if Instant::now() > end {
				return Err(Reason::Busy);
			}
			std::thread::sleep(Duration::from_millis(20));
		}
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		let mut g = RUNNING.lock().unwrap();
		g.retain(|(_, s)| !Arc::ptr_eq(s, &self.0));
	}
}

#[cfg(test)]
pub fn test_dir(name: &str) -> std::path::PathBuf {
	let d = std::env::temp_dir().join(format!("pulsar-xfer-{name}-{}", std::process::id()));
	let _ = std::fs::remove_dir_all(&d);
	std::fs::create_dir_all(&d).unwrap();
	d
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The thread of a worker that was told to stop may begin only after its successor has: that one
	/// goes on, and the app does not hear of the end of the old one after its beginning.
	#[test]
	fn a_worker_that_comes_too_late_stops_nobody() {
		let d = test_dir("work-late");
		let (late, new) = (Arc::new(Stop::default()), Arc::new(Stop::default()));
		late.stop(Reason::Disconnected);
		let claim = Claim::take(&d, "aa", "1", false, &new).ok().unwrap();
		let r = Claim::take(&d, "aa", "1", false, &late);
		assert_eq!(r.err(), Some(Reason::Disconnected));
		assert!(!new.on());
		drop(claim);
	}

	/// ... and with its place reserved it comes first, though its thread is the last to begin.
	#[test]
	fn workers_have_their_turn_in_the_order_they_were_started() {
		let d = test_dir("work-line");
		let stop = || Arc::new(Stop::default());
		let (old, new, other) = (stop(), stop(), stop());
		let first = Claim::reserve(&d, "aa", "1", false, &old);
		let second = Claim::reserve(&d, "aa", "1", false, &new);
		// (The other end of the same transfer is another place.)
		assert!(Claim::take(&d, "aa", "1", true, &other).is_ok());
		let (dir, stop) = (d.clone(), new.clone());
		let t = std::thread::spawn(move || Claim::take(&dir, "aa", "1", false, &stop).is_ok());
		while !old.on() {
			std::thread::sleep(Duration::from_millis(1));
		}
		std::thread::sleep(Duration::from_millis(100));
		assert!(!t.is_finished() && in_use(&d, "aa", "1"));
		assert!(Claim::take(&d, "aa", "1", false, &old).is_ok_and(|c| c.is_none()));
		assert!(!t.is_finished());
		drop(first);
		assert!(t.join().unwrap() && !new.on());
		assert!(running(&d, "aa", "1") && !ending(&d, "aa", "1"));
		drop(second);
		assert!(!in_use(&d, "aa", "1"));
	}
}
