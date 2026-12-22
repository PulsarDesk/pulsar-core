//! The side that saves. Runs on its own thread; everything it reads is untrusted.
//!
//! A file is written to one partial file in the target folder and gets its name once it is
//! complete and checked, so a name that shows is a whole file. A new copy never replaces what was
//! there before: a taken name gets a number, compared the way the file system compares (so also
//! `Data` and `data` on Windows). Only a file this same transfer saved earlier is replaced, when
//! the source changed since.
//!
//! An update of a folder that exists (`Head::update`) looks at each file there first: the same is
//! left alone, a different one is replaced in one step, and what cannot be is left and reported.
//! It never goes through a link, and asks [`Config::overwrite`] about every path.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, Metadata};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::existing::{self, Names, Seen};
use super::paths::{self, Rules};
use super::store::{self, Head, Record as Journal, Since};
use super::wire::{Control, Entry, Problem, Record, BLOCK};
use super::work::{Claim, End, Port, Reporter};
use super::{Config, Existing, Obstacle, Offer, Question, Reason, State, Target, Write as Writing};

/// Free space that is left alone.
pub const SPARE: u64 = 32 * 1024 * 1024;
/// A partial file is flushed to the disk after this much, and so is a finished one of this size.
const FLUSH_EVERY: u64 = 64 * 1024 * 1024;
const FLUSH_FILE: u64 = 4 * 1024 * 1024;
/// Entries that wait for their data, and the bytes of their paths. The sender announces 512.
const AHEAD_MAX: usize = 8192;
const AHEAD_BYTES: usize = 8 * 1024 * 1024;
/// Blocks of an old file whose checksums are told ahead of the sender's answers.
const COMPARE_AHEAD: u64 = 16;
/// Two files are written at the same time for all that the clocks tell when it is less than this
/// (ms): FAT keeps 2 s, and systems look at the clock only every few ms.
const AT_ONCE: i64 = 3_000;
/// So often one place is compared in one transfer. A sender offers a file that changes while it is
/// read three times; one that goes on like that only keeps the disk here busy.
const LOOKS: u8 = 10;
/// Offered names that become one and the same here get this many numbers in an update.
const NUMBERS: u32 = 100;

/// Finding a free name and taking it is one step for all transfers of this process.
static NAMING: Mutex<()> = Mutex::new(());

/// What the pump knows when a transfer comes in.
pub struct Incoming {
	pub peer: String,
	pub id: String,
	pub name: String,
	pub dest: String,
	pub folder: bool,
	/// We fetched it: save it here.
	pub into: Option<PathBuf>,
	/// ... by this name.
	pub wanted: Option<String>,
	/// What to do about folders that are there: we said so (`into` is set), or the sender (`None`:
	/// it does not know the question).
	pub existing: Option<Existing>,
	/// The sender knows the update records.
	pub modern: bool,
	/// The folders at the top of it.
	pub folders: Vec<String>,
	/// The sender's clock when it offered this (ms), 0 = unknown.
	pub now: i64,
}

pub fn run(mut port: Port, inc: Incoming, config: Config) -> End {
	let name = paths::local_name(&inc.name, Rules { windows: true });
	let mut report = Reporter::new(config.clone(), &inc.id, &inc.peer, false, &name);
	report.modern = inc.modern;
	// Held until the last report: the worker that takes over reports after it.
	let claim = Claim::take(&config.state_dir, &inc.peer, &inc.id, false, &port.stop);
	let r = match &claim {
		Ok(_) => {
			store::runs(&config.state_dir, &inc.peer, &inc.id);
			receive(&mut port, inc, name, config, &mut report)
		}
		Err(why) => Err(*why),
	};
	// Stopped from outside: that is the reason, whatever failed because of it.
	let r = r.map_err(|why| if port.stop.on() { port.stop.why() } else { why });
	report.finish(r, &port.stop)
}

fn receive(
	port: &mut Port,
	inc: Incoming,
	name: String,
	config: Config,
	report: &mut Reporter,
) -> Result<(), Reason> {
	// Both clocks now; what the offer took to get here makes the source look newer, never older.
	let clock = if inc.now > 0 {
		existing::now_ms() - inc.now
	} else {
		0
	};
	let requested = inc.into.is_some();
	let (dir, peer, id) = (&config.state_dir, &inc.peer[..], &inc.id[..]);
	let before = Journal::head(dir, peer, id);
	let going_on = store::started(dir, peer, id).is_some();
	// A transfer that was complete is asked about as well: this may be a sender that did not hear
	// so, or one that uses an old permission to send more.
	let target = (config.accept)(&Offer {
		id: inc.id.clone(),
		peer: inc.peer.clone(),
		requested,
		going_on,
		target: match &before {
			Some(h) => Some(h.target.clone()),
			None => inc.into.map(Target::from),
		},
		name: name.clone(),
		folder: inc.folder,
		dest: inc.dest.clone(),
	});
	let stays = |t: &Target| before.as_ref().is_some_and(|h| h.target.folder == t.folder);
	let target = target.and_then(|t| {
		// What made it is gone: most likely its drive. Never go on beside it.
		if going_on && stays(&t) && !t.folder.is_dir() {
			return Err(Reason::NoFolder);
		}
		may_write(&config, peer, id, &t, &t.folder, 0)?;
		Ok(t)
	});
	let target = match target {
		Ok(t) => t,
		Err(why) => {
			if why.resumable() {
				store::note_stop(dir, peer, id, why);
			} else if going_on {
				store::forget(dir, peer, id);
			}
			return Err(why);
		}
	};
	if before.is_some() && !(stays(&target) && target.folder.is_dir()) {
		// The app wants it somewhere else now; or it was complete, and all of it is gone.
		store::forget(dir, peer, id);
	}
	let mut journal = match Journal::load(dir, peer, id) {
		Some(j) => j,
		None => {
			let root = &target.folder;
			let mode = match inc.existing {
				Some(m) if inc.folder && (requested || config.overwrite.is_some()) => m,
				_ => Existing::NewCopy,
			};
			let mut folders = inc.folders;
			if folders.is_empty() && !inc.modern {
				folders.push(inc.name);
			}
			if let Some(asked) = &inc.wanted {
				// The other side does not choose which of our folders it changes.
				let local = |f: &str| paths::local_name(f, Rules { windows: true }).to_lowercase();
				folders.retain(|f| local(f) == asked.to_lowercase());
			}
			if mode != Existing::NewCopy {
				let (rules, mut names) = (paths::probe(root), Names::default());
				let mut seen = HashSet::new();
				folders.retain(|f| {
					seen.insert(f.clone()) && can_update(root, f, rules, &mut names, &config)
				});
			}
			if mode == Existing::Ask && !folders.is_empty() {
				report.question = Some(Question {
					folders: folders.clone(),
					answer_here: requested,
				});
				if !requested {
					// The sender ends it when it has heard this.
					port.control(Control::Exists { folders })?;
					let _ = port.next(Duration::from_secs(30))?;
				}
				return Err(Reason::Other);
			}
			std::fs::create_dir_all(root).map_err(|e| target_error(&e))?;
			let head = Head {
				peer: inc.peer.clone(),
				id: inc.id.clone(),
				name: name.clone(),
				target,
				update: if mode == Existing::Update {
					folders
				} else {
					Vec::new()
				},
			};
			Journal::create(dir, head).map_err(|e| disk(&e))?
		}
	};
	let update = !journal.head.update.is_empty();
	if update && !requested && config.overwrite.is_none() {
		// It began while the app still allowed updates.
		journal.discard();
		return Err(Reason::Refused);
	}
	if going_on {
		// Reading back what is there took a while, and the next step makes files.
		if let Err(why) = may_write(
			&config,
			peer,
			id,
			&journal.head.target,
			&journal.head.target.folder,
			0,
		) {
			journal.stopped(why);
			return Err(why);
		}
	}
	let mut s = Saver::new(journal, config);
	(s.clock, s.modern) = (clock, inc.modern);
	report.status.folder = Some(s.root.clone());
	for here in &s.journal.top {
		report.saved(s.root.join(here));
	}
	let r = port.control(Control::Accept { update }).and_then(|_| {
		report.set(State::Running);
		s.work(port, report)
	});
	s.close();
	let r = r.map_err(|why| match why {
		// Perhaps the app knows better what happened to the target.
		why if why.target_failed() => match s.may_write(&s.root, 0) {
			Err(better) => better,
			Ok(()) if !s.root.is_dir() => Reason::NoFolder,
			Ok(()) => why,
		},
		_ if port.stop.on() => port.stop.why(),
		why => why,
	});
	match r {
		Err(why) if why.resumable() => s.journal.stopped(why),
		Err(_) => s.journal.discard(),
		Ok(()) => {}
	}
	r
}

/// Does the app let this be written now?
pub fn may_write(
	config: &Config,
	peer: &str,
	id: &str,
	target: &Target,
	path: &Path,
	len: u64,
) -> Result<(), Reason> {
	match &config.before_write {
		Some(ask) => ask(&Writing {
			id,
			peer,
			target,
			path,
			len,
		}),
		None => Ok(()),
	}
}

/// Something else has the file open for a moment (Windows: a virus scanner, the search index).
/// Wait for it, up to two seconds.
fn patient<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
	let mut wait = Duration::from_millis(10);
	loop {
		match f() {
			Err(e) if wait < Duration::from_secs(1) && held(&e) => {
				std::thread::sleep(wait);
				wait *= 2;
			}
			r => return r,
		}
	}
}

fn held(e: &std::io::Error) -> bool {
	// Access denied, sharing violation, delete pending.
	cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 303))
}

/// Is only this file the trouble? The disk took its bytes, but the system does not let it have its
/// name (permissions, a virus scanner that took it away).
fn one_file(e: &std::io::Error) -> bool {
	e.kind() == ErrorKind::PermissionDenied
		|| (cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 225 | 226)))
}

/// Is there a real folder of this name that may be updated? Anything else there (a file, a link)
/// makes the copy a new one.
fn can_update(root: &Path, folder: &str, rules: Rules, names: &mut Names, config: &Config) -> bool {
	let Some([name]) = paths::split(folder)
		.as_deref()
		.map(<[&str; 1]>::try_from)
		.and_then(Result::ok)
	else {
		return false;
	};
	let name = paths::local_name(name, rules);
	let is_dir = std::fs::symlink_metadata(root.join(&name)).is_ok_and(|m| m.is_dir());
	let real = is_dir.then(|| names.real(root, &name)).flatten();
	real.is_some_and(|n| {
		config
			.overwrite
			.as_ref()
			.is_none_or(|may| may(&root.join(n)))
	})
}

/// An error at the target folder itself, where nothing could be made.
pub fn target_error(e: &std::io::Error) -> Reason {
	match e.kind() {
		ErrorKind::PermissionDenied => Reason::ReadOnly,
		ErrorKind::NotFound | ErrorKind::NotADirectory => Reason::NoFolder,
		_ => disk(e),
	}
}

pub fn disk(e: &std::io::Error) -> Reason {
	match e.kind() {
		ErrorKind::ReadOnlyFilesystem => Reason::ReadOnly,
		ErrorKind::InvalidFilename | ErrorKind::InvalidInput => Reason::BadName,
		ErrorKind::StorageFull | ErrorKind::QuotaExceeded | ErrorKind::FileTooLarge => {
			Reason::NoSpace
		}
		_ => {
			tracing::warn!(%e, "transfer: writing failed");
			Reason::DiskError
		}
	}
}

/// Why something was not saved.
enum Fail {
	/// The transfer stops.
	Stop(Reason),
	/// Only this file (or folder) is left out.
	Leave(Reason, Option<Obstacle>),
}

impl From<Reason> for Fail {
	fn from(r: Reason) -> Self {
		match r {
			// The disk does not take this name, or its path is too long.
			Reason::BadName => Fail::Leave(r, None),
			r => Fail::Stop(r),
		}
	}
}

const IN_THE_WAY: Fail = Fail::Leave(Reason::DiskError, Some(Obstacle::InTheWay));

/// An error at one place of a folder that exists: others may work.
fn at_one_place(e: &std::io::Error) -> Fail {
	if existing::in_use(e) {
		return Fail::Leave(Reason::DiskError, Some(Obstacle::InUse));
	}
	match e.kind() {
		ErrorKind::PermissionDenied
		| ErrorKind::ReadOnlyFilesystem
		| ErrorKind::CrossesDevices
		| ErrorKind::NotADirectory => {
			tracing::warn!(%e, "transfer: a file of the updated folder could not be written");
			Fail::Leave(Reason::DiskError, None)
		}
		// Something took its place just now.
		ErrorKind::IsADirectory | ErrorKind::DirectoryNotEmpty | ErrorKind::AlreadyExists => {
			IN_THE_WAY
		}
		_ => disk(e).into(),
	}
}

/// What is at a place of an updated folder. Paths are relative to the target, with real names.
enum Spot {
	Free(String),
	File(String, Metadata),
	Dir(String),
	/// A link, a device, or another file's short name.
	Blocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Compared {
	Same,
	Different,
	/// The same size, but only the content can tell.
	Unsure,
}

/// What an update found in a file's place.
enum Found {
	Same,
	Compare(Theirs, Option<Obstacle>),
}

/// The file here that an offered one is compared with.
struct Theirs {
	path: PathBuf,
	size: u64,
	/// Its checksum if it is a small one.
	sum: Option<[u8; 32]>,
	/// As it was before anything of it was read.
	seen: Seen,
}

/// A wanted file, in the order they come.
struct Wanted {
	entry: Entry,
	/// Where it may start.
	from: u64,
	/// To compare with.
	old: Option<Theirs>,
	/// It cannot be replaced; only compared.
	locked: Option<Obstacle>,
}

/// The file that is there, while the offered one is compared with it.
struct Old {
	path: PathBuf,
	size: u64,
	seen: Seen,
	file: Option<File>,
	/// The number of this comparison, see [`Control::Begin`].
	id: u32,
	/// The checksums up to here are told; those the sender has not answered yet.
	told: u64,
	sums: VecDeque<Option<[u8; 32]>>,
	/// Blocks from the start that are the same, as long as nothing had to be written.
	same: Vec<[u8; 32]>,
	buf: Vec<u8>,
}

impl Old {
	/// Checksum of a block; `None`: it cannot be read.
	fn sum(&mut self, at: u64, len: u64) -> Option<[u8; 32]> {
		if self.file.is_none() {
			self.file = File::open(&self.path).ok();
		}
		existing::sum(self.file.as_mut()?, at, len, &mut self.buf).ok()
	}

	/// All its blocks were the same: are they still? A program may have written to it since, or
	/// another transfer replaced it. With the source's time on it nobody would ever notice.
	fn still_same(&mut self, port: &Port) -> Result<bool, Reason> {
		for i in 0..3 {
			let now = match std::fs::symlink_metadata(&self.path) {
				Ok(m) if m.is_file() && m.len() == self.size => Seen::new(&self.path, &m),
				_ => return Ok(false),
			};
			// (Written to a moment ago: another write now would leave the same coarse time.)
			if now == self.seen && (i > 0 || !now.fresh(AT_ONCE)) {
				return Ok(true);
			}
			// Perhaps only its time or its permissions.
			(self.seen, self.file) = (now, None);
			let mut at = 0;
			for i in 0..self.same.len() {
				if port.stop.on() {
					return Err(port.stop.why());
				}
				let len = BLOCK.min(self.size - at);
				if self.sum(at, len) != Some(self.same[i]) {
					return Ok(false);
				}
				at += len;
			}
		}
		Ok(false)
	}
}

struct Current {
	entry: Entry,
	/// The partial file. `None`: a comparison that has found no difference yet.
	file: Option<File>,
	old: Option<Old>,
	locked: Option<Obstacle>,
	/// The old file changed while it was used: what follows is thrown away.
	spoiled: bool,
	at: u64,
	block: Sha256,
	in_block: u64,
	unflushed: u64,
	/// Checksum of the last block.
	sum: Option<[u8; 32]>,
}

/// The number to try next for a taken name: a folder may hold thousands that collide.
pub type Numbers = HashMap<PathBuf, u32>;

/// `make` in folder `parent` (relative to `root`) under the first name that is free: `name`,
/// `name (1)`, ... Returns the path relative to `root`.
pub fn free_name(
	root: &Path,
	parent: &str,
	name: &str,
	dir: bool,
	numbers: &mut Numbers,
	make: impl Fn(&Path) -> std::io::Result<()>,
) -> std::io::Result<String> {
	let join = |n: &str| {
		if parent.is_empty() {
			n.to_string()
		} else {
			format!("{parent}/{n}")
		}
	};
	// Names that differ only in case share a counter.
	let counter = root.join(join(&name.to_lowercase()));
	let mut n = 0;
	loop {
		let here = join(&if n == 0 {
			name.to_string()
		} else {
			paths::numbered(name, n, dir)
		});
		let path = root.join(&here);
		let one = NAMING.lock().unwrap_or_else(|e| e.into_inner());
		let r = match std::fs::symlink_metadata(&path) {
			Ok(_) => Err(ErrorKind::AlreadyExists.into()),
			Err(_) => make(&path),
		};
		drop(one);
		match r {
			Ok(()) => {
				if n > 0 {
					numbers.insert(counter, n + 1);
				}
				return Ok(here);
			}
			Err(e) if e.kind() == ErrorKind::AlreadyExists => {
				n = if n == 0 {
					numbers.get(&counter).copied().unwrap_or(1)
				} else {
					n + 1
				};
			}
			Err(e) => return Err(e),
		}
	}
}

struct Saver {
	journal: Journal,
	config: Config,
	root: PathBuf,
	rules: Rules,
	queue: VecDeque<Wanted>,
	/// Bytes of the paths in it.
	queued: usize,
	current: Option<Current>,
	numbers: Numbers,
	free: Option<(Instant, u64)>,
	/// The peer knows the update records.
	modern: bool,
	/// What to add to the sender's times to get ours (ms).
	clock: i64,
	/// Update: how coarse times are here.
	step: i64,
	names: Names,
	/// Update: which offered file (path hash) has which place here (hash of the path here).
	claimed: HashMap<u64, u64>,
	/// Numbered files that were taken for an earlier copy by their size and time alone.
	guessed: HashSet<u64>,
	/// How often a place was compared by content.
	looks: HashMap<u64, u8>,
	/// Update: folders [`Config::overwrite`] agreed to.
	agreed: HashSet<String>,
	/// The names at the top that the journal has.
	tops: HashSet<String>,
}

impl Saver {
	fn new(journal: Journal, config: Config) -> Self {
		let root = journal.head.target.folder.clone();
		let step = if !journal.head.update.is_empty() {
			existing::time_step(&root)
		} else {
			1
		};
		#[cfg(test)]
		let step = config.coarse.unwrap_or(step);
		Self {
			rules: paths::probe(&root),
			root,
			tops: journal.top.iter().cloned().collect(),
			journal,
			config,
			queue: VecDeque::new(),
			queued: 0,
			current: None,
			numbers: Numbers::new(),
			free: None,
			modern: false,
			clock: 0,
			step,
			names: Names::default(),
			claimed: HashMap::new(),
			guessed: HashSet::new(),
			looks: HashMap::new(),
			agreed: HashSet::new(),
		}
	}

	fn work(&mut self, port: &mut Port, report: &mut Reporter) -> Result<(), Reason> {
		let mut told = Instant::now();
		loop {
			let wait = if self.compare_ahead(port)? {
				Duration::ZERO
			} else {
				Duration::from_millis(250)
			};
			let rec = port.next(wait)?;
			if told.elapsed() >= Duration::from_millis(250) {
				told = Instant::now();
				port.control(Control::Progress {
					files: report.status.files,
					bytes: report.status.bytes,
				})?;
				report.tick();
			}
			match rec {
				None => {}
				Some(Record::Data(d)) => {
					self.data(&d, port, report)?;
					report.status.bytes += d.len() as u64;
				}
				Some(Record::Check(sum)) => self.check(&sum)?,
				Some(Record::Control(c)) => match c {
					Control::Totals { files, bytes, done } => {
						(report.status.files_total, report.status.bytes_total) =
							(Some(files), Some(bytes));
						if done {
							self.journal.totals(files, bytes).map_err(|e| disk(&e))?;
						}
						// How much of an update is there already shows only file by file.
						if !self.updates() {
							// Refuse early what will not fit. What an earlier session saved counts,
							// although the sender has not come to it yet.
							let small = self.current.as_ref().filter(|c| c.entry.size <= BLOCK);
							let there = self
								.journal
								.there()
								.saturating_add(small.map_or(0, |c| c.at));
							self.fits(bytes.saturating_sub(there))?;
						}
					}
					Control::Entry(e) => {
						if let Some(reply) = self.entry(e, report)? {
							port.control(reply)?;
						}
					}
					Control::Begin { from, compare } => {
						let e = self.begin(from, compare)?;
						report.status.current = e;
						report.status.bytes += from;
					}
					Control::Same {} => {
						report.status.bytes += self.same(port, report)?;
					}
					Control::End { ok, differs } => self.end(ok, differs, port, report)?,
					Control::Problem(p) => {
						let path = p.path.chars().take(4096).collect();
						report.problem(Problem { path, ..p });
					}
					Control::Finish { links } => {
						if self.current.is_some() || !self.queue.is_empty() {
							return Err(Reason::Protocol);
						}
						report.status.links = links;
						report.status.current.clear();
						self.journal.end();
						let s = &report.status;
						port.control(Control::Complete {
							files: s.files,
							bytes: s.bytes,
							problems: s.problems.iter().take(20).cloned().collect(),
							problem_count: s.problem_count,
						})?;
						return Ok(());
					}
					_ => return Err(Reason::Protocol),
				},
			}
		}
	}

	/// A path of the target folder, relative to it.
	fn below(&self, path: &Path) -> String {
		let below = path.strip_prefix(&self.root).unwrap_or(path);
		below.to_string_lossy().replace('\\', "/")
	}

	/// The local path of a name in a folder.
	fn at(&self, rel: &str) -> PathBuf {
		if rel.is_empty() {
			self.root.clone()
		} else {
			self.root.join(rel)
		}
	}

	/// A folder of the transfer, made if needed: its path here, relative to the target.
	fn dir(&mut self, names: &[&str], report: &mut Reporter) -> Result<String, Fail> {
		if names.is_empty() {
			return Ok(String::new());
		}
		let sent = names.join("/");
		let parent = self.dir(&names[..names.len() - 1], report)?;
		let known = self.journal.dirs.get(&sent);
		// Ours from before, unless somebody put a link there since (or above it).
		let known = known
			.filter(|h| h.rsplit_once('/').map_or("", |(p, _)| p) == parent)
			.cloned();
		let there = known
			.as_ref()
			.map(|h| std::fs::symlink_metadata(self.at(h)));
		let here = match (known, there) {
			(Some(h), Some(Ok(m))) if m.is_dir() => {
				if !self.may_dir(&h) {
					return Err(Fail::Leave(Reason::Refused, None));
				}
				h
			}
			_ => {
				let name = paths::local_name(names[names.len() - 1], self.rules);
				let here = if self.updates() {
					self.update_dir(&parent, &name, (names.len() == 1).then_some(names[0]))?
				} else {
					self.new_dir(&parent, &name)?
				};
				self.journal.add_dir(&sent, &here).map_err(|e| disk(&e))?;
				here
			}
		};
		if names.len() == 1 {
			self.top(&here, report)?;
		}
		Ok(here)
	}

	/// This file or folder at the top of the transfer is here.
	fn top(&mut self, here: &str, report: &mut Reporter) -> Result<(), Reason> {
		if self.tops.insert(here.into()) {
			self.journal.add_top(here).map_err(|e| disk(&e))?;
			report.saved(self.root.join(here));
		}
		Ok(())
	}

	/// ... to the partial file.
	fn may_fill(&self, len: u64) -> Result<(), Reason> {
		let c = self.current.as_ref().ok_or(Reason::Protocol)?;
		self.may_write(&self.temp(&c.entry), len)
	}

	/// Does the app let this be written now?
	fn may_write(&self, path: &Path, len: u64) -> Result<(), Reason> {
		let h = &self.journal.head;
		may_write(&self.config, &h.peer, &h.id, &h.target, path, len)
	}

	fn new_dir(&mut self, parent: &str, name: &str) -> Result<String, Reason> {
		self.may_write(&self.at(parent).join(name), 0)?;
		let make = |p: &Path| std::fs::create_dir(p);
		let made = free_name(&self.root, parent, name, true, &mut self.numbers, make);
		made.map_err(|e| match parent {
			"" => target_error(&e),
			_ => disk(&e),
		})
	}

	/// The folder of this name in an update: the one that is there, or a new one.
	/// `top`: what it was offered as, at the top of the transfer.
	fn update_dir(&mut self, parent: &str, name: &str, top: Option<&str>) -> Result<String, Fail> {
		for _ in 0..3 {
			if let Some(h) = self.try_dir(parent, name, top)? {
				return Ok(h);
			}
		}
		Err(IN_THE_WAY)
	}

	/// `None`: something took the place just now, look again.
	fn try_dir(
		&mut self,
		parent: &str,
		name: &str,
		top: Option<&str>,
	) -> Result<Option<String>, Fail> {
		// Only what the question or the offer named is agreed to.
		let agreed = top.is_none_or(|t| self.journal.head.update.iter().any(|u| u == t));
		match self.look(parent, name) {
			Spot::Dir(_) if !agreed => Ok(Some(self.new_dir(parent, name)?)),
			Spot::Dir(h) if self.may_dir(&h) => Ok(Some(h)),
			Spot::Free(h) if self.may_dir(&h) => {
				let path = self.at(&h);
				self.may_write(&path, 0)?;
				match std::fs::create_dir(&path) {
					// Another transfer that updates the same folder, most likely.
					Err(e) if e.kind() == ErrorKind::AlreadyExists => return Ok(None),
					r => r.map_err(|e| at_one_place(&e))?,
				}
				self.names.add(&path);
				Ok(Some(h))
			}
			// What the user picked goes beside what cannot be updated, as in a new copy.
			_ if top.is_some() => {
				let h = self.new_dir(parent, name)?;
				self.names.add(&self.at(&h));
				Ok(Some(h))
			}
			Spot::Dir(_) | Spot::Free(_) => Err(Fail::Leave(Reason::Refused, None)),
			_ => Err(IN_THE_WAY),
		}
	}

	fn updates(&self) -> bool {
		!self.journal.head.update.is_empty()
	}

	/// May this path of an updated folder be written to?
	fn may(&self, here: &str) -> bool {
		!self.updates()
			|| self
				.config
				.overwrite
				.as_ref()
				.is_none_or(|may| may(&self.at(here)))
	}

	fn may_dir(&mut self, here: &str) -> bool {
		if self.agreed.contains(here) {
			return true;
		}
		let yes = self.may(here);
		if yes {
			self.agreed.insert(here.into());
		}
		yes
	}

	/// What is at `name` in the folder `parent`, which is a real one.
	fn look(&mut self, parent: &str, name: &str) -> Spot {
		let below = |n: &str| {
			if parent.is_empty() {
				n.to_string()
			} else {
				format!("{parent}/{n}")
			}
		};
		let dir = self.at(parent);
		let Ok(m) = std::fs::symlink_metadata(dir.join(name)) else {
			return Spot::Free(below(name));
		};
		match self.names.real(&dir, name) {
			Some(n) if m.is_dir() => Spot::Dir(below(&n)),
			Some(n) if m.is_file() => Spot::File(below(&n), m),
			_ => Spot::Blocked,
		}
	}

	/// The place of an offered file in an update. Two that the file system here cannot tell apart
	/// (`a` and `A` on Windows) must not replace each other: the second gets a number.
	fn spot(&mut self, parent: &str, name: &str, e: &Entry) -> Spot {
		let sent = store::path_hash(&e.path);
		for n in 0..=NUMBERS {
			let numbered = paths::numbered(name, n, false);
			let spot = self.look(parent, if n == 0 { name } else { &numbered });
			let here = match &spot {
				Spot::Free(h) | Spot::File(h, _) => h,
				_ if n == 0 => return spot,
				_ => continue,
			};
			let place = store::path_hash(here);
			match self.claimed.get(&place) {
				Some(s) if *s == sent => return spot,
				Some(_) => continue,
				None => {}
			}
			// A numbered name that is there may be the user's own file, unless it looks like this
			// one from an earlier copy.
			let ours = match &spot {
				Spot::File(h, m) if n > 0 => {
					self.journal.named.get(&sent) == Some(h)
						|| m.len() == e.size && self.same_time(e, m)
				}
				_ => true,
			};
			if ours {
				if n > 0
					&& matches!(&spot, Spot::File(h, _) if self.journal.named.get(&sent) != Some(h))
				{
					self.guessed.insert(place);
				}
				self.claimed.insert(place, sent);
				return spot;
			}
		}
		Spot::Blocked
	}

	/// The same last change: the offered time, or what the file system here makes of it.
	fn same_time(&self, e: &Entry, m: &Metadata) -> bool {
		// Whatever the peer says, no overflow.
		if e.mtime <= 0 {
			return false;
		}
		let here = existing::mtime(m);
		let off = (here - e.mtime).abs();
		off == 0 || off < self.step && here % self.step == 0
	}

	/// Is the file here the offered one? Decided by size and times, which cost nothing.
	fn compare(&self, e: &Entry, here: &str, m: &Metadata) -> Compared {
		if m.len() != e.size {
			return Compared::Different;
		}
		if e.size == 0 {
			return Compared::Same;
		}
		// This transfer saved it, but the machine may have lost power. That it was saved is no proof
		// of what is there now: a power cut can bring the old file back, and somebody may have
		// written to it while the transfer was paused.
		let saved = self.journal.saved.get(&store::path_hash(&e.path));
		if saved.is_some_and(|s| s.sig == 0 || s.doubt.is_some()) {
			return Compared::Unsure;
		}
		let exact = e.mtime > 0 && existing::mtime(m) == e.mtime;
		if !self.modern {
			// This sender cannot compare: what is unsure is sent whole. So where the disk here keeps
			// no exact time a near one has to do, or all of it would be sent each time.
			return match exact || self.step <= 10 && self.same_time(e, m) {
				true => Compared::Same,
				false => Compared::Unsure,
			};
		}
		// A near time may be the rounded one of a copy, or a file written a moment earlier. So may
		// an equal one where times are coarse.
		if !exact || self.step > 1 {
			return Compared::Unsure;
		}
		let placed = existing::placed(&self.at(here), m);
		let sure = if e.changed > 0 && placed > 0 {
			// Changed after it was copied, though the time says it is old: some program put that
			// back. Or both were written at the same moment, and neither is a copy.
			e.changed.saturating_add(self.clock).saturating_add(AT_ONCE) <= placed
		} else {
			// Only the time says something. It has to be one that was set.
			existing::whole_ms(m)
		};
		match sure {
			true => Compared::Same,
			false => Compared::Unsure,
		}
	}

	/// Where a file of this transfer was saved, if its place says so.
	fn saved_at(&self, e: &Entry, names: &[&str]) -> Option<PathBuf> {
		if let Some(here) = self.journal.named.get(&store::path_hash(&e.path)) {
			return Some(self.at(here));
		}
		let parent = match &names[..names.len() - 1] {
			[] => String::new(),
			p => self.journal.dirs.get(&p.join("/"))?.clone(),
		};
		Some(
			self.at(&parent)
				.join(paths::local_name(names[names.len() - 1], self.rules)),
		)
	}

	/// The answer for a file; folders get none.
	fn entry(&mut self, e: Entry, report: &mut Reporter) -> Result<Option<Control>, Reason> {
		let Some(names) = paths::split(&e.path) else {
			tracing::warn!(path = ?e.path, "transfer: refused, the peer sent a path that leaves the folder");
			return Err(Reason::Protocol);
		};
		if e.dir {
			return match self.dir(&names, report) {
				Err(f) => {
					self.leave(e.path, f, report)?;
					Ok(None)
				}
				Ok(_) => Ok(None),
			};
		}
		if self.queue.len() >= AHEAD_MAX
			|| self.queued + e.path.len() > AHEAD_BYTES
			|| i64::try_from(e.size).is_err()
		{
			return Err(Reason::Protocol);
		}
		let parent = match self.dir(&names[..names.len() - 1], report) {
			Err(f) => return self.leave(e.path, f, report).map(Some),
			Ok(p) => p,
		};
		let single = names.len() == 1;
		if self.updates() && !single {
			let name = paths::local_name(names[names.len() - 1], self.rules);
			return match self.update_file(&e, &parent, &name, report) {
				Err(f) => self.leave(e.path, f, report).map(Some),
				Ok(None) => Ok(Some(self.want(e, None, None))),
				Ok(Some(Found::Same)) => {
					report.status.files += 1;
					report.status.bytes += e.size;
					Ok(Some(Control::Skip {
						problem: None,
						obstacle: None,
					}))
				}
				Ok(Some(Found::Compare(old, locked))) => Ok(Some(self.want(e, Some(old), locked))),
			};
		}
		let sig = store::signature(&e);
		let saved = self.journal.saved.get(&store::path_hash(&e.path));
		// (Without a time it may be another file by now.)
		if saved.is_some_and(|s| (s.sig, s.size) == (sig, e.size)) && e.mtime >= 0 {
			let there = self
				.saved_at(&e, &names)
				.and_then(|p| Some((std::fs::symlink_metadata(&p).ok()?, p)));
			// It was complete once; what somebody made of it since is theirs.
			let there = there.filter(|(m, p)| {
				m.is_file() && m.len() == e.size && self.journal.read_back(&e, p)
					|| self.journal.since_saved(&e, p) == Since::Edited
			});
			if let Some((_, p)) = there {
				report.status.files += 1;
				report.status.bytes += e.size;
				if single {
					self.top(&self.below(&p), report)?;
				}
				return Ok(Some(Control::Skip {
					problem: None,
					obstacle: None,
				}));
			}
		}
		Ok(Some(self.want(e, None, None)))
	}

	/// One file or folder is left out, or everything stops. The answer for a file.
	fn leave(&mut self, path: String, f: Fail, report: &mut Reporter) -> Result<Control, Reason> {
		match f {
			Fail::Stop(why) => Err(why),
			Fail::Leave(reason, obstacle) => {
				report.problem(Problem {
					path,
					reason,
					obstacle,
				});
				Ok(Control::Skip {
					problem: Some(reason),
					obstacle,
				})
			}
		}
	}

	/// What to do with an offered file of an updated folder. `None`: send it.
	fn update_file(
		&mut self,
		e: &Entry,
		parent: &str,
		name: &str,
		report: &mut Reporter,
	) -> Result<Option<Found>, Fail> {
		let (here, m) = match self.spot(parent, name, e) {
			Spot::Free(h) => (h, None),
			Spot::File(h, m) => (h, Some(m)),
			Spot::Dir(_) | Spot::Blocked => return Err(IN_THE_WAY),
		};
		if !self.may(&here) {
			return Err(Fail::Leave(Reason::Refused, None));
		}
		let Some(m) = m else { return Ok(None) };
		let mut same = self.compare(e, &here, &m);
		if same == Compared::Same {
			return Ok(Some(Found::Same));
		}
		let place = store::path_hash(&here);
		let looks = self.looks.entry(place).or_default();
		*looks += 1;
		if *looks > LOOKS {
			return Err(Fail::Stop(Reason::Protocol));
		}
		let guessed = self.guessed.contains(&place);
		if !self.modern {
			if guessed {
				return Err(IN_THE_WAY);
			}
			same = Compared::Different;
		}
		let path = self.at(&here);
		let theirs = |path: &Path, sum| Theirs {
			size: m.len(),
			seen: Seen::new(path, &m),
			path: PathBuf::from(path),
			sum,
		};
		let mut old = theirs(&path, None);
		// It only looks like an earlier copy of this one, and may be the user's own.
		let kept = guessed.then_some(Obstacle::InTheWay);
		let locked = kept.or_else(|| existing::locked(&path, &m));
		let small = e.size <= BLOCK;
		if same == Compared::Different {
			if locked.is_some() {
				return Err(Fail::Leave(Reason::DiskError, locked));
			}
			if small || !self.modern || m.len() == 0 {
				return Ok(None);
			}
			return Ok(Some(Found::Compare(old, None)));
		}
		if small {
			report.status.current.clone_from(&e.path);
			let read = File::open(&path)
				.and_then(|mut f| existing::sum(&mut f, 0, e.size, &mut Vec::new()));
			match (read, locked) {
				(Ok(s), _) => old.sum = Some(s),
				(Err(_), Some(_)) => return Err(Fail::Leave(Reason::DiskError, locked)),
				(Err(_), None) => return Ok(None),
			}
		}
		Ok(Some(Found::Compare(old, locked)))
	}

	/// Ask for a file, from where the partial file ends if it is of this one.
	fn want(&mut self, e: Entry, old: Option<Theirs>, locked: Option<Obstacle>) -> Control {
		let sig = store::signature(&e);
		let part = &self.journal.part;
		// Another large file before it takes the partial file's place.
		let large = |e: &Entry| e.size > BLOCK;
		let taken = self.queue.iter().any(|q| large(&q.entry))
			|| self.current.as_ref().is_some_and(|c| large(&c.entry));
		let free = !taken && locked.is_none();
		let (from, tail) = if free && part.of == sig && part.upto > 0 && part.upto <= e.size {
			(part.upto, part.tail.clone())
		} else {
			(0, String::new())
		};
		let want = Control::Want {
			from,
			tail,
			old: old.as_ref().map_or(0, |o| o.size),
			sum: old
				.as_ref()
				.and_then(|o| o.sum)
				.map_or(String::new(), |s| store::hex(&s)),
			check: locked,
		};
		self.queued += e.path.len();
		self.queue.push_back(Wanted {
			entry: e,
			from,
			old,
			locked,
		});
		want
	}

	/// Would so many more bytes fit?
	fn fits(&mut self, more: u64) -> Result<(), Reason> {
		let old = self
			.free
			.is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(2));
		if old {
			self.free = (self.config.free_space)(&self.root).map(|f| (Instant::now(), f));
		}
		match self.free {
			Some((_, free)) if more > free.saturating_sub(SPARE) => {
				tracing::warn!(more, free, "transfer: not enough free space");
				Err(Reason::NoSpace)
			}
			_ => Ok(()),
		}
	}

	/// Where a file is written until it is complete.
	fn temp(&self, e: &Entry) -> PathBuf {
		if e.size > BLOCK {
			self.journal.part_file()
		} else {
			self.journal.small_file()
		}
	}

	fn begin(&mut self, from: u64, compare: u32) -> Result<String, Reason> {
		if self.current.is_some() {
			return Err(Reason::Protocol);
		}
		let w = self.queue.pop_front().ok_or(Reason::Protocol)?;
		self.queued -= w.entry.path.len();
		// The sender may start over, but not anywhere else.
		if from != 0 && from != w.from || compare > 0 && w.old.is_none() {
			return Err(Reason::Protocol);
		}
		let name = w.entry.path.clone();
		let old = w.old.filter(|_| compare > 0).map(|o| Old {
			path: o.path,
			size: o.size,
			seen: o.seen,
			file: None,
			id: compare,
			told: if o.sum.is_some() { w.entry.size } else { from },
			sums: o.sum.into_iter().map(Some).collect(),
			same: Vec::new(),
			buf: Vec::new(),
		});
		// A comparison writes nothing before the first difference.
		let write = from > 0 || old.is_none();
		self.current = Some(Current {
			entry: w.entry,
			file: None,
			old,
			locked: w.locked,
			spoiled: false,
			at: from,
			block: Sha256::new(),
			in_block: 0,
			unflushed: 0,
			sum: None,
		});
		// The sender ends a locked one without data.
		if write && w.locked.is_none() {
			self.open_part(from)?;
		}
		Ok(name)
	}

	/// Open the partial file of the current one, to go on at `from`.
	fn open_part(&mut self, from: u64) -> Result<(), Reason> {
		let c = self.current.as_ref().ok_or(Reason::Protocol)?;
		let (entry, size) = (c.entry.clone(), c.entry.size);
		self.fits(size - from)?;
		let path = self.temp(&entry);
		self.may_write(&path, 0)?;
		if size <= BLOCK {
			self.journal.start_small().map_err(|e| disk(&e))?;
		}
		let open = || -> std::io::Result<File> {
			// A link put there by somebody else must not be followed.
			if from == 0 || !std::fs::symlink_metadata(&path)?.is_file() {
				match std::fs::remove_file(&path) {
					Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
					_ => {}
				}
				return File::options().write(true).create_new(true).open(&path);
			}
			let mut f = File::options().write(true).open(&path)?;
			f.set_len(from)?;
			f.seek(SeekFrom::Start(from))?;
			Ok(f)
		};
		let file = patient(open).map_err(|e| target_error(&e))?;
		if from == 0 && size > BLOCK {
			self.journal.start_part(&entry).map_err(|e| disk(&e))?;
		}
		if let Some(c) = &mut self.current {
			c.file = Some(file);
		}
		Ok(())
	}

	/// Tell the checksum of the next block of the old file. `false`: nothing to do now.
	fn compare_ahead(&mut self, port: &Port) -> Result<bool, Reason> {
		let Some(c) = &mut self.current else {
			return Ok(false);
		};
		let (at, size) = (c.at, c.entry.size);
		let Some(old) = &mut c.old else {
			return Ok(false);
		};
		let len = BLOCK.min(size - old.told);
		if len == 0 || old.told + len > old.size || old.told > at + COMPARE_AHEAD * BLOCK {
			return Ok(false);
		}
		let sum = old.sum(old.told, len);
		old.told += len;
		old.sums.push_back(sum);
		port.control(Control::Sum {
			of: old.id,
			sum: sum.map_or(String::new(), |s| store::hex(&s)),
		})?;
		Ok(true)
	}

	/// The next block is the one the old file has. Returns its length.
	fn same(&mut self, port: &Port, report: &mut Reporter) -> Result<u64, Reason> {
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		let len = BLOCK.min(c.entry.size - c.at);
		let old = c.old.as_mut().ok_or(Reason::Protocol)?;
		let Some(Some(sum)) = old.sums.pop_front() else {
			return Err(Reason::Protocol);
		};
		if c.in_block != 0 || len == 0 || c.at + len > old.size {
			return Err(Reason::Protocol);
		}
		if c.file.is_none() {
			old.same.push(sum);
			c.at += len;
		} else {
			self.copy_block(len, &sum, port, report)?;
		}
		Ok(len)
	}

	/// The first difference: the blocks that were the same go into a new partial file.
	fn write_same(&mut self, port: &Port, report: &mut Reporter) -> Result<(), Reason> {
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		let old = c.old.as_mut().ok_or(Reason::Protocol)?;
		if c.locked.is_some() {
			return Err(Reason::Protocol);
		}
		let same = std::mem::take(&mut old.same);
		c.at = 0;
		let size = c.entry.size;
		self.open_part(0)?;
		for sum in same {
			let at = self.current.as_ref().map_or(0, |c| c.at);
			self.copy_block(BLOCK.min(size - at), &sum, port, report)?;
		}
		Ok(())
	}

	/// Take a block from the old file, if it is still what was compared.
	fn copy_block(
		&mut self,
		len: u64,
		sum: &[u8; 32],
		port: &Port,
		report: &mut Reporter,
	) -> Result<(), Reason> {
		// Gigabytes may be copied here before the next record is looked at.
		if port.stop.on() {
			return Err(port.stop.why());
		}
		report.tick();
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		let old = c.old.as_mut().ok_or(Reason::Protocol)?;
		if !c.spoiled && old.sum(c.at, len) != Some(*sum) {
			c.spoiled = true;
		}
		c.at += len;
		if c.spoiled {
			return Ok(());
		}
		self.may_fill(len)?;
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		let old = c.old.as_mut().ok_or(Reason::Protocol)?;
		let file = c.file.as_mut().ok_or(Reason::Protocol)?;
		file.write_all(&old.buf).map_err(|e| disk(&e))?;
		self.block_done(len, sum)
	}

	fn data(&mut self, d: &[u8], port: &Port, report: &mut Reporter) -> Result<(), Reason> {
		let c = self.current.as_ref().ok_or(Reason::Protocol)?;
		let len = d.len() as u64;
		if len > c.entry.size - c.at || c.in_block + len > BLOCK {
			return Err(Reason::Protocol);
		}
		if c.file.is_none() {
			self.write_same(port, report)?;
		}
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		c.at += len;
		c.in_block += len;
		if c.spoiled {
			return Ok(());
		}
		self.may_fill(len)?;
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		let file = c.file.as_mut().ok_or(Reason::Protocol)?;
		file.write_all(d).map_err(|e| disk(&e))?;
		c.block.update(d);
		Ok(())
	}

	fn check(&mut self, sum: &[u8; 32]) -> Result<(), Reason> {
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		if c.in_block == 0 {
			return Err(Reason::Protocol);
		}
		let len = std::mem::take(&mut c.in_block);
		if let Some(old) = c.old.as_mut().filter(|o| c.at <= o.size) {
			// It was told that this block differs.
			old.sums.pop_front().ok_or(Reason::Protocol)?;
		}
		let ours: [u8; 32] = std::mem::take(&mut c.block).finalize().into();
		if c.spoiled {
			return Ok(());
		}
		if ours != *sum {
			tracing::warn!(path = ?c.entry.path, at = c.at, "transfer: checksum mismatch");
			return Err(Reason::Corrupt);
		}
		self.block_done(len, sum)
	}

	/// A block of the partial file is complete, checked and written.
	fn block_done(&mut self, len: u64, sum: &[u8; 32]) -> Result<(), Reason> {
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		c.unflushed += len;
		c.sum = Some(*sum);
		if len == BLOCK && c.at < c.entry.size {
			let flush = c.unflushed >= FLUSH_EVERY;
			if let Some(f) = c.file.as_ref().filter(|_| flush) {
				f.sync_data().map_err(|e| disk(&e))?;
				c.unflushed = 0;
			}
			self.journal.add_block(c.at, sum).map_err(|e| disk(&e))?;
			if flush {
				self.journal.synced().map_err(|e| disk(&e))?;
			}
		}
		Ok(())
	}

	fn end(
		&mut self,
		ok: bool,
		differs: bool,
		port: &Port,
		report: &mut Reporter,
	) -> Result<(), Reason> {
		let c = self.current.as_ref().ok_or(Reason::Protocol)?;
		let (path, bytes) = (c.entry.path.clone(), c.at);
		let (temp, large) = (self.temp(&c.entry), c.entry.size > BLOCK);
		let locked = c.locked.filter(|_| differs && !ok);
		let r = match locked {
			Some(o) => {
				self.current = None;
				Err(Fail::Leave(Reason::DiskError, Some(o)))
			}
			None => self.place(ok, port, report),
		};
		match r {
			// Only this file is lost.
			Err(f @ Fail::Leave(..)) => {
				self.current = None;
				let _ = std::fs::remove_file(temp);
				if large {
					self.journal.drop_part().map_err(|e| disk(&e))?;
				}
				report.status.bytes = report.status.bytes.saturating_sub(bytes);
				self.leave(path, f, report).map(|_| ())
			}
			Err(Fail::Stop(why)) => Err(why),
			Ok(()) => Ok(()),
		}
	}

	fn place(&mut self, ok: bool, port: &Port, report: &mut Reporter) -> Result<(), Fail> {
		let c = self.current.as_ref().ok_or(Reason::Protocol)?;
		if !ok {
			// It comes again as a new entry, or was given up.
			report.status.bytes = report.status.bytes.saturating_sub(c.at);
			self.current = None;
			return Ok(());
		}
		if c.at != c.entry.size || c.in_block != 0 {
			return Err(Reason::Protocol.into());
		}
		let unwritten = c.file.is_none();
		if unwritten && c.old.as_ref().is_some_and(|o| o.size != c.entry.size) {
			// All of it is the start of the longer file here.
			self.write_same(port, report)?;
		}
		let mut c = self.current.take().ok_or(Reason::Protocol)?;
		if let Some(old) = c.old.as_mut().filter(|_| c.file.is_none()) {
			c.spoiled = !old.still_same(port)?;
		}
		if c.spoiled {
			return Err(Fail::Leave(Reason::Changed, None));
		}
		let e = c.entry;
		let names = paths::split(&e.path).ok_or(Reason::Protocol)?;
		let (parents, last) = (&names[..names.len() - 1], names[names.len() - 1]);
		let parent = self.dir(parents, report)?;
		let plain = paths::local_name(last, self.rules);
		let update = self.updates() && names.len() > 1;
		let time = UNIX_EPOCH.checked_add(Duration::from_millis(e.mtime.max(0) as u64));
		let time = time.filter(|_| e.mtime > 0);
		let Some(file) = c.file else {
			// The old one is the same. With the right time the next look is quicker.
			let old = c.old.ok_or(Reason::Protocol)?;
			drop(old.file);
			if c.locked.is_none() {
				let open = File::options().write(true).open(&old.path);
				if let (Ok(f), Some(t)) = (open, time) {
					let _ = f.set_modified(t);
				}
			}
			// (It may be the file of an earlier break: what was read just now proves little.)
			self.note(&e, &parent, &plain, &old.path, false, None)?;
			report.status.files += 1;
			return Ok(());
		};
		drop(c.old);
		let part = self.temp(&e);
		let sum = match e.size {
			0 => Some(Sha256::digest([]).into()),
			_ => c.sum.filter(|_| e.size <= BLOCK),
		};
		let mut flushed = e.size >= FLUSH_FILE;
		if let Some(t) = time {
			// Some file systems cannot; the copy is whole all the same.
			let _ = file.set_modified(t);
		}
		// Whatever is written to it from now on is not ours.
		let (got, at) = (
			file.metadata().map_or(0, |m| existing::mtime(&m)),
			existing::now_ms(),
		);
		let spot = update.then(|| self.spot(&parent, &plain, &e));
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			let mode = |m: &Metadata| m.permissions().mode() & 0o777;
			// Who may use it stays as it was.
			let old = match &spot {
				Some(Spot::File(_, m)) => Some(mode(m)),
				_ => None,
			};
			if let Ok(new) = file.metadata().map(|m| mode(&m)) {
				let mode = old.unwrap_or(new);
				// Whoever may read it may run it, as `chmod +x` does.
				let run = if e.exec { (mode & 0o444) >> 2 } else { 0 };
				let mode = self.config.file_mode.unwrap_or(mode | run) & 0o777;
				if mode != new {
					// By name: a PS5 has been seen to take `chmod`, but nobody tried `fchmod` there.
					let mode = std::fs::Permissions::from_mode(mode);
					let _ = std::fs::set_permissions(&part, mode);
				}
			}
		}
		if let Some(spot) = spot {
			let (here, old) = match spot {
				Spot::Free(h) => (h, None),
				Spot::File(h, m) => (h, Some(m)),
				Spot::Dir(_) | Spot::Blocked => return Err(IN_THE_WAY),
			};
			if !self.may(&here) {
				return Err(Fail::Leave(Reason::Refused, None));
			}
			let path = self.at(&here);
			if let Some(m) = old {
				if m.permissions().readonly() {
					return Err(Fail::Leave(Reason::DiskError, Some(Obstacle::ReadOnly)));
				}
				// After a power cut there must be the old file or the new one.
				flushed = true;
			}
			if flushed {
				file.sync_data().map_err(|e| disk(&e))?;
			}
			drop(file);
			self.may_write(&path, 0)?;
			if let Some(f) = &self.config.before_replace {
				f(&path).map_err(|e| at_one_place(&e))?;
			}
			// Flushing takes a while. A link or a folder that came to this place since is not ours to
			// replace. A file is, as one that came a moment earlier: another transfer may update the
			// same folder.
			if self.dir(parents, report)? != parent {
				return Err(IN_THE_WAY);
			}
			let replace = || {
				let _one = NAMING.lock().unwrap_or_else(|e| e.into_inner());
				match std::fs::symlink_metadata(&path) {
					Ok(m) if m.is_file() => {}
					Err(e) if e.kind() == ErrorKind::NotFound => {}
					Err(e) if held(&e) => return Err(e),
					_ => return Err(ErrorKind::AlreadyExists.into()),
				}
				std::fs::rename(&part, &path)
			};
			patient(replace).map_err(|e| at_one_place(&e))?;
			self.names.add(&path);
			self.note(&e, &parent, &plain, &path, flushed, sum)?;
			report.status.files += 1;
			return Ok(());
		}
		if flushed {
			file.sync_data().map_err(|e| disk(&e))?;
		}
		drop(file);
		self.may_write(&self.at(&parent).join(&plain), 0)?;
		// The source changed after this transfer had saved it once, or a drive lost it: replace our
		// own copy, but not what somebody made of it since. That keeps its name.
		let ours = self
			.journal
			.saved
			.contains_key(&store::path_hash(&e.path))
			.then(|| self.saved_at(&e, &names))
			.flatten();
		let folder = self.at(&parent);
		let ours = ours.filter(|p| {
			p.parent() == Some(&folder) && self.journal.since_saved(&e, p) == Since::Ours
		});
		let refused = std::cell::Cell::new(false);
		let rename = |to: &Path| {
			patient(|| std::fs::rename(&part, to)).inspect_err(|e| refused.set(one_file(e)))
		};
		let left_out = |why: Reason| match refused.get() {
			true => Fail::Leave(why, None),
			false => why.into(),
		};
		let here = match ours {
			Some(p) => {
				rename(&p).map_err(|e| left_out(disk(&e)))?;
				self.journal
					.add_file(&e, None, flushed, sum.as_ref())
					.map_err(|e| disk(&e))?;
				p
			}
			None => {
				let here = free_name(
					&self.root,
					&parent,
					&plain,
					false,
					&mut self.numbers,
					rename,
				);
				let here = here.map_err(|e| left_out(disk(&e)))?;
				let here = self.at(&here);
				self.note(&e, &parent, &plain, &here, flushed, sum)?;
				here
			}
		};
		self.journal.add_placed(&e, got, at).map_err(|e| disk(&e))?;
		if names.len() == 1 {
			self.top(&self.below(&here), report)?;
		}
		report.status.files += 1;
		Ok(())
	}

	/// Write down that a file is here, and where, if not under its plain name.
	fn note(
		&mut self,
		e: &Entry,
		parent: &str,
		plain: &str,
		path: &Path,
		flushed: bool,
		sum: Option<[u8; 32]>,
	) -> Result<(), Reason> {
		let last = path.file_name().map(|n| n.to_string_lossy());
		let last = last.filter(|n| n != plain).map(|n| {
			if parent.is_empty() {
				n.to_string()
			} else {
				format!("{parent}/{n}")
			}
		});
		self.journal
			.add_file(e, last.as_deref(), flushed, sum.as_ref())
			.map_err(|e| disk(&e))
	}

	/// Whatever ends the work: the partial file is as good as its journal says.
	fn close(&mut self) {
		self.current = None;
	}
}

#[cfg(test)]
mod tests {
	use super::super::work::{test_dir, Stop};
	use super::*;
	use std::sync::{mpsc as std_mpsc, Arc};

	/// Feed records to a receiver without a network. Returns how it ended and what it answered.
	fn feed(
		dir: &Path,
		id: &str,
		recs: Vec<Record>,
		change: impl FnOnce(&mut Config),
	) -> (End, Vec<Control>, super::super::Status) {
		feed_as(dir, id, recs, change, |_| {})
	}

	fn feed_as(
		dir: &Path,
		id: &str,
		recs: Vec<Record>,
		change: impl FnOnce(&mut Config),
		offer: impl FnOnce(&mut Incoming),
	) -> (End, Vec<Control>, super::super::Status) {
		let mut config = Config::new(dir.join("state"));
		let target = dir.join("target");
		config.accept = Arc::new(move |_| Ok(target.clone().into()));
		let last = Arc::new(Mutex::new(None));
		let l = last.clone();
		config.on_status = Arc::new(move |s| *l.lock().unwrap() = Some(s));
		change(&mut config);
		let (out, mut answers) = tokio::sync::mpsc::channel(100_000);
		let (tx, input) = std_mpsc::channel();
		for r in recs {
			tx.send(r.encode()).unwrap();
		}
		drop(tx);
		let port = Port {
			out,
			input,
			used: Arc::default(),
			wake: Arc::default(),
			stop: Arc::new(Stop::default()),
			records: Default::default(),
		};
		let mut inc = Incoming {
			peer: "aa".into(),
			id: id.into(),
			name: "x".into(),
			dest: String::new(),
			folder: true,
			into: None,
			wanted: None,
			existing: None,
			modern: false,
			folders: Vec::new(),
			now: 0,
		};
		offer(&mut inc);
		let end = run(port, inc, config);
		let mut got = Vec::new();
		while let Ok(b) = answers.try_recv() {
			let mut r = super::super::wire::Records::default();
			r.push(&b);
			match r.next() {
				Ok(Some(Record::Control(Control::Progress { .. }))) => {}
				Ok(Some(Record::Control(c))) => got.push(c),
				r => panic!("{r:?}"),
			}
		}
		let s = last.lock().unwrap().take().unwrap();
		(end, got, s)
	}

	const END: Control = Control::End {
		ok: true,
		differs: false,
	};

	fn begin(from: u64) -> Control {
		Control::Begin { from, compare: 0 }
	}

	fn c(c: Control) -> Record {
		Record::Control(c)
	}

	fn file(path: &str, data: &[u8]) -> Vec<Record> {
		file_at(path, data, 1000)
	}

	fn file_at(path: &str, data: &[u8], mtime: i64) -> Vec<Record> {
		let e = Entry {
			path: path.into(),
			size: data.len() as u64,
			mtime,
			..Entry::default()
		};
		let mut v = vec![c(Control::Entry(e)), c(begin(0))];
		for b in data.chunks(BLOCK as usize) {
			v.extend(
				b.chunks(super::super::wire::PIECE)
					.map(|p| Record::Data(p.to_vec())),
			);
			v.push(Record::Check(Sha256::digest(b).into()));
		}
		v.push(c(END));
		v
	}

	fn folder(path: &str) -> Record {
		c(Control::Entry(Entry {
			path: path.into(),
			dir: true,
			..Entry::default()
		}))
	}

	fn done() -> Record {
		c(Control::Finish { links: 0 })
	}

	fn all_files(dir: &Path) -> Vec<String> {
		fn walk(d: &Path, rel: String, out: &mut Vec<String>) {
			for e in std::fs::read_dir(d).unwrap().flatten() {
				let r = format!("{rel}{}", e.file_name().to_string_lossy());
				if e.path().is_dir() {
					out.push(format!("{r}/"));
					walk(&e.path(), format!("{r}/"), out);
				} else {
					out.push(r);
				}
			}
		}
		let mut v = Vec::new();
		walk(dir, String::new(), &mut v);
		v.sort();
		v
	}

	#[test]
	fn a_hostile_path_ends_the_transfer_and_writes_nothing() {
		for p in ["../evil", "/etc/evil", "a/../../evil", "a//evil", ""] {
			let d = test_dir("rx-hostile");
			let (end, _, s) = feed(&d, &store::new_id(), file(p, b"x"), |_| {});
			assert_eq!(end, End::Stopped(Reason::Protocol), "{p:?}");
			assert_eq!(s.state, State::Failed(Reason::Protocol));
			assert_eq!(
				all_files(&d),
				["state/", "target/"],
				"{p:?}: nothing left, no journal either"
			);
		}
	}

	#[test]
	fn drive_letters_and_backslashes_are_only_names() {
		let d = test_dir("rx-names");
		let mut r = file("C:\\Windows\\evil.dll", b"x");
		r.extend(file("..\\..\\evil", b"y"));
		r.push(done());
		assert_eq!(feed(&d, &store::new_id(), r, |_| {}).0, End::Done);
		let got = all_files(&d.join("target"));
		assert_eq!(got.len(), 2);
		assert!(got.iter().all(|n| !n.contains(['/', '\\'])), "{got:?}");
	}

	#[test]
	fn nothing_that_was_there_is_replaced() {
		let d = test_dir("rx-exists");
		let t = d.join("target");
		std::fs::create_dir_all(t.join("Game")).unwrap();
		std::fs::write(t.join("Game/save"), b"mine").unwrap();
		std::fs::write(t.join("a.txt"), b"mine").unwrap();
		let recs = || {
			let mut r = vec![folder("Game")];
			r.extend(file("Game/save", b"theirs"));
			r.extend(file("a.txt", b"theirs"));
			r.push(done());
			r
		};
		let (_, _, s) = feed(&d, &store::new_id(), recs(), |_| {});
		assert_eq!(s.saved_as(), Some(&*t.join("Game (1)")));
		feed(&d, &store::new_id(), recs(), |_| {});
		assert_eq!(
			all_files(&t),
			[
				"Game (1)/",
				"Game (1)/save",
				"Game (2)/",
				"Game (2)/save",
				"Game/",
				"Game/save",
				"a (1).txt",
				"a (2).txt",
				"a.txt"
			]
		);
		assert_eq!(std::fs::read(t.join("Game/save")).unwrap(), b"mine");
		assert_eq!(std::fs::read(t.join("a.txt")).unwrap(), b"mine");
	}

	/// Two names the target cannot tell apart (or that become one) both survive. Run it with
	/// `TMPDIR` on a case-insensitive disk to see the case part work.
	#[test]
	fn colliding_names_all_survive() {
		let d = test_dir("rx-collide");
		let mut r = vec![folder("Data"), folder("data")];
		r.extend(file("Data/x", b"1"));
		r.extend(file("data/x", b"2"));
		r.extend(file("a\\b", b"3"));
		r.extend(file("a_b", b"4"));
		r.push(done());
		feed(&d, &store::new_id(), r, |_| {});
		let t = d.join("target");
		let mut data: Vec<Vec<u8>> = all_files(&t)
			.iter()
			.filter(|f| !f.ends_with('/'))
			.map(|f| std::fs::read(t.join(f)).unwrap())
			.collect();
		data.sort();
		assert_eq!(data, [b"1", b"2", b"3", b"4"]);
	}

	/// The same in an update, again and again: `Data/x` and `data/x` are both there, once. Run it
	/// with `TMPDIR` on a case-insensitive disk too.
	#[test]
	fn colliding_names_survive_updates() {
		let d = test_dir("rx-collide-up");
		let t = d.join("target");
		std::fs::create_dir_all(t.join("Game")).unwrap();
		for round in 0..3 {
			let mut r = vec![folder("Game"), folder("Game/Data"), folder("Game/data")];
			for (p, data) in [("Game/Data/x", b"1"), ("Game/data/x", b"2")] {
				let f = file(p, data);
				// Wanted only the first time.
				let n = if round == 0 { f.len() } else { 1 };
				r.extend(f.into_iter().take(n));
			}
			r.push(done());
			let (end, _, s) = feed_as(
				&d,
				&store::new_id(),
				r,
				|c| c.overwrite = Some(Arc::new(|_| true)),
				|i| {
					(i.existing, i.modern) = (Some(Existing::Update), true);
					i.folders = vec!["Game".into()];
				},
			);
			assert_eq!((end, s.files), (End::Done, 2), "round {round}: {s:?}");
			let files = all_files(&t).into_iter().filter(|f| !f.ends_with('/'));
			let mut data: Vec<_> = files.map(|f| std::fs::read(t.join(f)).unwrap()).collect();
			data.sort();
			assert_eq!(data, [b"1", b"2"], "round {round}");
		}
	}

	#[cfg(unix)]
	#[test]
	fn links_planted_in_the_target_are_not_followed() {
		let d = test_dir("rx-link");
		let t = d.join("target");
		let out = d.join("outside");
		std::fs::create_dir_all(&out).unwrap();
		std::fs::create_dir_all(&t).unwrap();
		std::os::unix::fs::symlink(&out, t.join("Game")).unwrap();
		let id = store::new_id();
		let mut r = file("Game/x", b"1");
		r.truncate(r.len() - 1);
		// The transfer breaks off; its own folder is swapped for a link; it goes on.
		feed(&d, &id, r, |_| {});
		let mut r = vec![folder("Game")];
		r.extend(file("Game/y", b"2"));
		feed(&d, &id, r, |_| {});
		std::fs::rename(t.join("Game (1)"), t.join("moved")).unwrap();
		std::os::unix::fs::symlink(&out, t.join("Game (1)")).unwrap();
		let mut r = file("Game/z", b"3");
		r.push(done());
		assert_eq!(feed(&d, &id, r, |_| {}).0, End::Done);
		assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
	}

	#[test]
	fn it_goes_on_where_it_stopped() {
		let d = test_dir("rx-resume");
		let id = store::new_id();
		let big: Vec<u8> = (0..BLOCK as usize * 2 + 500)
			.map(|i| (i / 91) as u8)
			.collect();
		let mut r = vec![folder("g"), folder("g/empty")];
		r.extend(file("g/a", b"hello"));
		let mut part = file("g/big", &big);
		part.truncate(2 + 2 * 65 + 1); // two blocks and a bit
		r.extend(part);
		let (end, _, s) = feed(&d, &id, r, |_| {});
		assert_eq!(
			(end, s.state),
			(
				End::Stopped(Reason::Disconnected),
				State::Paused(Reason::Disconnected)
			)
		);

		let entry = |p: &str, n: usize| {
			c(Control::Entry(Entry {
				path: p.into(),
				size: n as u64,
				mtime: 1000,
				..Entry::default()
			}))
		};
		let head = || {
			vec![
				folder("g"),
				folder("g/empty"),
				entry("g/a", 5),
				entry("g/big", big.len()),
			]
		};
		// Only at the start or where the receiver said.
		let mut r = head();
		r.push(c(begin(BLOCK)));
		let (end, got, _) = feed(&d, &store::new_id(), r, |_| {});
		assert_eq!(end, End::Stopped(Reason::Protocol));
		assert!(
			matches!(got[2], Control::Want { from: 0, .. }),
			"another transfer knows nothing: {got:?}"
		);

		let mut r = head();
		r.push(c(begin(2 * BLOCK)));
		// 64 pieces and a checksum per block.
		r.extend(file("g/big", &big).into_iter().skip(2 + 2 * 65));
		r.push(done());
		let (end, got, s) = feed(&d, &id, r, |_| {});
		assert_eq!(end, End::Done);
		assert_eq!(
			got[1],
			Control::Skip {
				problem: None,
				obstacle: None
			}
		);
		let sum = store::hex(&Sha256::digest(&big[BLOCK as usize..2 * BLOCK as usize]));
		assert_eq!(
			got[2],
			Control::Want {
				from: 2 * BLOCK,
				tail: sum,
				old: 0,
				sum: String::new(),
				check: None,
			}
		);
		assert_eq!((s.files, s.bytes), (2, big.len() as u64 + 5));
		let t = d.join("target");
		assert_eq!(
			all_files(&t),
			["g (1)/", "g (1)/empty/", "g/", "g/a", "g/big", "g/empty/"]
		);
		assert!(std::fs::read(t.join("g/big")).unwrap() == big);
	}

	#[test]
	fn a_source_that_changed_since_replaces_our_own_copy_only() {
		let d = test_dir("rx-changed");
		let id = store::new_id();
		let mut r = file("a", b"old");
		r.extend(file("b", b"same"));
		feed(&d, &id, r, |_| {});
		let mut r = file_at("a", b"new!", 2000);
		r.push(done());
		assert_eq!(feed(&d, &id, r, |_| {}).0, End::Done);
		let t = d.join("target");
		assert_eq!(all_files(&t), ["a", "b"]);
		assert_eq!(std::fs::read(t.join("a")).unwrap(), b"new!");
	}

	#[test]
	fn a_wrong_checksum_is_noticed() {
		let d = test_dir("rx-corrupt");
		let mut r = file("a", b"hello");
		r[2] = Record::Data(b"hellO".to_vec());
		let (end, _, s) = feed(&d, &store::new_id(), r, |_| {});
		assert_eq!(
			(end, s.state),
			(
				End::Stopped(Reason::Corrupt),
				State::Paused(Reason::Corrupt)
			)
		);
		assert!(!d.join("target/a").exists());
	}

	#[test]
	fn hostile_sizes_and_orders() {
		let id = store::new_id;
		let e = |size| {
			c(Control::Entry(Entry {
				path: "a".into(),
				size,
				..Entry::default()
			}))
		};
		let b = c(begin(0));
		for (what, recs) in [
			(
				"more data than announced",
				vec![e(1), b.clone(), Record::Data(vec![0; 2])],
			),
			("data for nothing", vec![Record::Data(vec![0; 2])]),
			("less data than announced", vec![e(9), b.clone(), c(END)]),
			("a start never offered", vec![e(9), c(begin(5))]),
			("an absurd size", vec![e(u64::MAX)]),
			(
				"no checksum",
				vec![e(1), b.clone(), Record::Data(vec![0]), c(END)],
			),
			("done too early", vec![e(1), done()]),
			("receiver talk", vec![c(Control::Accept { update: false })]),
		] {
			let d = test_dir("rx-sizes");
			assert_eq!(
				feed(&d, &id(), recs, |_| {}).0,
				End::Stopped(Reason::Protocol),
				"{what}"
			);
			assert!(all_files(&d.join("target")).is_empty(), "{what}");
		}
	}

	#[test]
	fn a_full_disk_is_noticed_before_and_while_writing() {
		let d = test_dir("rx-full");
		let big = c(Control::Totals {
			files: 1,
			bytes: 1 << 40,
			done: false,
		});
		let (_, _, s) = feed(&d, &store::new_id(), vec![big], |c| {
			c.free_space = Arc::new(|_| Some(1 << 39))
		});
		assert_eq!(s.state, State::Paused(Reason::NoSpace));

		let id = store::new_id();
		let full = |c: &mut Config| c.before_write = Some(Arc::new(|_| Err(Reason::NoSpace)));
		let (_, _, s) = feed(&d, &id, file("a", b"hello"), full);
		assert_eq!(s.state, State::Paused(Reason::NoSpace));
		assert!(!d.join("target/a").exists());
		// Room was made: the same transfer goes on.
		let mut r = file("a", b"hello");
		r.push(done());
		assert_eq!(feed(&d, &id, r, |_| {}).0, End::Done);
		assert_eq!(all_files(&d.join("target")), ["a"]);
	}

	#[test]
	fn what_is_here_already_needs_no_room() {
		let d = test_dir("rx-room");
		let id = store::new_id();
		let big = vec![7u8; 100_000];
		feed(&d, &id, file("a", &big), |_| {});
		// The sender counts faster than it comes to what is here.
		let mut r = vec![c(Control::Totals {
			files: 2,
			bytes: 100_500,
			done: true,
		})];
		r.extend(file("b", &[1; 500]));
		r.push(done());
		let little = |c: &mut Config| c.free_space = Arc::new(|_| Some(SPARE + 1000));
		assert_eq!(feed(&d, &id, r.clone(), little).0, End::Done);
		let (_, _, s) = feed(&d, &store::new_id(), r, little);
		assert_eq!(s.state, State::Paused(Reason::NoSpace));
	}

	#[test]
	fn a_finished_transfer_is_no_permission_for_more() {
		let d = test_dir("rx-ended");
		let id = store::new_id();
		let with = |more: Vec<Record>| {
			let mut r = file("a", b"x");
			r.extend(more);
			r.push(done());
			r
		};
		assert_eq!(feed(&d, &id, with(vec![]), |_| {}).0, End::Done);
		let no = |c: &mut Config| c.accept = super::super::accept_requested();
		for _ in 0..2 {
			let (end, got, _) = feed(&d, &id, with(file("b", b"y")), no);
			assert_eq!((end, got), (End::Stopped(Reason::Refused), vec![]));
			assert!(store::stored(&d.join("state")).is_empty());
		}
		// A sender that did not hear the last word finds everything here.
		let mut again = with(vec![]);
		again.drain(1..5);
		let (end, got, _) = feed(&d, &id, again, |_| {});
		assert_eq!(
			(end, &got[1]),
			(
				End::Done,
				&Control::Skip {
					problem: None,
					obstacle: None
				}
			)
		);
		assert_eq!(all_files(&d.join("target")), ["a"]);
	}

	#[cfg(unix)]
	#[test]
	fn a_file_the_system_refuses_is_left_out_alone_and_modes_are_set() {
		use std::os::unix::fs::PermissionsExt;
		let d = test_dir("rx-denied");
		let id = store::new_id();
		feed(&d, &id, vec![folder("g")], |_| {});
		let g = d.join("target/g");
		std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o555)).unwrap();
		if std::fs::write(g.join("t"), b"").is_ok() {
			return; // root
		}
		let mut r = file("g/x", b"1");
		r.extend(file("b", b"2"));
		r.push(done());
		let (end, _, s) = feed(&d, &id, r, |c| c.file_mode = Some(0o755));
		std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o755)).unwrap();
		assert_eq!((end, s.files, s.problem_count), (End::Done, 1, 1));
		assert_eq!(s.problems[0].reason, Reason::DiskError);
		assert_eq!(all_files(&d.join("target")), ["b", "g/"]);
		let mode = std::fs::metadata(d.join("target/b")).unwrap().permissions();
		assert_eq!(mode.mode() & 0o777, 0o755);
	}

	#[test]
	fn a_refused_offer_leaves_no_trace() {
		let d = test_dir("rx-refused");
		let (end, got, _) = feed(&d, &store::new_id(), file("a", b"x"), |c| {
			c.accept = super::super::accept_requested()
		});
		assert_eq!((end, got), (End::Stopped(Reason::Refused), vec![]));
		assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
	}
}
