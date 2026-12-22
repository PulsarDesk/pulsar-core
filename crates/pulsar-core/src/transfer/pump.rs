//! The engine of one session: a task that moves datagrams between the session and the worker
//! threads, paced, with bounded queues, and [`Transfers`], the app's handle to it.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering::SeqCst};
use std::sync::{mpsc as std_mpsc, Arc};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify};

use super::cc::Cc;
use super::legacy::{self, Fetch, Fetches};
use super::pipe::{Rtt, Rx, Tx, Us};
use super::receiver::{self, Incoming};
use super::sender::{self, Outgoing};
use super::store::{self, hex, Job, What};
use super::wire::{Control, Frame, Record, Records, TAG_XFER, VERSION};
use super::work::{End, Port, Reporter, Stop};
use super::{paths, Config, Reason, Source, State};
use crate::connection::{Session, SessionSender};
use crate::service::{send_data_via, DataMsg};

/// Segments a peer may have on their way to us per transfer (4.6 MB).
const WINDOW: u64 = 4096;
/// Datagrams waiting for the engine; more are dropped, which the pipes repair.
const INBOUND: usize = 8192;
/// Transfers a peer may run at once.
const PEER_PIPES: usize = 16;
/// A pipe the peer opened and never said a word on is dropped after this long.
const MUTE_AFTER: Us = 30_000_000;
/// Ends of pipes that are repeated until the peer has heard them. A peer that asks for more gets
/// no answer, and asks again.
const RESETS_MAX: usize = 64;
const SERVED_MAX: usize = 256;
/// File data waiting to be sent, per transfer.
const QUEUED: usize = 128 * 1024;
/// How long a peer is asked whether it knows this protocol before it counts as old.
const OLD_AFTER: Us = 4_000_000;
/// Old protocol: chunks per millisecond (8 MB/s of file, four times that on the wire).
const OLD_CHUNKS_PER_MS: f64 = 4.0;
/// ... and at once: they are 8 KB datagrams, and nothing repairs a full socket buffer there.
const OLD_BURST: f64 = 12.0;

/// What the other side can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Peer {
	/// Not known yet.
	Unknown,
	/// Folders, repair, resume.
	New,
	/// Single files, unrepaired.
	Old,
}

enum Cmd {
	Start(Start),
	Pause(String),
	Resume(String),
	Cancel(String),
	/// The video of this session lost this share of its packets.
	StreamSuffers(f64),
}

struct Start {
	job: Job,
	/// For a send.
	sources: Vec<Source>,
}

struct Shared {
	inbound: mpsc::Sender<Vec<u8>>,
	cmds: mpsc::UnboundedSender<Cmd>,
	old: std::sync::Mutex<Option<legacy::Input>>,
	fetches: Fetches,
	wake: Arc<Notify>,
	peer: Arc<AtomicU8>,
	key: String,
	config: Config,
}

impl Drop for Shared {
	fn drop(&mut self) {
		self.wake.notify_one();
	}
}

/// The file transfers of one session (see the [module](super) docs). Cheap to clone. When the
/// session ends or the last handle is dropped, what runs is paused; the next session with the same
/// peer goes on with it by itself.
#[derive(Clone)]
pub struct Transfers(Arc<Shared>);

impl std::fmt::Debug for Transfers {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Transfers({:?})", self.peer())
	}
}

impl Transfers {
	/// Start the engine on an ACCEPTED session, and go on with what was left unfinished with this
	/// peer.
	pub async fn start(session: &Session, config: Config) -> Self {
		// A peer without an identity gets one for this session: nobody else can go on with its files.
		let key = hex(&session.peer_pubkey().await.unwrap_or_else(rand::random));
		let (inbound, inbound_rx) = mpsc::channel(INBOUND);
		let (cmds, cmds_rx) = mpsc::unbounded_channel();
		let wake = Arc::new(Notify::new());
		let peer = Arc::new(AtomicU8::new(Peer::Unknown as u8));
		let shared = Shared {
			inbound,
			cmds,
			old: Default::default(),
			fetches: Fetches::default(),
			wake: wake.clone(),
			peer: peer.clone(),
			key: key.clone(),
			config: config.clone(),
		};
		let (ended_tx, ended) = mpsc::unbounded_channel();
		let pump = Pump {
			sender: session.sender(),
			our_cap: session.rate_cap_kbps(),
			cap: session.rate_cap_kbps(),
			config,
			key,
			t0: Instant::now(),
			wake,
			inbound: inbound_rx,
			cmds: cmds_rx,
			ended,
			ended_tx,
			peer,
			hellos: 0,
			next_hello: 0,
			asked_since: None,
			pipes: Vec::new(),
			turn: 0,
			closed: VecDeque::new(),
			resets: Vec::new(),
			served: Vec::new(),
			cc: Cc::new(0),
			rtt: Rtt::default(),
			media: (0, 0),
			stream_rate: 0.0,
			media_at: None,
			next_look: 0,
			heard: false,
			waiting: VecDeque::new(),
			known: HashMap::new(),
			old_out: None,
			old_credit: (0.0, 0),
			fetches: shared.fetches.clone(),
		};
		tokio::spawn(pump.run());
		Self(Arc::new(shared))
	}

	/// Send files and folders. `dest`: the folder over there, as its file manager names it
	/// ("" = wherever it saves files). Returns the transfer's id. The same sources to the same
	/// place again, while that is unfinished, go on with it.
	pub fn send(&self, sources: Vec<Source>, dest: &str) -> String {
		let name = match &sources[..] {
			[] => String::new(),
			[one] => sender::name_of(one),
			[first, ..] => format!("{} (+{})", sender::name_of(first), sources.len() - 1),
		};
		// A filter cannot be stored, and must not get lost. The number of an open file means another
		// file later. Such a send does not survive its session.
		let lasting = sources
			.iter()
			.all(|s| s.filter.is_none() && !store::is_descriptor(&s.path));
		let what = What::Send {
			sources: sources
				.iter()
				.map(|s| {
					(
						std::path::absolute(&s.path).unwrap_or_else(|_| s.path.clone()),
						s.name.clone(),
					)
				})
				.collect(),
			dest: dest.into(),
		};
		self.begin(name, what, sources, lasting)
	}

	/// Get a file, or a `folder`, of the other side, as its file manager names it, into the folder
	/// `into`. Returns the transfer's id.
	pub fn fetch(&self, path: &str, folder: bool, into: impl Into<PathBuf>) -> String {
		let name = path
			.trim_end_matches('/')
			.rsplit('/')
			.next()
			.unwrap_or(path);
		let name = paths::local_name(name, paths::Rules { windows: true });
		self.begin(
			name,
			What::Fetch {
				path: path.into(),
				into: into.into(),
				folder,
			},
			Vec::new(),
			true,
		)
	}

	fn begin(&self, name: String, what: What, sources: Vec<Source>, lasting: bool) -> String {
		let dir = &self.0.config.state_dir;
		let old = Job::all(dir, Some(&self.0.key))
			.into_iter()
			.find(|j| j.what == what && !j.dropped);
		let mut job = old
			.filter(|_| lasting)
			.unwrap_or_else(|| Job::new(self.0.key.clone(), name, what));
		// (`begun`: whoever asks anew has the files at hand, and any peer will do.)
		(job.paused, job.why, job.begun) = (false, None, false);
		if lasting {
			job.save(dir);
		}
		let id = job.id.clone();
		self.command(Cmd::Start(Start { job, sources }));
		id
	}

	fn command(&self, c: Cmd) {
		let _ = self.0.cmds.send(c);
		self.0.wake.notify_one();
	}

	/// Stop for now; both sides keep what they have.
	pub fn pause(&self, id: &str) {
		self.command(Cmd::Pause(id.into()));
	}

	/// Go on with a paused transfer, whichever side started it.
	pub fn resume(&self, id: &str) {
		self.command(Cmd::Resume(id.into()));
	}

	/// Give up. Files that are complete stay, the partial one is deleted.
	pub fn cancel(&self, id: &str) {
		if let Some(old) = &*self.0.old.lock().unwrap() {
			old.cancel(id);
		}
		self.command(Cmd::Cancel(id.into()));
	}

	/// What the other side can do; known shortly after the start.
	pub fn peer(&self) -> Peer {
		match self.0.peer.load(SeqCst) {
			0 => Peer::Unknown,
			1 => Peer::New,
			_ => Peer::Old,
		}
	}

	/// Hand in a session payload. `false`: it is not about files, go on with it. Never blocks.
	pub fn on_payload(&self, payload: &[u8]) -> bool {
		if payload.first() != Some(&TAG_XFER) {
			return false;
		}
		// Full: dropped like on the network, and repaired like there.
		if self.0.inbound.try_send(payload.to_vec()).is_ok() {
			self.0.wake.notify_one();
		}
		true
	}

	/// Hand in a `FileBegin`, `FileChunk` or `FileEnd` of an old peer. Never blocks.
	pub fn on_legacy(&self, m: DataMsg) {
		// (A new peer that was taken for an old one corrects that with its next frame.)
		let (unknown, is_old) = (Peer::Unknown as u8, Peer::Old as u8);
		let _ = self
			.0
			.peer
			.compare_exchange(unknown, is_old, SeqCst, SeqCst);
		let s = &self.0;
		s.old
			.lock()
			.unwrap()
			.get_or_insert_with(|| {
				legacy::Input::start(s.key.clone(), s.config.clone(), s.fetches.clone())
			})
			.msg(m);
	}

	/// The stream of this session lost this share (0..1) of its packets for good: the copy makes
	/// room at once. `serve_with` calls it from the client's reports.
	pub fn stream_suffers(&self, loss: f32) {
		if loss > 0.01 {
			self.command(Cmd::StreamSuffers(loss as f64));
		}
	}
}

struct Worker {
	/// Payload segments for it.
	input: std_mpsc::Sender<Vec<u8>>,
	/// Records from it.
	out: mpsc::Receiver<Vec<u8>>,
	stop: Arc<Stop>,
}

struct Pipe {
	id: u32,
	/// The transfer, once known.
	transfer: String,
	ours: bool,
	tx: Tx,
	rx: Rx,
	used: Arc<AtomicU64>,
	/// Before the worker runs.
	records: Records,
	worker: Option<Worker>,
	/// Where a fetched transfer goes.
	into: Option<PathBuf>,
	/// The worker is through; the pipe stays until its last words arrived.
	done_at: Option<Us>,
	/// The peer says it is complete.
	left_at: Option<Us>,
	since: Us,
}

struct Reset {
	pipe: u32,
	code: u8,
	next: Us,
	left: u32,
}

struct Pump {
	sender: SessionSender,
	config: Config,
	key: String,
	t0: Instant,
	wake: Arc<Notify>,
	inbound: mpsc::Receiver<Vec<u8>>,
	cmds: mpsc::UnboundedReceiver<Cmd>,
	ended: mpsc::UnboundedReceiver<(u32, End)>,
	ended_tx: mpsc::UnboundedSender<(u32, End)>,
	peer: Arc<AtomicU8>,
	hellos: u32,
	next_hello: Us,
	/// Something waits for the answer to "do you know this protocol" since then.
	asked_since: Option<Us>,
	pipes: Vec<Pipe>,
	turn: usize,
	/// Pipes that are over, for what still comes in for them.
	closed: VecDeque<(u32, u8)>,
	resets: Vec<Reset>,
	/// What the peer got by asking for it (id, path), to go on with it from here.
	served: Vec<(String, String)>,
	cc: Cc,
	rtt: Rtt,
	/// Media bytes seen, and when they were counted.
	media: (u64, Us),
	/// Bytes per second of it, smoothed over about a second.
	stream_rate: f64,
	/// When media last flowed.
	media_at: Option<Us>,
	next_look: Us,
	/// The peer said something lately.
	heard: bool,
	/// The relay's limit (kbit/s, 0 = none known), as this side was told, and with the peer's word.
	our_cap: u32,
	cap: u32,
	waiting: VecDeque<Start>,
	/// Every send of this session, to go on with it after a pause.
	known: HashMap<String, Start>,
	/// The one file going out the old way.
	old_out: Option<(String, mpsc::Receiver<DataMsg>, Arc<Stop>)>,
	/// Chunks that may leave, and since when it was counted.
	old_credit: (f64, Us),
	fetches: Fetches,
}

/// The session is over.
struct Gone;

impl Pump {
	fn now(&self) -> Us {
		self.t0.elapsed().as_micros() as Us
	}

	fn peer(&self) -> u8 {
		self.peer.load(SeqCst)
	}

	async fn run(mut self) {
		for job in Job::all(&self.config.state_dir, Some(&self.key)) {
			if job.paused {
				continue;
			}
			let sources = sources_of(&job);
			self.enqueue(Start { job, sources });
		}
		while self.step().await.is_ok() {}
		for p in &self.pipes {
			if let Some(w) = &p.worker {
				w.stop.stop(Reason::Disconnected);
			}
		}
		if let Some((_, _, stop)) = &self.old_out {
			stop.stop(Reason::Incomplete);
		}
		for s in std::mem::take(&mut self.waiting) {
			if !s.job.dropped {
				self.tell(&s.job, State::Paused(Reason::Disconnected));
			}
		}
	}

	fn tell(&self, job: &Job, state: State) {
		let outgoing = matches!(job.what, What::Send { .. });
		let mut r = Reporter::new(self.config.clone(), &job.id, &self.key, outgoing, &job.name);
		r.status.state = state;
		r.tell();
	}

	fn enqueue(&mut self, s: Start) {
		let id = &s.job.id;
		if self.waiting.iter().any(|w| w.job.id == *id) || self.active(id) {
			return;
		}
		if !s.job.dropped {
			self.tell(&s.job, State::Waiting);
		}
		self.waiting.push_back(s);
	}

	/// Is this transfer running?
	fn active(&self, id: &str) -> bool {
		self.pipes
			.iter()
			.any(|p| p.transfer == id && p.done_at.is_none())
			|| self.old_out.as_ref().is_some_and(|o| o.0 == id)
	}

	/// One round: take in what came, let the workers and the network go on, sleep.
	async fn step(&mut self) -> Result<(), Gone> {
		let now = self.now();
		if now >= self.next_look {
			self.next_look = now + 250_000;
			self.look(now).await?;
		}
		loop {
			match self.cmds.try_recv() {
				Ok(c) => self.command(c, now),
				Err(mpsc::error::TryRecvError::Empty) => break,
				Err(mpsc::error::TryRecvError::Disconnected) => return Err(Gone),
			}
		}
		let allowed = (self.config.allowed)();
		if !allowed {
			for p in &self.pipes {
				if let Some(w) = &p.worker {
					w.stop.stop(Reason::NoControl);
				}
			}
			if let Some((_, _, stop)) = &self.old_out {
				stop.stop(Reason::NoControl);
			}
		}
		for _ in 0..512 {
			let Ok(b) = self.inbound.try_recv() else {
				break;
			};
			if let Some(f) = Frame::decode(&b) {
				self.frame(f, allowed).await;
			}
		}
		// Taking them in stamped what came with later times.
		let now = self.now();
		while let Ok((pipe, end)) = self.ended.try_recv() {
			self.worker_ended(pipe, end, now);
		}
		if allowed {
			self.start_waiting(now);
		}
		self.hello(now).await;
		self.timers(now).await;
		let next = self.transmit(allowed).await;
		let next = self.sleep_until(next);
		tokio::select! {
			_ = self.wake.notified() => {}
			_ = tokio::time::sleep_until((self.t0 + Duration::from_micros(next)).into()) => {}
		}
		Ok(())
	}

	/// The state of the link, a few times a second.
	async fn look(&mut self, now: Us) -> Result<(), Gone> {
		let link = self.sender.link().await.ok_or(Gone)?;
		self.heard = link
			.heard
			.is_some_and(|h| h.elapsed() < Duration::from_millis(1500));
		let (bytes, since) = std::mem::replace(&mut self.media, (link.media, now));
		let rate = (link.media - bytes) as f64 * 1e6 / (now - since).max(1) as f64;
		// Below this it is a still picture's keepalive.
		if rate > 30_000.0 && now > since {
			self.media_at = Some(now);
		}
		let on = self.media_at.is_some_and(|t| now - t < 2_000_000);
		if on != self.cc.streaming() {
			tracing::debug!(on, "transfer: a stream shares the link");
			self.cc.set_streaming(on, now);
		}
		// The relay drops what exceeds its limit, the stream's packets as well.
		self.stream_rate += (rate - self.stream_rate) * 0.2;
		let cap = (link.relayed && self.cap > 0)
			.then_some(self.cap as f64 * 125.0 * 0.92 - self.stream_rate * 1.05);
		self.cc.set_cap(cap);
		if self.pipes.iter().any(|p| p.done_at.is_none()) {
			let (copy, loss) = self.cc.state();
			tracing::trace!(
				copy,
				loss,
				stream = rate,
				rtt_us = self.rtt.smooth,
				"transfer: pace"
			);
		}
		let late: Vec<Fetch> = {
			let mut g = self.fetches.lock().unwrap();
			let (late, rest) = std::mem::take(&mut *g)
				.into_iter()
				.partition(|f| f.asked.elapsed() > Duration::from_secs(5));
			*g = rest;
			late
		};
		for mut f in late {
			if f.again {
				let job = Job {
					id: f.id,
					..Job::new(self.key.clone(), f.path, nothing())
				};
				self.tell(&job, State::Failed(Reason::NotFound));
			} else {
				let _ = send_data_via(
					&self.sender,
					&DataMsg::FsGet {
						path: f.path.clone(),
					},
				)
				.await;
				(f.again, f.asked) = (true, Instant::now());
				self.fetches.lock().unwrap().push(f);
			}
		}
		Ok(())
	}

	fn command(&mut self, c: Cmd, now: Us) {
		let dir = self.config.state_dir.clone();
		match c {
			Cmd::StreamSuffers(loss) => self.cc.stream_suffers(loss, now),
			Cmd::Start(s) => {
				self.known.insert(
					s.job.id.clone(),
					Start {
						job: s.job.clone(),
						sources: s.sources.clone(),
					},
				);
				self.enqueue(s);
			}
			Cmd::Pause(id) => {
				if !self.stop(&id, Reason::Paused) {
					if let Some(s) = self.unqueue(&id) {
						self.tell(&s.job, State::Paused(Reason::Paused));
					}
				}
				set_paused(&dir, &id, Some(Reason::Paused));
			}
			Cmd::Resume(id) => {
				if self.active(&id) {
					return;
				}
				set_paused(&dir, &id, None);
				let known = self.known.get(&id).map(|s| Start {
					job: s.job.clone(),
					sources: s.sources.clone(),
				});
				let stored = || {
					let job = Job::load(&dir, &id).filter(|j| j.peer == self.key && !j.dropped)?;
					Some(Start {
						sources: sources_of(&job),
						job,
					})
				};
				let name = || {
					store::stored(&dir)
						.into_iter()
						.find(|s| s.id == id && s.peer == self.key)
						.map(|s| s.name)
				};
				if let Some(s) = known.or_else(stored) {
					self.enqueue(s);
				} else if let Some(name) = name() {
					// The other side sends it: ask it to.
					let job = Job {
						id,
						..Job::new(self.key.clone(), name, nothing())
					};
					self.enqueue(Start {
						job,
						sources: Vec::new(),
					});
				} else if let Some((_, path)) = self.served.iter().find(|s| s.0 == id) {
					// They asked for it and still have what came: send the rest.
					let sources: Vec<_> = (self.config.resolve)(path).into_iter().collect();
					let Some(name) = sources.first().map(sender::name_of) else {
						return;
					};
					let what = What::Send {
						sources: Vec::new(),
						dest: String::new(),
					};
					let job = Job {
						id,
						begun: true,
						..Job::new(self.key.clone(), name, what)
					};
					self.enqueue(Start { job, sources });
				}
			}
			Cmd::Cancel(id) => {
				self.known.remove(&id);
				self.fetches.lock().unwrap().retain(|f| f.id != id);
				if self.stop(&id, Reason::Cancelled) {
					return;
				}
				let queued = self.unqueue(&id).map(|s| s.job);
				let left = store::stored(&dir)
					.into_iter()
					.find(|s| s.id == id && s.peer == self.key);
				let job = Job::load(&dir, &id)
					.filter(|j| j.peer == self.key)
					.or(queued)
					.or_else(|| {
						let s = left?;
						Some(Job {
							id: s.id,
							..Job::new(s.peer, s.name, nothing())
						})
					});
				store::discard(&dir, &self.key, &id);
				if let Some(mut job) = job {
					self.tell(&job, State::Failed(Reason::Cancelled));
					// The other side forgets it too.
					job.dropped = true;
					self.enqueue(Start {
						job,
						sources: Vec::new(),
					});
				}
			}
		}
	}

	fn stop(&self, id: &str, why: Reason) -> bool {
		if let Some((_, _, stop)) = self.old_out.as_ref().filter(|o| o.0 == id) {
			stop.stop(why);
			return true;
		}
		let mut any = false;
		for w in self
			.pipes
			.iter()
			.filter(|p| p.transfer == id && p.done_at.is_none())
			.filter_map(|p| p.worker.as_ref())
		{
			w.stop.stop(why);
			any = true;
		}
		any
	}

	fn unqueue(&mut self, id: &str) -> Option<Start> {
		let i = self.waiting.iter().position(|w| w.job.id == id)?;
		self.waiting.remove(i)
	}

	// ---- What comes in ----

	async fn frame(&mut self, f: Frame<'_>, allowed: bool) {
		let now = self.now();
		if self.peer() != Peer::New as u8 {
			self.peer.store(Peer::New as u8, SeqCst);
			self.asked_since = None;
		}
		match f {
			Frame::Hello {
				reply, cap_kbps, ..
			} => {
				if cap_kbps > 0 {
					self.cap = cap_kbps;
				}
				if reply {
					self.say_hello(false).await;
				}
			}
			Frame::Data {
				pipe,
				seq,
				ts,
				data,
			} => {
				let i = match self.pipes.iter().position(|p| p.id == pipe) {
					Some(i) => i,
					None => {
						if let Some((_, code)) = self.closed.iter().find(|c| c.0 == pipe) {
							let _ = self
								.sender
								.send(&Frame::Reset { pipe, code: *code }.encode())
								.await;
							return;
						}
						let theirs = self
							.pipes
							.iter()
							.filter(|p| !p.ours && p.done_at.is_none())
							.count();
						let why = match () {
							_ if !allowed => Some(Reason::NoControl),
							_ if theirs >= PEER_PIPES => Some(Reason::Busy),
							_ => None,
						};
						if let Some(why) = why {
							self.reset(pipe, why.code(), now);
							return;
						}
						self.pipes.push(Pipe::new(pipe, false, now));
						self.pipes.len() - 1
					}
				};
				let p = &mut self.pipes[i];
				let mut out = Vec::new();
				p.rx.on_data(seq, ts, data, p.used.load(SeqCst), now, &mut out);
				if out.is_empty() {
					return;
				}
				if let Some(w) = &p.worker {
					for d in out {
						let _ = w.input.send(d);
					}
					return;
				}
				p.used.fetch_add(out.len() as u64, SeqCst);
				out.iter().for_each(|d| p.records.push(d));
				match p.records.next() {
					Ok(None) => {}
					Ok(Some(Record::Control(c))) => self.open(i, c, now),
					_ => self.close(i, Reason::Protocol.code(), now),
				}
			}
			Frame::Ack {
				pipe,
				cum,
				limit,
				ts,
				held_us,
				bits,
			} => {
				if let Some(p) = self.pipes.iter_mut().find(|p| p.id == pipe) {
					if let Some(a) =
						p.tx.on_ack(cum, limit, ts, held_us, bits, &mut self.rtt, now)
					{
						self.cc.on_ack(&a, now);
					}
				}
			}
			Frame::Probe { pipe } => {
				if let Some(p) = self.pipes.iter_mut().find(|p| p.id == pipe) {
					p.rx.ask();
				}
			}
			Frame::Reset { pipe, code } => {
				let _ = self.sender.send(&Frame::ResetAck { pipe }.encode()).await;
				if let Some(i) = self.pipes.iter().position(|p| p.id == pipe) {
					let p = &mut self.pipes[i];
					if code == 0 && p.worker.is_some() && p.done_at.is_none() {
						// Complete for them. Our worker is just about to end as well.
						p.left_at.get_or_insert(now);
						return;
					}
					let p = self.pipes.remove(i);
					self.remember(pipe, code);
					match p.worker {
						Some(w) if p.done_at.is_none() => {
							// Its end goes through `worker_ended` once the thread is out.
							w.stop.stop(Reason::from_code(code));
							self.settle(&p.transfer, Reason::from_code(code));
						}
						Some(_) => {}
						None if p.ours => self.refused(&p.transfer, Reason::from_code(code)),
						None => {}
					}
				}
			}
			Frame::ResetAck { pipe } => self.resets.retain(|r| r.pipe != pipe),
		}
	}

	/// We asked for something and were refused before any worker ran.
	fn refused(&mut self, id: &str, mut why: Reason) {
		let dir = self.config.state_dir.clone();
		if store::started(&dir, &self.key, id) {
			if why == Reason::NotFound {
				// It was there when this began: perhaps only a disk that is not plugged in.
				why = Reason::Unreadable;
			} else if !why.resumable() {
				store::discard(&dir, &self.key, id);
			}
		}
		if let Some(s) = self.known.get(id) {
			let state = if why.resumable() {
				State::Paused(why)
			} else {
				State::Failed(why)
			};
			self.tell(&s.job, state);
		}
		self.settle(id, why);
	}

	/// The first record of a pipe says what it is for.
	fn open(&mut self, mut i: usize, first: Control, now: Us) {
		let id = match &first {
			Control::Offer { id, .. } | Control::Get { id, .. } | Control::Drop { id } => {
				id.clone()
			}
			_ => return self.close(i, Reason::Protocol.code(), now),
		};
		let (pipe, ours) = (self.pipes[i].id, self.pipes[i].ours);
		if !store::valid_id(&id) || (ours && id != self.pipes[i].transfer) {
			return self.close(i, Reason::Protocol.code(), now);
		}
		if !ours && self.active(&id) {
			let old = self
				.pipes
				.iter()
				.position(|p| p.transfer == id && p.done_at.is_none());
			// The peer opens it anew: for it the pipe before is over, we only have not heard so. Or
			// both sides said "go on" at once: the offer is the answer to our question, too.
			let Some(old) = old.filter(|o| {
				let o = &self.pipes[*o];
				let offer = matches!(first, Control::Offer { .. });
				!o.ours || (offer && o.worker.is_none())
			}) else {
				return self.close(i, Reason::Busy.code(), now);
			};
			if let Some(w) = &self.pipes[old].worker {
				w.stop.stop(Reason::Disconnected);
			}
			self.pipes[i].into = self.pipes[old].into.take();
			self.close(old, Reason::Disconnected.code(), now);
			i -= (old < i) as usize;
		}
		self.pipes[i].transfer = id.clone();
		let (config, peer) = (self.config.clone(), self.key.clone());
		match first {
			Control::Offer {
				name, dest, folder, ..
			} => {
				if !ours {
					// One we had asked for, and paused: they go on with it.
					if Job::load(&self.config.state_dir, &id).is_some_and(|j| j.peer == peer) {
						set_paused(&self.config.state_dir, &id, None);
					}
				}
				let inc = Incoming {
					peer,
					id,
					name,
					dest,
					folder,
					into: self.pipes[i].into.take(),
				};
				self.work(i, move |port| receiver::run(port, inc, config));
			}
			Control::Get { path, .. } => {
				let known = self.known.get(&id).map(|s| s.sources.clone());
				if !path.is_empty() && !self.served.iter().any(|s| s.0 == id) {
					if self.served.len() >= SERVED_MAX {
						self.served.remove(0);
					}
					self.served.push((id.clone(), path.clone()));
				}
				self.work(i, move |port| {
					let (name, sources) = if path.is_empty() {
						// Ours to send, paused: they want it to go on.
						set_paused(&config.state_dir, &id, None);
						let job = Job::load(&config.state_dir, &id)
							.filter(|j| j.peer == peer && !j.dropped);
						match (known, job) {
							(Some(s), j) => (j.map(|j| j.name), s),
							(None, Some(j)) => (Some(j.name.clone()), sources_of(&j)),
							(None, None) => (None, Vec::new()),
						}
					} else {
						(None, (config.resolve)(&path).into_iter().collect())
					};
					if sources.is_empty() {
						return End::Stopped(Reason::NotFound);
					}
					let name = name.unwrap_or_else(|| sender::name_of(&sources[0]));
					sender::run(
						port,
						Outgoing {
							peer,
							id,
							name,
							dest: String::new(),
							sources,
							begun: path.is_empty(),
						},
						config,
					)
				});
			}
			_ => {
				let dir = &self.config.state_dir;
				if Job::load(dir, &id).is_some_and(|j| j.peer == self.key) {
					Job::remove(dir, &id);
				}
				self.known.remove(&id);
				store::discard(dir, &self.key, &id);
				tracing::info!(pipe, "transfer: the peer gave one up");
				self.close(i, 0, now);
			}
		}
	}

	/// Run the pipe's worker thread.
	fn work(&mut self, i: usize, f: impl FnOnce(Port) -> End + Send + 'static) {
		let p = &mut self.pipes[i];
		let (input, input_rx) = std_mpsc::channel();
		let (out_tx, out) = mpsc::channel(64);
		let stop = Arc::new(Stop::default());
		let port = Port {
			out: out_tx,
			input: input_rx,
			used: p.used.clone(),
			wake: self.wake.clone(),
			stop: stop.clone(),
			records: std::mem::take(&mut p.records),
		};
		p.worker = Some(Worker {
			input,
			out,
			stop: stop.clone(),
		});
		let (ended, wake, pipe) = (self.ended_tx.clone(), self.wake.clone(), p.id);
		let run = std::thread::Builder::new()
			.name("xfer".into())
			.spawn(move || {
				let _ = ended.send((pipe, f(port)));
				wake.notify_one();
			});
		if run.is_err() {
			let _ = self.ended_tx.send((pipe, End::Stopped(Reason::Busy)));
		}
	}

	fn worker_ended(&mut self, pipe: u32, end: End, now: Us) {
		let Some(i) = self.pipes.iter().position(|p| p.id == pipe) else {
			return;
		};
		// Its last records are still in the queue.
		self.pipes[i].fill(usize::MAX);
		let id = self.pipes[i].transfer.clone();
		match end {
			End::Done => {
				self.served.retain(|s| s.0 != id);
				// (The id of an incoming one is the peer's word.)
				let dir = &self.config.state_dir;
				if Job::load(dir, &id).is_some_and(|j| j.peer == self.key) {
					Job::remove(dir, &id);
				}
				self.known.remove(&id);
				// The side that got the last word closes.
				self.pipes[i].done_at = Some(now);
				if self.pipes[i].tx.idle() {
					self.close(i, 0, now);
				}
			}
			End::Stopped(why) => {
				self.close(i, why.code(), now);
				self.settle(&id, why);
			}
		}
	}

	/// A transfer stopped: does its job stay?
	fn settle(&mut self, id: &str, why: Reason) {
		let dir = &self.config.state_dir;
		if !Job::load(dir, id).is_some_and(|j| j.peer == self.key) {
			return;
		}
		if !why.resumable() {
			Job::remove(dir, id);
			self.known.remove(id);
		} else if why != Reason::Disconnected {
			// Something has to change first; the user continues it.
			set_paused(dir, id, Some(why));
		}
	}

	fn remember(&mut self, pipe: u32, code: u8) {
		self.closed.push_back((pipe, code));
		if self.closed.len() > 256 {
			self.closed.pop_front();
		}
	}

	fn reset(&mut self, pipe: u32, code: u8, now: Us) {
		self.remember(pipe, code);
		if self.resets.len() < RESETS_MAX {
			self.resets.push(Reset {
				pipe,
				code,
				next: now,
				left: 12,
			});
		}
	}

	fn close(&mut self, i: usize, code: u8, now: Us) {
		let p = self.pipes.remove(i);
		self.reset(p.id, code, now);
	}

	// ---- What goes out ----

	async fn say_hello(&self, reply: bool) {
		let f = Frame::Hello {
			version: VERSION,
			reply,
			cap_kbps: self.our_cap,
		};
		let _ = self.sender.send(&f.encode()).await;
	}

	async fn hello(&mut self, now: Us) {
		if self.peer() == Peer::New as u8 || now < self.next_hello {
			return;
		}
		if self.peer() == Peer::Old as u8 && !self.waiting.is_empty() {
			// Perhaps it was only busy; see `start_old`.
			self.next_hello = now + 2_000_000;
		} else if !self.waiting.is_empty() {
			let since = *self.asked_since.get_or_insert(now);
			if !self.heard {
				// A stalled link says nothing about the peer.
				self.asked_since = Some(now);
			} else if now - since > OLD_AFTER && self.peer() == Peer::Unknown as u8 {
				tracing::info!("transfer: the peer is an older Pulsar (single files only)");
				self.peer.store(Peer::Old as u8, SeqCst);
			}
			self.next_hello = now + 300_000;
		} else {
			// Tell it early, a few times.
			self.next_hello = now + (250_000 << self.hellos.min(5));
			if self.hellos > 5 {
				return;
			}
		}
		self.hellos += 1;
		self.say_hello(true).await;
	}

	fn start_waiting(&mut self, now: Us) {
		if self.waiting.is_empty() || self.peer() == Peer::Unknown as u8 {
			return;
		}
		if self.peer() == Peer::Old as u8 {
			return self.start_old();
		}
		while self
			.pipes
			.iter()
			.filter(|p| p.ours && p.done_at.is_none())
			.count()
			< self.config.parallel.max(1)
		{
			let Some(mut s) = self.waiting.pop_front() else {
				return;
			};
			let mut p = Pipe::new(rand::random(), true, now);
			p.transfer = s.job.id.clone();
			let id = s.job.id.clone();
			if s.job.dropped {
				p.tx.write(Record::Control(Control::Drop { id: id.clone() }).encode());
				Job::remove(&self.config.state_dir, &id);
				// Nothing comes back but the acknowledgement.
				p.done_at = Some(now);
				self.pipes.push(p);
				continue;
			}
			let begun = std::mem::replace(&mut s.job.begun, true);
			// Also a sign of life: a copy may take longer than what is left alone is kept.
			if Job::load(&self.config.state_dir, &id).is_some() {
				s.job.save(&self.config.state_dir);
			}
			self.known.insert(
				id.clone(),
				Start {
					job: s.job.clone(),
					sources: s.sources.clone(),
				},
			);
			match s.job.what {
				What::Fetch { path, into, .. } => {
					p.into = (!path.is_empty()).then_some(into);
					p.tx.write(Record::Control(Control::Get { id, path }).encode());
					self.pipes.push(p);
				}
				What::Send { dest, .. } => {
					self.pipes.push(p);
					let out = Outgoing {
						peer: self.key.clone(),
						id,
						name: s.job.name,
						dest,
						sources: s.sources,
						begun,
					};
					let config = self.config.clone();
					self.work(self.pipes.len() - 1, move |port| {
						sender::run(port, out, config)
					});
				}
			}
		}
	}

	fn start_old(&mut self) {
		if self.old_out.is_some() {
			return;
		}
		// One that ran with this peer before says that it is not old, but slow to answer (or was
		// downgraded): it waits for that.
		let next = self.waiting.iter().position(|w| !w.job.begun);
		let Some(s) = next.and_then(|i| self.waiting.remove(i)) else {
			return;
		};
		// Nothing can go on with an old peer.
		Job::remove(&self.config.state_dir, &s.job.id);
		if s.job.dropped {
			return;
		}
		let id = s.job.id.clone();
		match s.job.what {
			What::Fetch { path, .. } if path.is_empty() => {}
			What::Fetch { folder: true, .. } => {
				self.tell(&s.job, State::Failed(Reason::PeerTooOld));
			}
			What::Fetch { path, into, .. } => {
				let ago = Instant::now()
					.checked_sub(Duration::from_secs(60))
					.unwrap_or_else(Instant::now);
				self.fetches.lock().unwrap().push(Fetch {
					id,
					path,
					into,
					asked: ago,
					again: false,
				});
				self.next_look = 0;
			}
			What::Send { .. } => {
				let (tx, rx) = mpsc::channel(64);
				let stop = Arc::new(Stop::default());
				self.old_out = Some((id.clone(), rx, stop.clone()));
				let (config, peer, wake) =
					(self.config.clone(), self.key.clone(), self.wake.clone());
				let _ = std::thread::Builder::new()
					.name("xfer-old".into())
					.spawn(move || {
						legacy::send(
							&id,
							&peer,
							&s.job.name,
							s.sources,
							config,
							tx,
							wake.clone(),
							stop,
						);
						wake.notify_one();
					});
			}
		}
	}

	async fn timers(&mut self, now: Us) {
		for i in 0..self.pipes.len() {
			let p = &mut self.pipes[i];
			if p.tx.timeout(&self.rtt).is_some_and(|t| t <= now) && p.tx.on_timeout(now) {
				let _ = self
					.sender
					.send(&Frame::Probe { pipe: p.id }.encode())
					.await;
			}
			let used = p.used.load(SeqCst);
			if p.rx.ack_due(used).is_some_and(|t| t <= now) {
				let ack = p.rx.ack(p.id, used, now);
				let _ = self.sender.send(&ack).await;
			}
		}
		for r in self.resets.iter_mut().filter(|r| r.next <= now) {
			(r.next, r.left) = (now + 250_000, r.left - 1);
			let _ = self
				.sender
				.send(
					&Frame::Reset {
						pipe: r.pipe,
						code: r.code,
					}
					.encode(),
				)
				.await;
		}
		self.resets.retain(|r| r.left > 0);
		for p in &self.pipes {
			let left = p.left_at.is_some_and(|t| now.saturating_sub(t) > 5_000_000);
			if let Some(w) = p.worker.as_ref().filter(|_| left && p.done_at.is_none()) {
				// Its last word did not come through. Asked again, it says so again.
				w.stop.stop(Reason::Disconnected);
			}
		}
		let mute = |p: &Pipe| {
			!p.ours && p.worker.is_none() && p.done_at.is_none() && now - p.since > MUTE_AFTER
		};
		while let Some(i) = self.pipes.iter().position(mute) {
			self.close(i, Reason::Protocol.code(), now);
		}
		// A finished pipe goes once its last words arrived, or nobody listens.
		let over = |p: &Pipe| {
			p.done_at
				.is_some_and(|t| p.tx.idle() || p.left_at.is_some() || now - t > 30_000_000)
		};
		while let Some(i) = self.pipes.iter().position(over) {
			self.close(i, 0, now);
		}
	}

	/// Send what the pace allows. Returns when more may leave.
	async fn transmit(&mut self, allowed: bool) -> Option<Us> {
		let mut next = None;
		if let Some((_, rx, _)) = &mut self.old_out {
			let now = self.t0.elapsed().as_micros() as Us;
			let (credit, since) = self.old_credit;
			let mut credit =
				(credit + (now - since) as f64 / 1000.0 * OLD_CHUNKS_PER_MS).min(OLD_BURST);
			while credit >= 1.0 {
				match rx.try_recv() {
					Ok(m) => {
						if allowed {
							let _ = send_data_via(&self.sender, &m).await;
						}
						credit -= 1.0;
					}
					Err(mpsc::error::TryRecvError::Empty) => break,
					Err(mpsc::error::TryRecvError::Disconnected) => {
						self.old_out = None;
						self.wake.notify_one();
						break;
					}
				}
			}
			self.old_credit = (credit, now);
			next = (credit < 1.0).then_some(now + 1000);
		}
		if !allowed {
			return next;
		}
		// A bounded number, then the next round looks at what came in.
		for _ in 0..64 {
			let now = self.now();
			for p in &mut self.pipes {
				p.fill(QUEUED);
			}
			let n = self.pipes.len();
			let Some(i) = (0..n)
				.map(|k| (self.turn + k) % n)
				.find(|i| self.pipes[*i].tx.ready())
			else {
				self.cc.idle();
				return next;
			};
			let flying: u64 = self.pipes.iter().map(|p| p.tx.flying()).sum();
			if flying >= self.cc.window() {
				// An acknowledgement or a timeout goes on.
				return next;
			}
			if let Err(at) = self.cc.ready(now) {
				return Some(next.map_or(at, |n| n.min(at)));
			}
			self.turn = i + 1;
			let p = &mut self.pipes[i];
			if let Some(f) = p.tx.next(p.id, now) {
				self.cc.on_sent(f.len());
				// A failed send is a lost packet; a dead session shows in `look`.
				let _ = self.sender.send(&f).await;
			}
		}
		Some(self.now())
	}

	fn sleep_until(&self, next: Option<Us>) -> Us {
		let now = self.now();
		let busy = !self.pipes.is_empty() || self.old_out.is_some();
		let mut at = now + if busy { 50_000 } else { 250_000 };
		at = at.min(next.unwrap_or(at));
		for p in &self.pipes {
			let due = [p.tx.timeout(&self.rtt), p.rx.ack_due(p.used.load(SeqCst))];
			at = due.into_iter().flatten().fold(at, Us::min);
		}
		self.resets.iter().fold(at, |at, r| at.min(r.next)).max(now)
	}
}

impl Pipe {
	fn new(id: u32, ours: bool, now: Us) -> Self {
		Self {
			id,
			transfer: String::new(),
			ours,
			tx: Tx::default(),
			rx: Rx::new(WINDOW),
			used: Arc::default(),
			records: Records::default(),
			worker: None,
			into: None,
			done_at: None,
			left_at: None,
			since: now,
		}
	}

	/// Take over what the worker wrote, up to `most` waiting bytes.
	fn fill(&mut self, most: usize) {
		if let Some(w) = &mut self.worker {
			while self.tx.queued() < most {
				let Ok(b) = w.out.try_recv() else { break };
				self.tx.write(b);
			}
		}
	}
}

fn sources_of(job: &Job) -> Vec<Source> {
	match &job.what {
		What::Send { sources, .. } => sources
			.iter()
			.map(|(path, name)| Source {
				path: path.clone(),
				name: name.clone(),
				filter: None,
			})
			.collect(),
		What::Fetch { .. } => Vec::new(),
	}
}

/// For a job that needs no more than its id.
fn nothing() -> What {
	What::Fetch {
		path: String::new(),
		into: PathBuf::new(),
		folder: false,
	}
}

/// `why` it stands still; `None`: it goes on.
fn set_paused(dir: &std::path::Path, id: &str, why: Option<Reason>) {
	if let Some(mut j) = Job::load(dir, id).filter(|j| (j.paused, j.why) != (why.is_some(), why)) {
		(j.paused, j.why) = (why.is_some(), why);
		j.save(dir);
	}
}
