//! The engine of one session: a task that moves datagrams between the session and the worker
//! threads, paced, with bounded queues, and [`Transfers`], the app's handle to it.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::SeqCst};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify};

use super::cc::Cc;
use super::legacy::{self, Fetch, Fetches};
use super::pipe::{Rtt, Rx, Tx, Us};
use super::receiver::{self, Incoming};
use super::sender::{self, Outgoing};
use super::store::{self, hex, Job, Kept, Progress, What};
use super::wire::{Control, Frame, Record, Records, ASKED, TAG_XFER, VERSION};
use super::work::{self, Asked, End, Port, Stop};
use super::{paths, Config, Existing, Reason, Source, State, Status};
use crate::connection::{Session, SessionSender};
use crate::service::{send_data_via, DataMsg, FsEntry};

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
/// Transfers of a peer that may wait for its user's answer: each one is kept and shown here.
const PEER_ASKS: usize = 64;
/// File data waiting to be sent, per transfer.
const QUEUED: usize = 128 * 1024;
/// How long a peer is asked whether it knows this protocol before it counts as old.
const OLD_AFTER: Us = 4_000_000;
/// A peer that says nothing for this long, though something waits for it, is not there. (The session
/// itself may live on: a host that wants the password again, a link that is down.)
const AWAY_AFTER: Us = 30_000_000;
/// What waits to be sent and may not is told so after this long. Control often comes a moment after
/// the session.
const DENIED_AFTER: Us = 5_000_000;
/// What an old client is told that has no control. The apps know this text and translate it.
const NO_CONTROL: &str = "No permission: the other device has not given you control";
/// ... once for all files it sends together.
const TOLD_AGAIN: Us = 2_000_000;
/// Old protocol: chunks per millisecond (4 MB/s of file, four times that on the wire). Twice that
/// lost a piece of every eighth 9 MB file between two PCs on a gigabit network.
const OLD_CHUNKS_PER_MS: f64 = 2.0;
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
	/// Go on with it, if nothing speaks against it by now.
	GoOn(Start),
	Pause(String),
	Resume(String),
	Cancel(String),
	/// The peer gave it up.
	Dropped(String),
	Answer(String, Existing),
	/// The video of this session lost this share of its packets.
	StreamSuffers(f64),
	/// Another session with this peer is over: go on with what it left.
	Adopt,
	/// A file of an old peer was not taken.
	TellOld(Reason),
}

impl Cmd {
	/// The transfer it is about.
	fn id(&self) -> Option<&str> {
		match self {
			Cmd::Start(s) | Cmd::GoOn(s) => Some(&s.job.id),
			Cmd::Pause(id) | Cmd::Resume(id) | Cmd::Answer(id, _) => Some(id),
			Cmd::Cancel(id) | Cmd::Dropped(id) => Some(id),
			Cmd::StreamSuffers(_) | Cmd::Adopt | Cmd::TellOld(_) => None,
		}
	}
}

/// What a transfer is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Doing {
	Nothing,
	/// We asked the peer for it, and it has not answered.
	Asking,
	Running,
	/// In another session with this peer.
	RunningElsewhere,
	/// Its worker is about to end, here or elsewhere. The app may know already.
	Ending,
}

#[derive(Clone)]
struct Start {
	job: Job,
	/// For a send. `None`: as the job says.
	sources: Option<Vec<Source>>,
	/// The user has just asked for it, and it is one that is stored.
	keep: bool,
}

impl Start {
	/// As the job says.
	fn stored(job: Job) -> Self {
		Self {
			job,
			sources: None,
			keep: false,
		}
	}
}

/// The engines that run in this process. (Weak: an engine ends with its app's last handle.)
struct Running {
	number: u64,
	dir: PathBuf,
	key: String,
	cmds: mpsc::WeakUnboundedSender<Cmd>,
	wake: Arc<Notify>,
}

static ENGINES: Mutex<Vec<Running>> = Mutex::new(Vec::new());

/// Hand something to the newest other engine for this peer. Returns it if there is none.
fn hand_over(config: &Config, key: &str, c: Cmd) -> Option<Cmd> {
	let mut c = c;
	let g = ENGINES.lock().unwrap();
	let same = |r: &&Running| r.dir == config.state_dir && r.key == key;
	for r in g.iter().rev().filter(same) {
		let Some(cmds) = r.cmds.upgrade() else {
			continue;
		};
		match cmds.send(c) {
			Ok(()) => {
				r.wake.notify_one();
				return None;
			}
			Err(e) => c = e.0,
		}
	}
	Some(c)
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
	/// The other side asks for a password, or refuses us.
	locks: Arc<AtomicBool>,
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
	pub async fn start(session: &Session, mut config: Config) -> Self {
		// A peer without an identity gets one for this session: nobody else can go on with its files.
		let key = hex(&session.peer_pubkey().await.unwrap_or_else(rand::random));
		let (inbound, inbound_rx) = mpsc::channel(INBOUND);
		let (cmds, cmds_rx) = mpsc::unbounded_channel();
		let wake = Arc::new(Notify::new());
		let peer = Arc::new(AtomicU8::new(Peer::Unknown as u8));
		// What the app was told last of each transfer: what is told next goes on from there.
		let last: Arc<Mutex<HashMap<String, Status>>> = Arc::default();
		let (seen, tell) = (last.clone(), config.on_status.clone());
		config.on_status = Arc::new(move |s| {
			{
				let mut g = seen.lock().unwrap();
				match s.state {
					State::Done | State::Failed(_) => {
						g.remove(&s.id);
					}
					_ => {
						g.insert(s.id.clone(), s.clone());
					}
				}
			}
			tell(s);
		});
		let number = rand::random();
		let locks: Arc<AtomicBool> = Arc::default();
		ENGINES.lock().unwrap().push(Running {
			number,
			dir: config.state_dir.clone(),
			key: key.clone(),
			cmds: cmds.downgrade(),
			wake: wake.clone(),
		});
		let shared = Shared {
			inbound,
			cmds,
			old: Default::default(),
			fetches: Fetches::default(),
			wake: wake.clone(),
			peer: peer.clone(),
			key: key.clone(),
			config: config.clone(),
			locks: locks.clone(),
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
			later: Vec::new(),
			cancelled: HashSet::new(),
			telling: HashMap::new(),
			asking: HashSet::new(),
			old_out: None,
			old_credit: (0.0, 0),
			number,
			last,
			relay: Relay::default(),
			copied: 0,
			noted: 0,
			shares: HashMap::new(),
			last_frame: 0,
			locks,
			locked: None,
			away: false,
			adopt_at: None,
			waits_since: None,
			denied_since: None,
			old_answer: None,
			fetches: shared.fetches.clone(),
		};
		tokio::spawn(pump.run());
		Self(Arc::new(shared))
	}

	/// Send files and folders. `dest`: the folder over there, as its file manager names it
	/// ("" = wherever it saves files). Returns the transfer's id. The same sources to the same
	/// place again, while that is unfinished, go on with it.
	pub fn send(&self, sources: Vec<Source>, dest: &str) -> String {
		self.send_with(sources, dest, self.0.config.existing)
	}

	/// [`send`](Self::send), with the answer for a folder that exists over there given in advance
	/// (or [`Existing::Ask`]). A peer that does not know updates, or does not allow them, makes a
	/// new copy. Going on with an unfinished transfer keeps what that one began.
	pub fn send_with(&self, sources: Vec<Source>, dest: &str, existing: Existing) -> String {
		let name = match &sources[..] {
			[] => String::new(),
			[one] => sender::name_of(one),
			[first, ..] => format!("{} (+{})", sender::name_of(first), sources.len() - 1),
		};
		let kept: Vec<Kept> = sources.iter().map(Kept::new).collect();
		// The number of an open file means another file later: such a send does not survive its
		// session, unless the app can open it anew.
		let lasting = sources.iter().all(|s| !s.descriptor() || s.key.is_some());
		// What cannot be told apart is not the same.
		let again = lasting && kept.iter().all(|k| !k.bound || k.key.is_some());
		let what = What::Send {
			sources: kept,
			dest: dest.into(),
		};
		self.begin(name, what, Some(sources), (lasting, again), existing)
	}

	/// Get a file, or a `folder`, of the other side, as its file manager names it, into the folder
	/// `into`. Returns the transfer's id.
	pub fn fetch(&self, path: &str, folder: bool, into: impl Into<PathBuf>) -> String {
		self.fetch_with(path, folder, into, self.0.config.existing)
	}

	/// [`fetch`](Self::fetch), with the answer for a folder that exists in `into`.
	pub fn fetch_with(
		&self,
		path: &str,
		folder: bool,
		into: impl Into<PathBuf>,
		existing: Existing,
	) -> String {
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
			None,
			(true, true),
			existing,
		)
	}

	fn begin(
		&self,
		name: String,
		what: What,
		sources: Option<Vec<Source>>,
		// Is it stored, and may it be one that is stored already?
		(lasting, again): (bool, bool),
		existing: Existing,
	) -> String {
		let dir = &self.0.config.state_dir;
		let old = Job::all(dir, Some(&self.0.key))
			.into_iter()
			.find(|j| j.what == what && !j.dropped && !store::given_up(dir, &j.id));
		let mut job = old
			.filter(|_| again)
			.unwrap_or_else(|| Job::new(self.0.key.clone(), name, what));
		// (`begun`: whoever asks anew has the files at hand, and any peer will do.)
		(job.paused, job.why, job.begun, job.relayed) = (false, None, false, 0);
		job.existing = existing;
		job.asked.clear();
		if lasting {
			job.save(dir);
			if let Some(s) = &sources {
				store::keep(dir, &job.id, s.clone());
			}
		}
		let id = job.id.clone();
		Asked::take(&self.0.key, &id);
		self.command(Cmd::Start(Start {
			job,
			sources,
			keep: lasting,
		}));
		id
	}

	fn command(&self, c: Cmd) {
		if let Err(mpsc::error::SendError(c)) = self.0.cmds.send(c) {
			after_the_end(&self.0.config, &self.0.key, c);
		}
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
		// At once: the same files sent next are a new transfer.
		store::give_up(&self.0.config.state_dir, id);
		if let Some(old) = &*self.0.old.lock().unwrap() {
			old.cancel(id);
		}
		self.command(Cmd::Cancel(id.into()));
	}

	/// Answer a transfer that waits with a [question](Status::question): it goes on that
	/// way, in the next session if this one is over. ([`Existing::Ask`] asks once more.) `false`:
	/// it is not waiting for an answer here. To answer "no", [`cancel`](Self::cancel) it.
	pub fn answer(&self, id: &str, existing: Existing) -> bool {
		let here = Asked::get(&self.0.key, id).is_some_and(|a| a.question.answer_here);
		if here {
			Asked::take(&self.0.key, id);
			self.command(Cmd::Answer(id.into(), existing));
		}
		here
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
			self.notice(payload);
			return false;
		}
		self.0.locks.store(false, SeqCst);
		// Full: dropped like on the network, and repaired like there.
		if self.0.inbound.try_send(payload.to_vec()).is_ok() {
			self.0.wake.notify_one();
		}
		true
	}

	/// A host that asks for the password again does not serve this session: copies would wait for
	/// ever. (One such message may only be late.)
	fn notice(&self, payload: &[u8]) {
		let asks = matches!(payload, br#""NeedPassword""# | br#""Denied""#);
		let was = self.0.locks.load(SeqCst);
		// Said only in a session that is served.
		let serves = || {
			payload.first().is_some_and(|b| *b < b' ')
				|| matches!(payload, br#""Ok""# | br#""Pong""#)
				|| payload.starts_with(br#"{"Data""#)
		};
		if asks && !was || was && serves() {
			self.0.locks.store(asks, SeqCst);
			self.0.wake.notify_one();
		}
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
				let (cmds, wake) = (s.cmds.downgrade(), s.wake.clone());
				let answer = move |why| {
					if let Some(c) = cmds.upgrade() {
						let _ = c.send(Cmd::TellOld(why));
						wake.notify_one();
					}
				};
				let (key, config) = (s.key.clone(), s.config.clone());
				legacy::Input::start(key, config, s.fetches.clone(), Box::new(answer))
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
	/// Where a fetched transfer goes, what it does about a folder that exists there, and its name.
	into: Option<(PathBuf, Existing, String)>,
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

/// What the relay lets through in all, and what it has counted for this session: everything that
/// was sent to it from both ends.
#[derive(Clone, Copy, Debug, Default)]
struct Relay {
	/// Bytes, 0 = not known. As this side was told, and the other.
	ours: u64,
	theirs: u64,
	sent: u64,
	received: u64,
	/// What the other side says it has sent. More than what arrived, as some gets lost.
	peer_sent: u64,
	/// The session goes through it now.
	on: bool,
	/// When the other side was told last.
	told: Us,
}

impl Relay {
	fn limit(&self) -> u64 {
		match (self.ours, self.theirs) {
			(0, l) | (l, 0) => l,
			(a, b) => a.min(b),
		}
	}

	/// How much there may be when copies stop. The relay drops the whole session at its limit, so
	/// a quarter is left for the picture and sound.
	fn share(&self) -> u64 {
		let l = self.limit();
		l - l / 4
	}

	fn used(&self) -> u64 {
		// (The other side may say any number.)
		self.sent.saturating_add(self.received.max(self.peer_sent))
	}

	fn spent(&self) -> bool {
		self.on && self.limit() > 0 && self.used() >= self.share()
	}
}

/// How often the use of the relay is written down.
const NOTE_EVERY: Us = 10_000_000;

struct Pump {
	number: u64,
	last: Arc<Mutex<HashMap<String, Status>>>,
	relay: Relay,
	/// Bytes of copies that went through the relay in this session.
	copied: u64,
	/// When that was written down.
	noted: Us,
	/// Of what this side started: `copied` when it was written down last, and what it had used up
	/// by then, in this session and earlier ones, since the user started or continued it.
	shares: HashMap<String, (u64, u64)>,
	/// When the peer's engine last said anything.
	last_frame: Us,
	/// Does the other side ask for a password, by the last thing it said? And since when.
	locks: Arc<AtomicBool>,
	locked: Option<Us>,
	/// The peer's engine is not there; it is asked now and then.
	away: bool,
	/// Look for stored transfers then.
	adopt_at: Option<Us>,
	/// Something waits since then for a peer that has not said what it is, or is too old for it.
	waits_since: Option<Us>,
	/// Something waits since then, and we may not send.
	denied_since: Option<Us>,
	/// What an old peer was told last, and when a file last was refused for that.
	old_answer: Option<(Reason, Us)>,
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
	/// Said about transfers whose worker is just ending, in order. The app hears of the end before
	/// this task does, and may answer at once.
	later: Vec<Cmd>,
	/// Told to stop for good. A worker that was ending for another reason is cancelled after it.
	cancelled: HashSet<String>,
	/// Pipes that tell the peer that a transfer is given up. Its job stays, `dropped`, until the peer has
	/// heard it: a session that ends first leaves that to the next one.
	telling: HashMap<u32, String>,
	/// Transfers the peer started and is asked about.
	asking: HashSet<String>,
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
		self.take_stock(true).await;
		while self.step().await.is_ok() {}
		for p in &self.pipes {
			if let Some(w) = &p.worker {
				w.stop.stop(Reason::Disconnected);
			}
		}
		ENGINES.lock().unwrap().retain(|r| r.number != self.number);
		self.note_shares();
		// What the user said just now counts, though nobody is there to hear it.
		self.cmds.close();
		let mut late = std::mem::take(&mut self.later);
		while let Ok(c) = self.cmds.try_recv() {
			late.push(c);
		}
		for c in late {
			after_the_end(&self.config, &self.key, c);
		}
		if let Some((_, _, stop)) = &self.old_out {
			stop.stop(Reason::Incomplete);
		}
		// Asked over there, or here about something that is not stored: nobody can answer that now.
		let lost: Vec<String> = std::mem::take(&mut self.asking).into_iter().collect();
		let dir = &self.config.state_dir;
		let unstored = self.known.keys().filter(|id| Job::load(dir, id).is_none());
		for id in lost.iter().chain(unstored) {
			if let Some(a) = Asked::take(&self.key, id) {
				self.tell(&self.job_of(id, &a), State::Paused(Reason::Disconnected));
			}
		}
		self.unqueue_all(Reason::Disconnected, true);
		// Another window on the same host goes on with it.
		hand_over(&self.config, &self.key, Cmd::Adopt);
	}

	/// Tell the app what is unfinished with this peer, and go on with what may. `all`: also with what
	/// runs in another session, which may be dead already.
	async fn take_stock(&mut self, all: bool) {
		let (dir, key) = (self.config.state_dir.clone(), self.key.clone());
		let look = move || {
			store::clean_left(&dir);
			let jobs = Job::all(&dir, Some(&key));
			let left = store::stored_for(&dir, Some(&key));
			let elsewhere = |s: &store::Stored| work::running(&dir, &key, &s.id);
			let left: Vec<_> = left.into_iter().filter(|s| !elsewhere(s)).collect();
			(jobs, left)
		};
		let (jobs, left) = tokio::task::spawn_blocking(look).await.unwrap_or_default();
		for s in left {
			if let Some(question) = s.question.clone() {
				// It still waits for an answer.
				Asked {
					question,
					name: s.name.clone(),
					outgoing: s.outgoing,
				}
				.set(&self.key, &s.id);
			}
			let ours = jobs.iter().any(|j| j.id == s.id);
			if ours && !s.paused {
				// Told below, that it waits.
				let mut g = self.last.lock().unwrap();
				g.insert(s.id.clone(), s.status());
			} else {
				(self.config.on_status)(s.status());
			}
		}
		for job in jobs {
			if all || !work::running(&self.config.state_dir, &self.key, &job.id) {
				self.go_on(job);
			}
		}
	}

	/// Go on with a stored job, if it may by itself.
	fn go_on(&mut self, mut job: Job) {
		if job.lost(&self.config.state_dir) && !job.dropped {
			// The app had it open in an earlier run. The number of an open file is another now.
			job.dropped = true;
			job.save(&self.config.state_dir);
			self.tell(&job, State::Failed(Reason::SourceLost));
		}
		if job.paused && job.why == Some(Reason::SourceLost) && !job.dropped {
			// Perhaps the app can reach it by now.
			set_paused(&self.config.state_dir, &self.key, &job.id, None);
			(job.paused, job.why) = (false, None);
		}
		if job.dropped || !job.paused {
			self.enqueue(Start::stored(job));
		}
	}

	/// Take everything that waits out of the queue. What is stored goes on later by itself.
	/// `all`: also what the peer should forget.
	fn unqueue_all(&mut self, why: Reason, all: bool) {
		let (go, stay) = std::mem::take(&mut self.waiting)
			.into_iter()
			.partition(|s: &Start| all || !s.job.dropped);
		self.waiting = stay;
		for s in go {
			if !s.job.dropped {
				self.tell(&s.job, State::Paused(why));
			}
		}
	}

	/// Nobody answers there: nothing waits for that without a word.
	fn go_away(&mut self) {
		if !self.away {
			tracing::info!("transfer: the other side does not answer");
		}
		self.away = true;
		for p in &self.pipes {
			if let Some(w) = &p.worker {
				w.stop.stop(Reason::Disconnected);
			}
		}
		if let Some((_, _, stop)) = &self.old_out {
			stop.stop(Reason::Disconnected);
		}
		self.unqueue_all(Reason::Disconnected, true);
	}

	/// It answers again.
	fn come_back(&mut self, now: Us) {
		self.locked = None;
		if std::mem::take(&mut self.away) {
			// (The workers that were stopped need a moment.)
			self.adopt_at = Some(now + 500_000);
		}
	}

	/// How much of the relay's limit each transfer has used, for the next session.
	fn note_shares(&mut self) {
		if self.relay.limit() == 0 {
			return;
		}
		for (id, (from, before)) in &mut self.shares {
			// Added to what is stored, not in its place: right after a reconnect the engine of the
			// session before may still write down its own.
			let more = self.copied - *from;
			let dir = &self.config.state_dir;
			if let Some(j) = Job::update(dir, &self.key, id, |j| j.relayed += more) {
				(*from, *before) = (self.copied, j.relayed);
			}
		}
	}

	fn tell(&self, job: &Job, state: State) {
		let last = self.last.lock().unwrap().get(&job.id).cloned();
		tell(&self.config, &self.key, last, job, state);
	}

	/// A stand-in for a transfer that has no job here.
	fn job_of(&self, id: &str, a: &Asked) -> Job {
		let what = if a.outgoing {
			What::Send {
				sources: Vec::new(),
				dest: String::new(),
			}
		} else {
			nothing()
		};
		Job {
			id: id.into(),
			..Job::new(self.key.clone(), a.name.clone(), what)
		}
	}

	fn enqueue(&mut self, s: Start) {
		let id = &s.job.id;
		if self.waiting.iter().any(|w| w.job.id == *id) {
			return;
		}
		if self.active(id) {
			if self.doing(id) == Doing::Ending {
				self.later.push(Cmd::GoOn(s));
			}
			return;
		}
		if !s.job.dropped {
			self.tell(&s.job, State::Waiting);
		}
		self.waiting.push_back(s);
	}

	/// The user has said how it is to go: that counts for one that still waits for its turn, too.
	fn enqueue_anew(&mut self, s: Start) {
		let same = |w: &&mut Start| w.job.id == s.job.id && !w.job.dropped;
		match self.waiting.iter_mut().find(same) {
			Some(w) => *w = s,
			None => self.enqueue(s),
		}
	}

	/// Is this transfer running?
	fn active(&self, id: &str) -> bool {
		self.pipes
			.iter()
			.any(|p| p.transfer == id && p.done_at.is_none())
			|| self.old_out.as_ref().is_some_and(|o| o.0 == id)
	}

	fn doing(&self, id: &str) -> Doing {
		let here = |p: &&Pipe| p.transfer == id && p.done_at.is_none();
		let (mut asking, mut ending) = (false, false);
		for p in self.pipes.iter().filter(here) {
			match &p.worker {
				Some(w) if !w.stop.ending() => return Doing::Running,
				Some(_) => ending = true,
				None => asking = true,
			}
		}
		if let Some((_, _, stop)) = self.old_out.as_ref().filter(|o| o.0 == id) {
			if !stop.ending() {
				return Doing::Running;
			}
			ending = true;
		}
		let (dir, key) = (&self.config.state_dir, &self.key);
		match () {
			_ if asking => Doing::Asking,
			_ if ending => Doing::Ending,
			_ if work::running(dir, key, id) => Doing::RunningElsewhere,
			_ if work::ending(dir, key, id) => Doing::Ending,
			_ => Doing::Nothing,
		}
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
		match (self.locks.load(SeqCst), self.locked) {
			(true, None) => (self.locked, self.next_hello) = (Some(now), now),
			(false, Some(_)) => self.come_back(now),
			_ => {}
		}
		self.answer_old(now).await;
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
		for c in std::mem::take(&mut self.later) {
			self.command(c, now);
		}
		if allowed {
			self.start_waiting(now);
		}
		if self.adopt_at.is_some_and(|t| t <= now) {
			self.adopt_at = None;
			self.take_stock(false).await;
		}
		self.waited(allowed, now);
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

	/// Nothing waits for ever: not for control, and not for a peer that is not there.
	fn waited(&mut self, allowed: bool, now: Us) {
		let waits = self.waiting.iter().any(|s| !s.job.dropped);
		if allowed || !waits {
			self.denied_since = None;
		} else if now - *self.denied_since.get_or_insert(now) > DENIED_AFTER {
			// (Stored as going on: the next session may allow it.)
			self.unqueue_all(Reason::NoControl, false);
		}
		// Unknown: it has not answered. Old: only what it cannot take is still waiting.
		if self.waiting.is_empty()
			|| !allowed
			|| self.peer() == Peer::New as u8
			|| self.old_out.is_some()
		{
			self.waits_since = None;
		} else if now - *self.waits_since.get_or_insert(now) > AWAY_AFTER {
			if self.peer() == Peer::Old as u8 {
				self.unqueue_all(Reason::PeerTooOld, false);
			} else {
				self.go_away();
			}
		}
		let quiet = now.saturating_sub(self.last_frame);
		let locked = self.locked.is_some_and(|t| now - t > OLD_AFTER);
		// Something was sent that needs an answer from there, and there was none.
		let unheard = |p: &Pipe| {
			p.done_at.is_none() && !p.tx.idle() && now - p.since.max(self.last_frame) > AWAY_AFTER
		};
		if self.away || locked && quiet > OLD_AFTER || self.pipes.iter().any(unheard) {
			self.go_away();
		}
		if self.relay.spent() {
			for id in self.unqueue_ids() {
				set_paused(
					&self.config.state_dir,
					&self.key,
					&id,
					Some(Reason::RelayLimit),
				);
			}
			self.unqueue_all(Reason::RelayLimit, false);
		}
	}

	fn unqueue_ids(&self) -> Vec<String> {
		let real = self.waiting.iter().filter(|s| !s.job.dropped);
		real.map(|s| s.job.id.clone()).collect()
	}

	/// An old peer shows a line in its file list; a file it sends has no answer of its own.
	async fn answer_old(&mut self, now: Us) {
		let Some((why, at)) = self.old_answer else {
			return;
		};
		if at != 0 {
			return;
		}
		self.old_answer = Some((why, now.max(1)));
		let text = match why {
			Reason::NoControl => NO_CONTROL,
			why => why.text(),
		};
		let line = FsEntry {
			name: text.into(),
			dir: false,
			size: 0,
			sentinel: true,
		};
		let m = DataMsg::FsEntries {
			path: String::new(),
			entries: vec![line],
		};
		let _ = send_data_via(&self.sender, &m).await;
	}

	/// Stay below what the relay lets through in all, on both sides, whichever was told.
	async fn watch_relay(&mut self, link: &crate::connection::Link, now: Us) {
		let r = &mut self.relay;
		(r.ours, r.sent, r.received) = (link.relay_total, link.relay_sent, link.relay_received);
		r.on = link.relayed;
		if r.on
			&& r.limit() > 0
			&& self.peer.load(SeqCst) == Peer::New as u8
			&& now >= r.told + 1_000_000
		{
			r.told = now;
			let f = Frame::Relay {
				total: r.ours,
				sent: r.sent,
			};
			let _ = self.sender.send(&f.encode()).await;
		}
		if !r.on || r.limit() == 0 {
			return;
		}
		let (spent, share) = (r.spent(), r.share());
		if spent {
			if let Some((_, _, stop)) = &self.old_out {
				stop.stop(Reason::RelayLimit);
			}
		}
		for p in self.pipes.iter().filter(|p| p.done_at.is_none()) {
			// One that goes on by itself after each break would go round the limit.
			let used = self.shares.get(&p.transfer);
			let used = used.map_or(0, |(from, before)| before + (self.copied - from));
			if let Some(w) = p.worker.as_ref().filter(|_| spent || used >= share) {
				tracing::info!(used = self.relay.used(), "transfer: enough for this relay");
				w.stop.stop(Reason::RelayLimit);
			}
		}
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
		self.watch_relay(&link, now).await;
		if now >= self.noted + NOTE_EVERY {
			self.noted = now;
			self.note_shares();
		}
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
		let doing = match c.id() {
			// One after the other: the last word counts.
			Some(id) if self.later.iter().any(|l| l.id() == Some(id)) => Doing::Ending,
			Some(id) => self.doing(id),
			None => Doing::Nothing,
		};
		if doing == Doing::Ending {
			// What the worker still writes down must not undo it.
			self.later.push(c);
			return;
		}
		match c {
			Cmd::StreamSuffers(loss) => self.cc.stream_suffers(loss, now),
			Cmd::Adopt => self.adopt_at = Some(now),
			Cmd::TellOld(why) => {
				let at = match self.old_answer {
					// It has just been told that.
					Some((w, at)) if w == why && at != 0 && now < at + TOLD_AGAIN => now,
					_ => 0,
				};
				self.old_answer = Some((why, at));
			}
			Cmd::Start(s) => {
				if doing == Doing::Nothing {
					// (A worker that has just ended may have noted why it stopped.)
					let stored = set_paused(&dir, &self.key, &s.job.id, None);
					if stored.is_none() && s.keep {
						// ... or that it was complete, which took the job away.
						s.job.save(&dir);
						if let Some(sources) = &s.sources {
							store::keep(&dir, &s.job.id, sources.clone());
						}
					}
				}
				self.known.insert(s.job.id.clone(), s.clone());
				self.enqueue_anew(s);
			}
			Cmd::GoOn(s) => {
				let job = Job::load(&dir, &s.job.id).filter(|j| j.peer == self.key);
				if s.job.dropped || job.is_some_and(|j| !j.paused) {
					self.enqueue(s);
				}
			}
			Cmd::Pause(id) => {
				let stops = match doing {
					Doing::Running => self.stop(&id, Reason::Paused),
					_ => work::stop(&dir, &self.key, &id, Reason::Paused),
				};
				let asked = self.unask(&id, Reason::Paused, now);
				let queued = self.unqueue(&id).map(|s| s.job);
				// (This session was told last what another one may have changed since.)
				let was = Job::load(&dir, &id).is_none_or(|j| j.why == Some(Reason::Paused));
				let stored = set_paused(&dir, &self.key, &id, Some(Reason::Paused));
				if stops {
					return;
				}
				let why = State::Paused(Reason::Paused);
				let told = |s: &Status| was && s.state == why;
				if self.last.lock().unwrap().get(&id).is_some_and(told) {
					return;
				}
				// One that stood still for another reason stands still for this one now.
				let stored = stored.filter(|j| !j.dropped && j.asked.is_empty());
				if let Some(job) = queued.or(asked).or(stored) {
					self.tell(&job, why);
				}
			}
			Cmd::Resume(id) => {
				if doing != Doing::Nothing {
					return;
				}
				set_paused(&dir, &self.key, &id, None);
				if self.asking.contains(&id) {
					// Only the other side's user can say how.
					return;
				}
				// It asks again if it still has to.
				Asked::take(&self.key, &id);
				// The user says "go": it may use what the relay allows once more.
				self.shares.remove(&id);
				let job = Job::update(&dir, &self.key, &id, |j| {
					j.asked.clear();
					j.relayed = 0;
				});
				let known = self.known.get(&id).cloned().map(|mut s| {
					s.job.relayed = 0;
					s
				});
				let stored = job.filter(|j| !j.dropped).map(Start::stored);
				if let Some(s) = known.or(stored) {
					self.enqueue(s);
				} else if let Some(name) = store::started(&dir, &self.key, &id) {
					// The other side sends it: ask it to.
					let job = Job {
						id,
						..Job::new(self.key.clone(), name, nothing())
					};
					self.enqueue(Start::stored(job));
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
					self.enqueue(Start {
						job,
						sources: Some(sources),
						keep: false,
					});
				}
			}
			Cmd::Answer(id, existing) => {
				if matches!(doing, Doing::Running | Doing::Asking) {
					return;
				}
				Asked::take(&self.key, &id);
				self.shares.remove(&id);
				let stored = store::answer_later(&dir, &self.key, &id, existing);
				let known = self.known.get(&id).cloned();
				let Some(mut job) = stored.or_else(|| known.as_ref().map(|s| s.job.clone())) else {
					return;
				};
				(job.existing, job.relayed) = (existing, 0);
				let start = Start {
					job,
					sources: known.and_then(|s| s.sources),
					keep: false,
				};
				if let Some(k) = self.known.get_mut(&id) {
					*k = start.clone();
				}
				self.enqueue_anew(start);
			}
			Cmd::Dropped(id) => {
				self.asking.remove(&id);
				self.unqueue(&id);
				let left = Asked::take(&self.key, &id).or_else(|| {
					let job = Job::load(&dir, &id).filter(|j| j.peer == self.key && !j.dropped);
					let send = |j: &Job| matches!(j.what, What::Send { .. });
					let outgoing = job.as_ref().is_some_and(send);
					let started = || store::started(&dir, &self.key, &id);
					Some(Asked {
						question: super::Question {
							folders: Vec::new(),
							answer_here: false,
						},
						name: job.map(|j| j.name).or_else(started)?,
						outgoing,
					})
				});
				self.known.remove(&id);
				// First on disk, then told: the app may send the same files again at once.
				store::discard(&dir, &self.key, &id);
				if let Some(a) = left {
					self.tell(&self.job_of(&id, &a), State::Failed(Reason::Cancelled));
				}
				if Job::load(&dir, &id).is_some_and(|j| j.peer == self.key) {
					Job::remove(&dir, &id);
				}
			}
			Cmd::Cancel(id) => {
				self.fetches.lock().unwrap().retain(|f| f.id != id);
				if self.stop(&id, Reason::Cancelled) {
					self.known.remove(&id);
					self.cancelled.insert(id);
					return;
				}
				if work::stop(&dir, &self.key, &id, Reason::Cancelled) {
					self.known.remove(&id);
					// It runs in another session with this peer, which does the rest.
					return;
				}
				let asked = Asked::take(&self.key, &id).map(|a| self.job_of(&id, &a));
				let asking = self.asking.remove(&id);
				let asked = self.unask(&id, Reason::Cancelled, now).or(asked);
				self.known.remove(&id);
				let queued = self.unqueue(&id).map(|s| s.job).or(asked);
				let left = store::started(&dir, &self.key, &id);
				let job = Job::load(&dir, &id)
					.filter(|j| j.peer == self.key)
					.or(queued)
					.or_else(|| {
						Some(Job {
							id: id.clone(),
							..Job::new(self.key.clone(), left?, nothing())
						})
					});
				store::discard(&dir, &self.key, &id);
				if let Some(mut job) = job {
					self.tell(&job, State::Failed(Reason::Cancelled));
					// The other side forgets it too.
					job.dropped = true;
					job.asked.clear();
					self.enqueue(Start::stored(job));
				} else if asking {
					// Cancelled here while the question was on its way: the app knows, the peer does
					// not.
					let job = Job {
						id,
						dropped: true,
						..Job::new(self.key.clone(), String::new(), nothing())
					};
					self.enqueue(Start::stored(job));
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

	/// Take back a question the peer has not answered yet ("give me this", "go on with this").
	fn unask(&mut self, id: &str, why: Reason, now: Us) -> Option<Job> {
		let asks =
			|p: &Pipe| p.transfer == id && p.ours && p.worker.is_none() && p.done_at.is_none();
		let i = self.pipes.iter().position(asks)?;
		self.close(i, why.code(), now);
		self.known.get(id).map(|s| s.job.clone())
	}

	fn unqueue(&mut self, id: &str) -> Option<Start> {
		let i = self.waiting.iter().position(|w| w.job.id == id)?;
		self.waiting.remove(i)
	}

	// ---- What comes in ----

	async fn frame(&mut self, f: Frame<'_>, allowed: bool) {
		let now = self.now();
		self.last_frame = now;
		// (This one may have waited here while the other side already said that it is locked.)
		if self.away && !self.locks.load(SeqCst) {
			self.come_back(now);
		}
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
			Frame::Relay { total, sent } => {
				if total > 0 {
					self.relay.theirs = total;
				}
				self.relay.peer_sent = self.relay.peer_sent.max(sent);
			}
			Frame::Data {
				pipe,
				seq,
				ts,
				data,
			} => {
				if self.relay.on {
					self.copied += data.len() as u64;
				}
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
				let known = self.pipes.iter().any(|p| p.id == pipe);
				if !known && !self.closed.iter().any(|c| c.0 == pipe) {
					// It was quicker than what it takes back.
					self.remember(pipe, code);
				}
				if let Some(i) = self.pipes.iter().position(|p| p.id == pipe) {
					let p = &mut self.pipes[i];
					if code == 0 && p.worker.is_some() && p.done_at.is_none() {
						// Complete for them. Our worker is just about to end as well.
						p.left_at.get_or_insert(now);
						return;
					}
					let p = self.pipes.remove(i);
					self.remember(pipe, code);
					self.told(pipe);
					match p.worker {
						Some(w) if p.done_at.is_none() && code == ASKED => {
							if !p.ours && self.asking.len() >= PEER_ASKS {
								w.stop.stop(Reason::Busy);
								return;
							}
							w.stop.asked();
							self.asking.insert(p.transfer.clone());
							if self.cancelled.remove(&p.transfer) {
								self.command(Cmd::Cancel(p.transfer), now);
							}
						}
						Some(w) if p.done_at.is_none() => {
							// The pipe is gone, so its end is not heard any more.
							w.stop.stop(Reason::from_code(code));
							self.settle(&p.transfer, Reason::from_code(code));
							if self.cancelled.remove(&p.transfer) {
								self.command(Cmd::Cancel(p.transfer), now);
							}
						}
						Some(_) => {}
						None if p.ours => self.refused(&p.transfer, Reason::from_code(code)),
						None => {}
					}
				}
			}
			Frame::ResetAck { pipe } => {
				self.resets.retain(|r| r.pipe != pipe);
				self.told(pipe);
			}
		}
	}

	/// We asked for something and were refused before any worker ran.
	fn refused(&mut self, id: &str, mut why: Reason) {
		let dir = self.config.state_dir.clone();
		if store::started(&dir, &self.key, id).is_some() {
			if why == Reason::NotFound {
				// It was there when this began: perhaps only a disk that is not plugged in.
				why = Reason::Unreadable;
			} else if !why.resumable() {
				store::discard(&dir, &self.key, id);
			}
		}
		let job = self.known.get(id).map(|s| s.job.clone());
		self.settle(id, why);
		if let Some(job) = job {
			let state = if why.resumable() {
				State::Paused(why)
			} else {
				State::Failed(why)
			};
			self.tell(&job, state);
		}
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
			// both sides said "go on" at once: the offer is the answer to our question, too. A
			// question that crossed our own offer is answered by that.
			let Some(old) = old.filter(|o| {
				let o = &self.pipes[*o];
				!o.ours || o.rx.heard() || !matches!(first, Control::Get { .. })
			}) else {
				return self.close(i, Reason::Busy.code(), now);
			};
			if self.cancelled.contains(&id) {
				// Given up here a moment ago: it must not go on through the new pipe.
				return self.close(i, Reason::Cancelled.code(), now);
			}
			let why = match first {
				Control::Drop { .. } => Reason::Cancelled,
				_ => Reason::Disconnected,
			};
			if let Some(w) = &self.pipes[old].worker {
				w.stop.stop(why);
			}
			self.pipes[i].into = self.pipes[old].into.take();
			self.close(old, why.code(), now);
			i -= (old < i) as usize;
		}
		if !matches!(first, Control::Drop { .. }) {
			// Said in another session while this one waited for the answer.
			let job = Job::load(&self.config.state_dir, &id).filter(|j| j.peer == self.key);
			if store::given_up(&self.config.state_dir, &id) {
				return self.close(i, Reason::Cancelled.code(), now);
			}
			if ours && job.is_some_and(|j| j.paused) {
				return self.close(i, Reason::Paused.code(), now);
			}
			if self.relay.spent() {
				return self.close(i, Reason::RelayLimit.code(), now);
			}
			// The other side's user has answered; or it asks again.
			self.asking.remove(&id);
			if Asked::get(&self.key, &id).is_some_and(|a| !a.question.answer_here) {
				Asked::take(&self.key, &id);
			}
			let asks = matches!(&first, Control::Offer { existing: Some(e), .. } if e == "ask");
			if asks && !ours && self.asking.len() >= PEER_ASKS {
				return self.close(i, Reason::Busy.code(), now);
			}
		}
		self.pipes[i].transfer = id.clone();
		let (config, peer) = (self.config.clone(), self.key.clone());
		match first {
			Control::Offer {
				name,
				dest,
				folder,
				existing,
				folders,
				now,
				..
			} => {
				let mut fetched = self.pipes[i].into.take();
				if !ours {
					// One we had asked for, and paused: they go on with it. It is saved, and updates
					// what is there, as we said then.
					let job = Job::load(&self.config.state_dir, &id);
					if let Some(j) = job.filter(|j| j.peer == peer && !j.dropped) {
						set_paused(&self.config.state_dir, &self.key, &id, None);
						if let What::Fetch { path, into, .. } = j.what {
							if !path.is_empty() {
								fetched.get_or_insert((into, j.existing, j.name));
							}
						}
					}
				}
				let (into, ours, wanted) = match fetched {
					Some((into, existing, name)) => (Some(into), Some(existing), Some(name)),
					None => (None, None, None),
				};
				let inc = Incoming {
					modern: existing.is_some(),
					existing: ours.or_else(|| {
						existing.map(|e| match &e[..] {
							"ask" => Existing::Ask,
							"update" => Existing::Update,
							_ => Existing::NewCopy,
						})
					}),
					folders,
					now,
					peer,
					id,
					name,
					dest,
					folder,
					into,
					wanted,
				};
				self.work(i, false, move |port| receiver::run(port, inc, config));
			}
			Control::Get { path, .. } => {
				let known = self.known.get(&id).cloned();
				if !path.is_empty() && !self.served.iter().any(|s| s.0 == id) {
					if self.served.len() >= SERVED_MAX {
						self.served.remove(0);
					}
					self.served.push((id.clone(), path.clone()));
				}
				self.work(i, true, move |port| {
					// What we started ourselves goes on as we said; a fetch is the other side's choice.
					let mut existing = Existing::NewCopy;
					let mut to = String::new();
					let (name, sources, job) = if path.is_empty() {
						// Ours to send, paused: they want it to go on.
						set_paused(&config.state_dir, &peer, &id, None);
						let job = Job::load(&config.state_dir, &id)
							.filter(|j| j.peer == peer && !j.dropped);
						let (sources, known) =
							known.map_or((None, None), |s| (s.sources, Some(s.job)));
						let Some(job) = job.or(known) else {
							return End::Stopped(Reason::NotFound);
						};
						existing = job.existing;
						if let What::Send { dest, .. } = &job.what {
							to.clone_from(dest);
						}
						(job.name.clone(), sources, Some(job))
					} else {
						let Some(source) = (config.resolve)(&path) else {
							return End::Stopped(Reason::NotFound);
						};
						(sender::name_of(&source), Some(vec![source]), None)
					};
					sender::run(
						port,
						Outgoing {
							peer,
							id,
							name,
							dest: to,
							sources,
							job,
							begun: path.is_empty(),
							existing,
						},
						config,
					)
				});
			}
			_ => {
				self.close(i, 0, now);
				tracing::info!(pipe, "transfer: the peer gave one up");
				self.command(Cmd::Dropped(id), now);
			}
		}
	}

	/// Run the pipe's worker thread. `outgoing`: it sends.
	fn work(&mut self, i: usize, outgoing: bool, f: impl FnOnce(Port) -> End + Send + 'static) {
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
		let dir = &self.config.state_dir;
		let line = work::Claim::reserve(dir, &self.key, &p.transfer, outgoing, &stop);
		let run = std::thread::Builder::new()
			.name("xfer".into())
			.spawn(move || {
				// A callback of the app may panic. Without a word the transfer would hang for ever.
				let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(port)));
				drop(line);
				let _ = ended.send((pipe, end.unwrap_or(End::Crashed)));
				wake.notify_one();
			});
		if run.is_err() {
			let _ = self.ended_tx.send((pipe, End::Crashed));
		}
	}

	fn worker_ended(&mut self, pipe: u32, end: End, now: Us) {
		let Some(i) = self.pipes.iter().position(|p| p.id == pipe) else {
			return;
		};
		// Its last records are still in the queue.
		self.pipes[i].fill(usize::MAX);
		let id = self.pipes[i].transfer.clone();
		let cancelled = self.cancelled.remove(&id);
		self.note_shares();
		match end {
			End::Done => {
				self.served.retain(|s| s.0 != id);
				// (The id of an incoming one is the peer's word.)
				let dir = &self.config.state_dir;
				if Job::load(dir, &id).is_some_and(|j| j.peer == self.key) {
					Job::remove(dir, &id);
				}
				self.known.remove(&id);
				self.shares.remove(&id);
				// The side that got the last word closes.
				self.pipes[i].done_at = Some(now);
				if self.pipes[i].tx.idle() {
					self.close(i, 0, now);
				}
			}
			End::Stopped(why) => {
				// (The worker has noted why. By now it may go on in another session.)
				self.close(i, why.code(), now);
				if cancelled && why.resumable() {
					self.command(Cmd::Cancel(id), now);
				}
			}
			End::Crashed => {
				let why = Reason::Other;
				tracing::error!("transfer: its thread has crashed");
				self.close(i, why.code(), now);
				self.settle(&id, why);
				let last = self.last.lock().unwrap().get(&id).cloned();
				if let Some(s) = last {
					(self.config.on_status)(Status {
						state: State::Paused(why),
						question: None,
						bytes_per_s: 0,
						..s
					});
				}
				if cancelled {
					self.command(Cmd::Cancel(id), now);
				}
			}
			End::Asked { told } => {
				let code = if told { ASKED } else { Reason::Paused.code() };
				self.close(i, code, now);
				// Kept until the answer comes, also over a restart.
				let asked = Asked::get(&self.key, &id).filter(|a| a.question.answer_here);
				let dir = &self.config.state_dir;
				let job = Job::load(dir, &id).filter(|j| j.peer == self.key);
				match (asked, job) {
					(Some(a), Some(_)) => {
						store::wait_for_answer(dir, &self.key, &id, &a.question.folders);
					}
					(None, None) if !self.known.contains_key(&id) => {
						self.asking.insert(id.clone());
					}
					_ => {}
				}
				if cancelled {
					self.command(Cmd::Cancel(id), now);
				}
			}
		}
	}

	/// A transfer stopped: does its job stay?
	fn settle(&mut self, id: &str, why: Reason) {
		if store::settle(&self.config.state_dir, &self.key, id, Some(why)) {
			self.known.remove(id);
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
		if code == Reason::Cancelled.code() && store::given_up(&self.config.state_dir, &p.transfer)
		{
			self.telling.insert(p.id, p.transfer);
		}
		self.reset(p.id, code, now);
	}

	/// The peer knows what this pipe had to say. Was it that a transfer is given up, its job may go.
	fn told(&mut self, pipe: u32) {
		let Some(id) = self.telling.remove(&pipe) else {
			return;
		};
		let dir = &self.config.state_dir;
		if Job::load(dir, &id).is_some_and(|j| j.peer == self.key && j.dropped) {
			Job::remove(dir, &id);
		}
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
		if now < self.next_hello {
			return;
		}
		if self.away || self.locked.is_some() {
			self.next_hello = now + if self.away { 2_000_000 } else { 300_000 };
			return self.say_hello(true).await;
		}
		if self.peer() == Peer::New as u8 {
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
		let idle = self.waiting.is_empty() || self.peer() == Peer::Unknown as u8;
		// (`waited` takes them out.)
		if idle || self.away || self.locked.is_some() || self.relay.spent() {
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
			// It may have been paused or given up through another session meanwhile.
			let stored = Job::load(&self.config.state_dir, &s.job.id);
			match stored.filter(|j| j.peer == self.key) {
				Some(j) if j.dropped => s.job.dropped = true,
				Some(j) if j.paused => continue,
				_ => {}
			}
			let mut p = Pipe::new(rand::random(), true, now);
			p.transfer = s.job.id.clone();
			let id = s.job.id.clone();
			if s.job.dropped {
				p.tx.write(Record::Control(Control::Drop { id: id.clone() }).encode());
				self.telling.insert(p.id, id);
				// Nothing comes back but the acknowledgement.
				p.done_at = Some(now);
				self.pipes.push(p);
				continue;
			}
			let begun = std::mem::replace(&mut s.job.begun, true);
			// Also a sign of life: a copy may take longer than what is left alone is kept.
			let stored = Job::update(&self.config.state_dir, &self.key, &id, |j| j.begun = true);
			self.known.insert(id.clone(), s.clone());
			let used = stored.map_or(s.job.relayed, |j| j.relayed);
			self.shares.insert(id.clone(), (self.copied, used));
			// Soon, for what the session before has written down by then.
			self.noted = now.saturating_sub(NOTE_EVERY - 1_000_000);
			let job = s.job.clone();
			match s.job.what {
				What::Fetch { path, into, .. } => {
					p.into = (!path.is_empty()).then_some((into, s.job.existing, s.job.name));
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
						job: Some(job),
						begun,
						existing: s.job.existing,
					};
					let config = self.config.clone();
					self.work(self.pipes.len() - 1, true, move |port| {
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
		let job = s.job.clone();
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
						let sources = match s.sources {
							Some(s) => Ok(s),
							None => store::sources(&job, &config),
						};
						legacy::send(
							&id,
							&peer,
							&job.name,
							sources,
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
			let p = &self.pipes[i];
			if p.tx.idle() {
				self.told(p.id);
			} else {
				self.telling.remove(&p.id);
			}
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
				if self.relay.on {
					self.copied += f.len() as u64;
				}
				// A failed send is a lost packet; a dead session shows in `look`.
				let _ = self.sender.send(&f).await;
			}
		}
		Some(self.now())
	}

	fn sleep_until(&self, next: Option<Us>) -> Us {
		let now = self.now();
		let busy = !self.pipes.is_empty() || self.old_out.is_some();
		let mut at = now
			+ match busy {
				// The end of a worker of another session wakes nobody here.
				_ if !self.later.is_empty() => 10_000,
				true => 50_000,
				false => 250_000,
			};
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

/// `last`: what the app was told before.
fn tell(config: &Config, key: &str, last: Option<Status>, job: &Job, state: State) {
	let outgoing = matches!(job.what, What::Send { .. });
	let mut s = last.unwrap_or_else(|| {
		let p = if outgoing {
			Progress::load(&config.state_dir, &job.id)
		} else {
			Progress::default()
		};
		Status {
			files: p.files,
			bytes: p.bytes,
			files_total: p.files_total,
			bytes_total: p.bytes_total,
			..Status::default()
		}
	});
	(s.id, s.peer) = (job.id.clone(), key.into());
	(s.name, s.outgoing) = (job.name.clone(), outgoing);
	(s.state, s.question, s.bytes_per_s, s.confirmed) = (state, None, 0, true);
	(config.on_status)(s);
}

/// The user says something about a transfer when its session is over: another one with this peer
/// hears it, or the next goes by it.
fn after_the_end(config: &Config, key: &str, c: Cmd) {
	let about_one = matches!(
		c,
		Cmd::Start(_)
			| Cmd::Pause(_)
			| Cmd::Resume(_)
			| Cmd::Cancel(_)
			| Cmd::Dropped(_)
			| Cmd::Answer(..)
	);
	if !about_one {
		return;
	}
	let Some(c) = hand_over(config, key, c) else {
		return;
	};
	let dir = &config.state_dir;
	let gone = State::Paused(Reason::Disconnected);
	let (job, state) = match c {
		Cmd::Start(s) => (Some(s.job), gone),
		Cmd::Answer(id, existing) => (store::answer_later(dir, key, &id, existing), gone),
		Cmd::Pause(id) => {
			let why = Reason::Paused;
			(set_paused(dir, key, &id, Some(why)), State::Paused(why))
		}
		Cmd::Resume(id) => {
			let job = Job::update(dir, key, &id, |j| {
				// (A question is still one.)
				if j.asked.is_empty() {
					(j.paused, j.why, j.relayed) = (false, None, 0);
				}
			});
			(job.filter(|j| !j.paused), gone)
		}
		Cmd::Cancel(id) | Cmd::Dropped(id) => {
			let job = Job::load(dir, &id).filter(|j| j.peer == key && !j.dropped);
			store::discard(dir, key, &id);
			(job, State::Failed(Reason::Cancelled))
		}
		_ => return,
	};
	if let Some(job) = job.filter(|j| !j.dropped) {
		// Not on the app's thread: it may hold a lock that its callback takes.
		let (config, key) = (config.clone(), key.to_string());
		std::thread::spawn(move || tell(&config, &key, None, &job, state));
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
fn set_paused(dir: &std::path::Path, key: &str, id: &str, why: Option<Reason>) -> Option<Job> {
	Job::update(dir, key, id, |j| (j.paused, j.why) = (why.is_some(), why))
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The other side, and the relay, may state any number.
	#[test]
	fn a_silly_relay_limit_is_harmless() {
		for theirs in [0, 1, 1000, u64::MAX] {
			for peer_sent in [0, u64::MAX] {
				let r = Relay {
					ours: 1000,
					theirs,
					sent: 10,
					received: 20,
					peer_sent,
					on: true,
					told: 0,
				};
				let small = theirs == 1 || peer_sent == u64::MAX;
				assert_eq!(r.spent(), small, "{r:?}");
				assert!(!Relay { on: false, ..r }.spent());
			}
		}
		let r = Relay {
			ours: u64::MAX,
			sent: 1 << 60,
			on: true,
			..Relay::default()
		};
		assert!(!r.spent());
	}
}
