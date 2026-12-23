//! Files to and from a Pulsar that does not know this protocol: `FileBegin`, `FileChunk` (JSON) and
//! `FileEnd`, each sent once. Nothing repairs a lost piece there; a file with a hole is reported,
//! not saved.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::{mpsc as std_mpsc, Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify};

use super::receiver::{disk, free_name, may_write, target_error, Numbers, SPARE};
use super::source::{Kind, Opened};
use super::work::{End, Reporter, Stop};
use super::{paths, sender, Config, Offer, Reason, Source, State, Target};
use crate::service::DataMsg;

/// What every old version sends and takes: larger chunks do not fit a datagram as JSON.
const CHUNK: usize = 2048;
/// How long pieces may still come in after the end was announced.
const LATE: Duration = Duration::from_secs(3);
/// The end waits this long after the last piece. An old version drops the file when the end comes
/// first, and it does: a piece is split on the wire, the small end is not and overtakes it.
const END_AFTER: Duration = Duration::from_millis(250);
/// A transfer without its end is given up after this much silence.
const SILENT: Duration = Duration::from_secs(600);
const OPEN_MAX: usize = 4096;
const HANDLES: usize = 32;
/// Bytes that may wait for a slow disk: nothing sends them again (what the apps kept before).
const WAITING_MAX: usize = 64 * 1024 * 1024;

/// Apart from the ids an app counts up from 1 for files it still sends by itself.
static NEXT_ID: LazyLock<AtomicU32> =
	LazyLock::new(|| AtomicU32::new(rand::random::<u32>() >> 2 | 1 << 30));

/// Send files the old way. The caller paces what comes out of `out`.
#[allow(clippy::too_many_arguments)]
pub fn send(
	id: &str,
	peer: &str,
	name: &str,
	sources: Result<Vec<Source>, Reason>,
	config: Config,
	out: mpsc::Sender<DataMsg>,
	wake: Arc<Notify>,
	stop: Arc<Stop>,
) -> End {
	let mut report = Reporter::new(config, id, peer, true, name);
	report.status.confirmed = false;
	let r = sources.and_then(|s| send_all(s, &out, &wake, &stop, &mut report));
	report.finish(r, &stop)
}

fn send_all(
	sources: Vec<Source>,
	out: &mpsc::Sender<DataMsg>,
	wake: &Notify,
	stop: &Stop,
	report: &mut Reporter,
) -> Result<(), Reason> {
	let mut files = Vec::new();
	for s in &sources {
		let about = s.root().about(true).map_err(|_| Reason::NotFound)?;
		if about.kind == Kind::Folder {
			return Err(Reason::PeerTooOld);
		}
		files.push((s, about.size));
	}
	(report.status.files_total, report.status.bytes_total) = (
		Some(files.len() as u64),
		Some(files.iter().map(|f| f.1).sum()),
	);
	report.set(State::Running);
	let put = |mut m| loop {
		if stop.on() {
			return Err(stop.why());
		}
		match out.try_send(m) {
			Ok(()) => {
				wake.notify_one();
				return Ok(());
			}
			Err(mpsc::error::TrySendError::Full(back)) => m = back,
			Err(mpsc::error::TrySendError::Closed(_)) => return Err(stop.why()),
		}
		std::thread::sleep(Duration::from_millis(1));
	};
	for (s, size) in files {
		let name = sender::name_of(s);
		report.status.current.clone_from(&name);
		let (mut file, about): (Opened, _) = s.root().open().map_err(|_| Reason::Unreadable)?;
		let id = NEXT_ID.fetch_add(1, Relaxed);
		put(DataMsg::FileBegin {
			id,
			name,
			size,
			chunks: size.div_ceil(CHUNK as u64) as u32,
		})?;
		for index in 0..size.div_ceil(CHUNK as u64) {
			let mut data = Vec::with_capacity(CHUNK);
			let want = (size - index * CHUNK as u64).min(CHUNK as u64);
			let got = (&mut file).take(want).read_to_end(&mut data);
			if got.is_err() || data.len() as u64 != want {
				return Err(Reason::Changed);
			}
			put(DataMsg::FileChunk {
				id,
				index: index as u32,
				data,
			})?;
			report.status.bytes += want;
			report.tick();
		}
		if about.size != size || !file.still(&about) {
			return Err(Reason::Changed);
		}
		if size > 0 {
			std::thread::sleep(END_AFTER);
		}
		put(DataMsg::FileEnd { id })?;
		report.status.files += 1;
	}
	Ok(())
}

enum In {
	Msg(DataMsg, usize),
	/// The user gave this one up.
	Cancel(String),
}

/// Tells the old peer why its file was not taken.
pub type Answer = Box<dyn Fn(Reason) + Send>;

/// The way to [`receive`]. Its thread ends with it.
pub struct Input {
	tx: std_mpsc::Sender<In>,
	waiting: Arc<AtomicUsize>,
}

impl Input {
	pub fn start(peer: String, config: Config, fetches: Fetches, answer: Answer) -> Self {
		let (tx, rx) = std_mpsc::channel();
		let waiting = Arc::new(AtomicUsize::new(0));
		let w = waiting.clone();
		let _ = std::thread::Builder::new()
			.name("xfer-old".into())
			.spawn(move || receive(peer, config, fetches, answer, rx, w));
		Self { tx, waiting }
	}

	/// Never blocks. What does not fit is lost, and its file reported as incomplete.
	pub fn msg(&self, m: DataMsg) {
		// Small messages take room too.
		let len = 256
			+ match &m {
				DataMsg::FileChunk { data, .. } => data.len(),
				DataMsg::FileBegin { name, .. } => name.len(),
				_ => 0,
			};
		if self.waiting.load(Relaxed) + len <= WAITING_MAX {
			self.waiting.fetch_add(len, Relaxed);
			let _ = self.tx.send(In::Msg(m, len));
		}
	}

	pub fn cancel(&self, id: &str) {
		let _ = self.tx.send(In::Cancel(id.into()));
	}
}

/// A file asked for with `FsGet`: the next one of this name is it.
pub struct Fetch {
	pub id: String,
	pub path: String,
	pub into: PathBuf,
	pub asked: Instant,
	pub again: bool,
}

pub type Fetches = Arc<Mutex<Vec<Fetch>>>;

/// Save what an old peer sends, until the channel closes.
fn receive(
	peer: String,
	config: Config,
	fetches: Fetches,
	answer: Answer,
	input: std_mpsc::Receiver<In>,
	waiting: Arc<AtomicUsize>,
) {
	let mut r = Receiver {
		peer,
		config,
		open: HashMap::new(),
		early: VecDeque::new(),
		fetches,
		answer,
		numbers: Numbers::new(),
	};
	loop {
		match input.recv_timeout(Duration::from_millis(250)) {
			Ok(In::Msg(m, len)) => {
				waiting.fetch_sub(len, Relaxed);
				r.on(m);
			}
			Ok(In::Cancel(id)) => {
				let ids: Vec<u32> = r
					.open
					.iter()
					.filter(|(_, t)| t.report.status.id == id)
					.map(|(k, _)| *k)
					.collect();
				ids.into_iter()
					.for_each(|k| r.over(k, Err(Reason::Cancelled)));
			}
			Err(std_mpsc::RecvTimeoutError::Timeout) => r.tick(),
			Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
		}
	}
	// Nothing can go on: the old protocol has no memory.
	let ids: Vec<u32> = r.open.keys().copied().collect();
	ids.into_iter()
		.for_each(|k| r.over(k, Err(Reason::Incomplete)));
}

struct Open {
	report: Reporter,
	/// We asked for it.
	fetched: bool,
	target: Target,
	name: String,
	part: PathBuf,
	/// Closed while other transfers need the handle.
	file: Option<File>,
	size: u64,
	chunks: u32,
	/// The length of every piece but the last, once one was seen.
	piece: Option<u64>,
	/// The pieces that are there: start -> end (exclusive), never touching.
	have: BTreeMap<u32, u32>,
	at: Instant,
	ended: Option<Instant>,
}

impl Open {
	fn left(&self) -> u64 {
		self.size - self.report.status.bytes
	}

	/// Where piece `index` of `len` bytes goes; `None`: it is not one of this file, or is there.
	fn place(&mut self, index: u32, len: u64) -> Option<u64> {
		let last = self.chunks.checked_sub(1)?;
		if index > last || len == 0 || len > self.left() || self.has(index) {
			return None;
		}
		if index == last {
			let at = self.size - len;
			return self
				.piece
				.is_none_or(|p| p * last as u64 == at)
				.then_some(at);
		}
		// All pieces are as long as the first one, and that length fits the announced size.
		if self.piece.is_some_and(|p| p != len) || self.size.div_ceil(len) != self.chunks as u64 {
			return None;
		}
		self.piece = Some(len);
		Some(index as u64 * len)
	}

	fn has(&self, index: u32) -> bool {
		self.have
			.range(..=index)
			.next_back()
			.is_some_and(|(_, end)| index < *end)
	}

	fn note(&mut self, index: u32) {
		let (mut start, mut end) = (index, index + 1);
		if let Some((s, e)) = self.have.range(..index).next_back().map(|(s, e)| (*s, *e)) {
			if e == index {
				start = s;
			}
		}
		if let Some(e) = self.have.remove(&end) {
			end = e;
		}
		self.have.insert(start, end);
	}
}

struct Receiver {
	peer: String,
	config: Config,
	open: HashMap<u32, Open>,
	/// Pieces that overtook their beginning.
	early: VecDeque<(u32, u32, Vec<u8>)>,
	fetches: Fetches,
	answer: Answer,
	numbers: Numbers,
}

impl Receiver {
	fn on(&mut self, m: DataMsg) {
		if !(self.config.allowed)() {
			let ids: Vec<u32> = self.open.keys().copied().collect();
			ids.into_iter()
				.for_each(|k| self.over(k, Err(Reason::NoControl)));
			// Without an answer an old peer takes its file for sent.
			if let DataMsg::FileBegin { name, .. } = m {
				let id = super::store::new_id();
				Reporter::new(
					self.config.clone(),
					&id,
					&self.peer,
					false,
					&plain_name(&name),
				)
				.set(State::Failed(Reason::NoControl));
				(self.answer)(Reason::NoControl);
			}
			return;
		}
		match m {
			DataMsg::FileBegin {
				id,
				name,
				size,
				chunks,
			} => self.begin(id, &name, size, chunks),
			DataMsg::FileChunk { id, index, data } => {
				if self.open.contains_key(&id) {
					self.chunk(id, index, &data);
				} else {
					self.early.push_back((id, index, data));
					if self.early.len() > 64 {
						self.early.pop_front();
					}
				}
			}
			DataMsg::FileEnd { id } => {
				if let Some(t) = self.open.get_mut(&id) {
					t.ended = Some(Instant::now());
					// The way an old host says no: nothing is announced, and nothing comes.
					if t.size == 0 {
						self.over(id, Err(Reason::NotFound));
					}
				}
			}
			_ => {}
		}
	}

	fn begin(&mut self, id: u32, sent: &str, size: u64, chunks: u32) {
		// Another file with this id replaces the one before.
		self.over(id, Err(Reason::Incomplete));
		let name = plain_name(sent);
		let fetch = {
			let mut g = self.fetches.lock().unwrap();
			let same = |f: &Fetch| f.path.rsplit(['/', '\\']).next() == Some(sent);
			g.iter().position(same).map(|i| g.remove(i))
		};
		let key = fetch
			.as_ref()
			.map_or_else(super::store::new_id, |f| f.id.clone());
		let mut report = Reporter::new(self.config.clone(), &key, &self.peer, false, &name);
		let fetched = fetch.is_some();
		let start = || -> Result<(Target, PathBuf, File), Reason> {
			let target = (self.config.accept)(&Offer {
				id: key.clone(),
				peer: self.peer.clone(),
				requested: fetched,
				going_on: false,
				target: fetch.map(|f| f.into.into()),
				name: name.clone(),
				folder: false,
				dest: String::new(),
			})?;
			let root = &target.folder;
			may_write(&self.config, &self.peer, &key, &target, root, 0)?;
			std::fs::create_dir_all(root).map_err(|e| target_error(&e))?;
			let coming: u128 = self.open.values().map(|t| t.left() as u128).sum();
			if (self.config.free_space)(root)
				.is_some_and(|f| size as u128 + coming > f.saturating_sub(SPARE) as u128)
			{
				return Err(Reason::NoSpace);
			}
			if self.open.len() >= OPEN_MAX {
				return Err(Reason::Busy);
			}
			let part = root.join(format!(".pulsar-{key}.part"));
			let file = File::options()
				.write(true)
				.create_new(true)
				.open(&part)
				.map_err(|e| target_error(&e))?;
			Ok((target, part, file))
		};
		let (target, part, file) = match start() {
			Ok(x) => x,
			Err(why) => {
				report.set(State::Failed(why));
				if !fetched {
					(self.answer)(why);
				}
				return;
			}
		};
		(report.status.files_total, report.status.bytes_total) = (Some(1), Some(size));
		report.status.current.clone_from(&name);
		report.status.folder = Some(target.folder.clone());
		report.set(State::Running);
		self.spare_handle();
		let t = Open {
			report,
			fetched,
			target,
			name,
			part,
			file: Some(file),
			size,
			chunks,
			piece: None,
			have: BTreeMap::new(),
			at: Instant::now(),
			ended: None,
		};
		self.open.insert(id, t);
		if chunks == 0 {
			self.over(
				id,
				if size == 0 {
					Ok(())
				} else {
					Err(Reason::Protocol)
				},
			);
			return;
		}
		let (mine, rest) = std::mem::take(&mut self.early)
			.into_iter()
			.partition(|e: &(u32, u32, Vec<u8>)| e.0 == id);
		self.early = rest;
		for (id, index, data) in mine {
			self.chunk(id, index, &data);
		}
	}

	/// Close the file used longest ago when many are open; its transfer goes on.
	fn spare_handle(&mut self) {
		let held = self.open.values().filter(|t| t.file.is_some()).count();
		if held >= HANDLES {
			if let Some(t) = self
				.open
				.values_mut()
				.filter(|t| t.file.is_some())
				.min_by_key(|t| t.at)
			{
				t.file = None;
			}
		}
	}

	fn chunk(&mut self, id: u32, index: u32, data: &[u8]) {
		if self.open.get(&id).is_some_and(|t| t.file.is_none()) {
			self.spare_handle();
		}
		let Some(t) = self.open.get_mut(&id) else {
			return;
		};
		t.at = Instant::now();
		let Some(at) = t.place(index, data.len() as u64) else {
			return;
		};
		let (config, peer, key) = (&self.config, &self.peer, t.report.status.id.clone());
		let may = |t: &Open, len| may_write(config, peer, &key, &t.target, &t.part, len);
		if let Err(why) = may(t, data.len() as u64) {
			self.over(id, Err(why));
			return;
		}
		let mut write = || -> std::io::Result<()> {
			if t.file.is_none() {
				t.file = Some(File::options().write(true).open(&t.part)?);
			}
			let f = t.file.as_mut().expect("just opened");
			f.seek(SeekFrom::Start(at))?;
			f.write_all(data)
		};
		if let Err(e) = write() {
			// Perhaps the app knows better.
			let why = may(t, 0).err().unwrap_or_else(|| disk(&e));
			self.over(id, Err(why));
			return;
		}
		t.note(index);
		t.report.status.bytes += data.len() as u64;
		t.report.tick();
		if t.report.status.bytes == t.size && t.have.get(&0) == Some(&t.chunks) {
			self.over(id, Ok(()));
		}
	}

	fn tick(&mut self) {
		let late = |t: &Open| {
			t.at.elapsed() > SILENT || t.ended.is_some_and(|e| e.max(t.at).elapsed() > LATE)
		};
		let ids: Vec<u32> = self
			.open
			.iter()
			.filter(|(_, t)| late(t))
			.map(|(k, _)| *k)
			.collect();
		ids.into_iter()
			.for_each(|k| self.over(k, Err(Reason::Incomplete)));
	}

	fn over(&mut self, id: u32, r: Result<(), Reason>) {
		let Some(mut t) = self.open.remove(&id) else {
			return;
		};
		drop(t.file.take());
		#[cfg(unix)]
		if let Some(mode) = self.config.file_mode {
			use std::os::unix::fs::PermissionsExt;
			let mode = std::fs::Permissions::from_mode(mode & 0o777);
			let _ = std::fs::set_permissions(&t.part, mode);
		}
		let r = r.and_then(|()| {
			let peer = &self.peer;
			may_write(
				&self.config,
				peer,
				&t.report.status.id,
				&t.target,
				&t.part,
				0,
			)?;
			let rename = |p: &Path| std::fs::rename(&t.part, p);
			let root = &t.target.folder;
			let here = free_name(root, "", &t.name, false, &mut self.numbers, rename);
			here.map_err(|e| disk(&e))
		});
		match r {
			Ok(here) => {
				t.report.saved(t.target.folder.join(here));
				t.report.status.files = 1;
				t.report.set(State::Done);
			}
			Err(why) => {
				remove(&t.part);
				t.report.set(State::Failed(why));
				if !t.fetched {
					(self.answer)(why);
				}
			}
		}
	}
}

fn plain_name(sent: &str) -> String {
	let name = sent.rsplit(['/', '\\']).next().unwrap_or(sent);
	paths::local_name(
		name,
		paths::Rules {
			windows: cfg!(windows),
		},
	)
}

fn remove(p: &Path) {
	if let Err(e) = std::fs::remove_file(p) {
		tracing::debug!(%e, "transfer: partial file not removed");
	}
}

#[cfg(test)]
mod tests {
	use super::super::work::test_dir;
	use super::super::Status;
	use super::*;

	struct Rig {
		dir: PathBuf,
		r: Receiver,
		seen: Arc<Mutex<Vec<Status>>>,
	}

	fn rig(name: &str) -> Rig {
		let dir = test_dir(name);
		let mut config = Config::new(dir.join("state"));
		let to = dir.clone();
		config.accept = Arc::new(move |_| Ok(to.clone().into()));
		let seen = Arc::new(Mutex::new(Vec::new()));
		let s = seen.clone();
		config.on_status = Arc::new(move |x| s.lock().unwrap().push(x));
		let r = Receiver {
			peer: "aa".into(),
			config,
			open: HashMap::new(),
			early: VecDeque::new(),
			answer: Box::new(|_| {}),
			fetches: Fetches::default(),
			numbers: Numbers::new(),
		};
		Rig { dir, r, seen }
	}

	impl Rig {
		fn last(&self) -> State {
			self.seen.lock().unwrap().last().unwrap().state
		}
	}

	fn begin(id: u32, name: &str, size: u64, chunks: u32) -> DataMsg {
		DataMsg::FileBegin {
			id,
			name: name.into(),
			size,
			chunks,
		}
	}
	fn chunk(id: u32, index: u32, data: &[u8]) -> DataMsg {
		DataMsg::FileChunk {
			id,
			index,
			data: data.to_vec(),
		}
	}

	#[test]
	fn pieces_in_any_order_make_the_file() {
		let mut g = rig("legacy-order");
		for m in [
			chunk(7, 2, b"x"),
			begin(7, "../a.bin", 7, 3),
			chunk(7, 1, b"def"),
			chunk(7, 1, b"def"),
			chunk(7, 0, b"abc"),
		] {
			g.r.on(m);
		}
		assert_eq!(g.last(), State::Done);
		assert_eq!(std::fs::read(g.dir.join("a.bin")).unwrap(), b"abcdefx");
		// Its end, and one of an id-0 sender, change nothing.
		g.r.on(DataMsg::FileEnd { id: 7 });
		g.r.on(begin(0, "a.bin", 0, 0));
		assert!(g.dir.join("a (1).bin").exists() && g.r.open.is_empty());
	}

	#[test]
	fn the_end_does_not_overtake_the_last_piece() {
		let g = rig("legacy-end");
		let file = g.dir.join("a");
		std::fs::write(&file, vec![1u8; CHUNK + 1]).unwrap();
		let (tx, mut rx) = mpsc::channel(64);
		let config = g.r.config.clone();
		let send = std::thread::spawn(move || {
			let stop = Arc::new(Stop::default());
			send("i", "aa", "a", Ok(vec![Source::path(file)]), config, tx, Arc::default(), stop);
		});
		let (mut pieces, mut last) = (0, Instant::now());
		while let Some(m) = rx.blocking_recv() {
			match m {
				DataMsg::FileChunk { .. } => (pieces, last) = (pieces + 1, Instant::now()),
				DataMsg::FileEnd { .. } => assert!(last.elapsed() >= END_AFTER * 9 / 10),
				_ => {}
			}
		}
		send.join().unwrap();
		assert_eq!((pieces, g.last()), (2, State::Done));
	}

	#[test]
	fn a_hole_is_reported_and_leaves_nothing() {
		let mut g = rig("legacy-hole");
		g.r.on(begin(1, "a", 6, 2));
		g.r.on(chunk(1, 0, b"abc"));
		g.r.on(DataMsg::FileEnd { id: 1 });
		g.r.tick();
		assert_eq!(g.last(), State::Running, "a late piece may still come");
		let old = Instant::now().checked_sub(LATE * 2).unwrap();
		let t = g.r.open.get_mut(&1).unwrap();
		(t.at, t.ended) = (old, Some(old));
		g.r.tick();
		assert_eq!(g.last(), State::Failed(Reason::Incomplete));
		assert_eq!(std::fs::read_dir(&g.dir).unwrap().count(), 0);
	}

	#[test]
	fn nonsense_and_a_full_disk() {
		let mut g = rig("legacy-bad");
		g.r.on(begin(1, "a", 6, 2));
		g.r.on(chunk(1, 9, b"abc"));
		g.r.on(chunk(1, 0, b"abcdefgh"));
		g.r.on(chunk(1, 0, b"ab"));
		assert_eq!(
			g.r.open[&1].report.status.bytes, 0,
			"none of them fits the announced file"
		);
		g.r.on(begin(2, "b", u64::MAX, 2));
		assert_eq!(g.last(), State::Failed(Reason::NoSpace));
		// An old host's refusal.
		g.r.on(begin(3, "c", 0, 1));
		g.r.on(DataMsg::FileEnd { id: 3 });
		assert_eq!(g.last(), State::Failed(Reason::NotFound));
		g.r.config.allowed = Arc::new(|| false);
		g.r.on(chunk(1, 0, b"abc"));
		assert!(g.r.open.is_empty());
		// Every file of a peer without control is told, the pieces of it are not.
		let told = g.seen.lock().unwrap().len();
		g.r.on(begin(4, "x/d.bin", 6, 2));
		g.r.on(chunk(4, 0, b"abc"));
		assert_eq!(g.last(), State::Failed(Reason::NoControl));
		let seen = g.seen.lock().unwrap();
		assert_eq!((seen.len(), &seen[told].name[..]), (told + 1, "d.bin"));
	}
}
