//! The side that saves. Runs on its own thread; everything it reads is untrusted.
//!
//! A file is written to one partial file in the target folder and gets its name once it is
//! complete and checked, so a name that shows is a whole file. Nothing that was there before is
//! ever replaced: a taken name gets a number, compared the way the file system compares (so also
//! `Data` and `data` on Windows). Only a file this same transfer saved earlier is replaced, when
//! the source changed since.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::paths::{self, Rules};
use super::store::{self, Head, Record as Journal};
use super::wire::{Control, Entry, Problem, Record, BLOCK};
use super::work::{Claim, End, Port, Reporter};
use super::{Config, Offer, Reason, State};

/// Free space that is left alone.
pub const SPARE: u64 = 32 * 1024 * 1024;
/// A partial file is flushed to the disk after this much, and so is a finished one of this size.
const FLUSH_EVERY: u64 = 64 * 1024 * 1024;
const FLUSH_FILE: u64 = 4 * 1024 * 1024;
/// Entries that wait for their data, and the bytes of their paths. The sender announces 512.
const AHEAD_MAX: usize = 8192;
const AHEAD_BYTES: usize = 8 * 1024 * 1024;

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
}

pub fn run(mut port: Port, inc: Incoming, config: Config) -> End {
	let name = paths::local_name(&inc.name, Rules { windows: true });
	let mut report = Reporter::new(config.clone(), &inc.id, &inc.peer, false, &name);
	// Held until the last report: the worker that takes over reports after it.
	let claim = Claim::take(&config.state_dir, &inc.peer, &inc.id, false, &port.stop);
	let r = match &claim {
		Ok(_) => receive(&mut port, inc, name, config, &mut report),
		Err(why) => Err(*why),
	};
	// Stopped from outside: that is the reason, whatever failed because of it.
	let r = r.map_err(|why| if port.stop.on() { port.stop.why() } else { why });
	report.finish(r)
}

fn receive(
	port: &mut Port,
	inc: Incoming,
	name: String,
	config: Config,
	report: &mut Reporter,
) -> Result<(), Reason> {
	let into = inc.into;
	let ask = || match &into {
		Some(dir) => Ok(dir.clone()),
		None => (config.accept)(&Offer {
			requested: false,
			name: name.clone(),
			folder: inc.folder,
			dest: inc.dest.clone(),
		}),
	};
	let journal = match Journal::load(&config.state_dir, &inc.peer, &inc.id) {
		Some(mut j) => {
			// It was complete: this may be a sender that did not hear so, or one that uses an old
			// permission to send more.
			if j.ended() {
				if let Err(why) = ask() {
					j.end();
					return Err(why);
				}
			}
			j
		}
		None => {
			let root = ask()?;
			std::fs::create_dir_all(&root).map_err(|e| disk(&e))?;
			let head = Head {
				peer: inc.peer.clone(),
				id: inc.id.clone(),
				name: name.clone(),
				root,
			};
			Journal::create(&config.state_dir, head).map_err(|e| disk(&e))?
		}
	};
	let mut s = Saver::new(journal, config);
	port.control(Control::Accept {})?;
	report.set(State::Running);
	let r = s.work(port, report);
	s.close();
	match &r {
		Err(why) if !why.resumable() => s.journal.discard(),
		_ => {}
	}
	r
}

/// Something else has the file open for a moment (Windows: a virus scanner, the search index).
/// Wait for it, up to two seconds.
fn patient<T>(mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
	let mut wait = Duration::from_millis(10);
	loop {
		match f() {
			Err(e) if wait < Duration::from_secs(1) && in_use(&e) => {
				std::thread::sleep(wait);
				wait *= 2;
			}
			r => return r,
		}
	}
}

fn in_use(e: &std::io::Error) -> bool {
	// Access denied, sharing violation, delete pending.
	cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 303))
}

/// Is only this file the trouble? The disk took its bytes, but the system does not let it have its
/// name (permissions, a virus scanner that took it away).
fn one_file(e: &std::io::Error) -> bool {
	e.kind() == ErrorKind::PermissionDenied
		|| (cfg!(windows) && matches!(e.raw_os_error(), Some(32 | 225 | 226)))
}

pub fn disk(e: &std::io::Error) -> Reason {
	match e.kind() {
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

struct Current {
	entry: Entry,
	file: File,
	at: u64,
	block: Sha256,
	in_block: u64,
	unflushed: u64,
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
) -> Result<String, Reason> {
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
			Err(e) => return Err(disk(&e)),
		}
	}
}

struct Saver {
	journal: Journal,
	config: Config,
	root: PathBuf,
	rules: Rules,
	/// Wanted files in the order they come, with where they start.
	queue: VecDeque<(Entry, u64)>,
	/// Bytes of their paths.
	queued: usize,
	current: Option<Current>,
	numbers: Numbers,
	free: Option<(Instant, u64)>,
	/// The last error was about one file only (see [`one_file`]).
	one_file: bool,
}

impl Saver {
	fn new(journal: Journal, config: Config) -> Self {
		let root = journal.head.root.clone();
		Self {
			rules: paths::probe(&root),
			root,
			journal,
			config,
			queue: VecDeque::new(),
			queued: 0,
			current: None,
			numbers: Numbers::new(),
			free: None,
			one_file: false,
		}
	}

	fn work(&mut self, port: &mut Port, report: &mut Reporter) -> Result<(), Reason> {
		let mut told = Instant::now();
		loop {
			let rec = port.next(Duration::from_millis(250))?;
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
					self.data(&d)?;
					report.status.bytes += d.len() as u64;
				}
				Some(Record::Check(sum)) => self.check(&sum)?,
				Some(Record::Control(c)) => match c {
					Control::Totals { files, bytes, .. } => {
						(report.status.files_total, report.status.bytes_total) =
							(Some(files), Some(bytes));
						// Refuse early what will not fit. What an earlier session saved counts,
						// although the sender has not come to it yet.
						let small = self.current.as_ref().filter(|c| c.entry.size <= BLOCK);
						let there = self
							.journal
							.there()
							.saturating_add(small.map_or(0, |c| c.at));
						self.fits(bytes.saturating_sub(there))?;
					}
					Control::Entry(e) => {
						if let Some(reply) = self.entry(e, report)? {
							port.control(reply)?;
						}
					}
					Control::Begin { from } => {
						let e = self.begin(from)?;
						report.status.current = e;
						report.status.bytes += from;
					}
					Control::End { ok } => self.end(ok, report)?,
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

	/// The local path of a name in a folder.
	fn at(&self, rel: &str) -> PathBuf {
		if rel.is_empty() {
			self.root.clone()
		} else {
			self.root.join(rel)
		}
	}

	/// A folder of the transfer, made if needed: its path here, relative to the target.
	fn dir(&mut self, names: &[&str], report: &mut Reporter) -> Result<String, Reason> {
		if names.is_empty() {
			return Ok(String::new());
		}
		let sent = names.join("/");
		let parent = self.dir(&names[..names.len() - 1], report)?;
		if let Some(here) = self.journal.dirs.get(&sent) {
			// Ours from before, unless somebody put a link there since (or above it).
			let below = here.rsplit_once('/').map_or("", |(p, _)| p) == parent;
			if below && std::fs::symlink_metadata(self.at(here)).is_ok_and(|m| m.is_dir()) {
				if names.len() == 1 {
					report.status.saved_as.get_or_insert(self.root.join(here));
				}
				return Ok(here.clone());
			}
		}
		let name = paths::local_name(names[names.len() - 1], self.rules);
		let here = free_name(&self.root, &parent, &name, true, &mut self.numbers, |p| {
			std::fs::create_dir(p)
		})?;
		self.journal.add_dir(&sent, &here).map_err(|e| disk(&e))?;
		if names.len() == 1 {
			report.status.saved_as.get_or_insert(self.root.join(&here));
		}
		Ok(here)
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
				Err(Reason::BadName) => {
					report.problem(Problem {
						path: e.path,
						reason: Reason::BadName,
					});
					Ok(None)
				}
				r => r.map(|_| None),
			};
		}
		self.queued += e.path.len();
		if self.queue.len() >= AHEAD_MAX
			|| self.queued > AHEAD_BYTES
			|| i64::try_from(e.size).is_err()
		{
			return Err(Reason::Protocol);
		}
		match self.dir(&names[..names.len() - 1], report) {
			Err(Reason::BadName) => {
				self.queued -= e.path.len();
				report.problem(Problem {
					path: e.path,
					reason: Reason::BadName,
				});
				return Ok(Some(Control::Skip {
					problem: Some(Reason::BadName),
				}));
			}
			r => r?,
		};
		let sig = store::signature(&e);
		if self
			.journal
			.saved
			.get(&store::path_hash(&e.path))
			.is_some_and(|s| *s == (sig, e.size))
		{
			let there = self
				.saved_at(&e, &names)
				.and_then(|p| Some((std::fs::symlink_metadata(&p).ok()?, p)));
			if let Some((_, p)) = there.filter(|(m, _)| m.is_file() && m.len() == e.size) {
				report.status.files += 1;
				report.status.bytes += e.size;
				if names.len() == 1 {
					report.status.saved_as.get_or_insert(p);
				}
				self.queued -= e.path.len();
				return Ok(Some(Control::Skip { problem: None }));
			}
		}
		let part = &self.journal.part;
		// Another large file before it takes the partial file's place.
		let large = |e: &Entry| e.size > BLOCK;
		let taken = self.queue.iter().any(|q| large(&q.0))
			|| self.current.as_ref().is_some_and(|c| large(&c.entry));
		let (from, tail) = if !taken && part.of == sig && part.upto > 0 && part.upto <= e.size {
			(part.upto, part.tail.clone())
		} else {
			(0, String::new())
		};
		self.queue.push_back((e, from));
		Ok(Some(Control::Want { from, tail }))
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

	fn begin(&mut self, from: u64) -> Result<String, Reason> {
		if self.current.is_some() {
			return Err(Reason::Protocol);
		}
		let (entry, offered) = self.queue.pop_front().ok_or(Reason::Protocol)?;
		self.queued -= entry.path.len();
		// The sender may start over, but not anywhere else.
		if from != 0 && from != offered {
			return Err(Reason::Protocol);
		}
		self.fits(entry.size - from)?;
		let path = self.temp(&entry);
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
		let file = patient(open).map_err(|e| disk(&e))?;
		if from == 0 && entry.size > BLOCK {
			self.journal.start_part(&entry).map_err(|e| disk(&e))?;
		}
		let name = entry.path.clone();
		self.current = Some(Current {
			entry,
			file,
			at: from,
			block: Sha256::new(),
			in_block: 0,
			unflushed: 0,
		});
		Ok(name)
	}

	fn data(&mut self, d: &[u8]) -> Result<(), Reason> {
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		let len = d.len() as u64;
		if len > c.entry.size - c.at || c.in_block + len > BLOCK {
			return Err(Reason::Protocol);
		}
		if let Some(f) = &self.config.before_write {
			f(d.len()).map_err(|e| disk(&e))?;
		}
		c.file.write_all(d).map_err(|e| disk(&e))?;
		c.block.update(d);
		c.at += len;
		c.in_block += len;
		Ok(())
	}

	fn check(&mut self, sum: &[u8; 32]) -> Result<(), Reason> {
		let c = self.current.as_mut().ok_or(Reason::Protocol)?;
		if c.in_block == 0 {
			return Err(Reason::Protocol);
		}
		let ours: [u8; 32] = std::mem::take(&mut c.block).finalize().into();
		if ours != *sum {
			tracing::warn!(path = ?c.entry.path, at = c.at, "transfer: checksum mismatch");
			return Err(Reason::Corrupt);
		}
		c.unflushed += c.in_block;
		let whole = std::mem::take(&mut c.in_block) == BLOCK;
		if whole && c.at < c.entry.size {
			let flush = c.unflushed >= FLUSH_EVERY;
			if flush {
				c.file.sync_data().map_err(|e| disk(&e))?;
				c.unflushed = 0;
			}
			self.journal.add_block(c.at, sum).map_err(|e| disk(&e))?;
			if flush {
				self.journal.synced().map_err(|e| disk(&e))?;
			}
		}
		Ok(())
	}

	fn end(&mut self, ok: bool, report: &mut Reporter) -> Result<(), Reason> {
		let path = self
			.current
			.as_ref()
			.map(|c| c.entry.path.clone())
			.unwrap_or_default();
		match self.place(ok, report) {
			// The disk does not take this name, its path is too long, or the system keeps it from us:
			// only this file is lost.
			Err(reason) if reason == Reason::BadName || std::mem::take(&mut self.one_file) => {
				let _ = std::fs::remove_file(self.journal.part_file());
				let _ = std::fs::remove_file(self.journal.small_file());
				report.problem(Problem { path, reason });
				Ok(())
			}
			r => r,
		}
	}

	fn place(&mut self, ok: bool, report: &mut Reporter) -> Result<(), Reason> {
		let c = self.current.take().ok_or(Reason::Protocol)?;
		let e = c.entry;
		if !ok {
			// It comes again as a new entry, or was given up.
			report.status.bytes = report.status.bytes.saturating_sub(c.at);
			return Ok(());
		}
		if c.at != e.size || c.in_block != 0 {
			return Err(Reason::Protocol);
		}
		let part = self.temp(&e);
		let flushed = e.size >= FLUSH_FILE;
		if e.mtime > 0 {
			let t = UNIX_EPOCH
				.checked_add(Duration::from_millis(e.mtime as u64))
				.unwrap_or_else(SystemTime::now);
			// Some file systems cannot; the copy is whole all the same.
			let _ = c.file.set_modified(t);
		}
		#[cfg(unix)]
		if e.exec || self.config.file_mode.is_some() {
			use std::os::unix::fs::PermissionsExt;
			if let Ok(m) = c.file.metadata() {
				let mode = m.permissions().mode() & 0o777;
				// Whoever may read it may run it, as `chmod +x` does.
				let mode = self
					.config
					.file_mode
					.unwrap_or(mode | ((mode & 0o444) >> 2));
				// By name: a PS5 has been seen to take `chmod`, but nobody tried `fchmod` there.
				let mode = std::fs::Permissions::from_mode(mode & 0o777);
				let _ = std::fs::set_permissions(&part, mode);
			}
		}
		if flushed {
			c.file.sync_data().map_err(|e| disk(&e))?;
		}
		drop(c.file);

		let names = paths::split(&e.path).ok_or(Reason::Protocol)?;
		let (parents, last) = (&names[..names.len() - 1], names[names.len() - 1]);
		let parent = self.dir(parents, report)?;
		let plain = paths::local_name(last, self.rules);
		// The source changed after this transfer had saved it once: replace our own copy.
		let ours = self
			.journal
			.saved
			.contains_key(&store::path_hash(&e.path))
			.then(|| self.saved_at(&e, &names))
			.flatten();
		let folder = self.at(&parent);
		let ours = ours.filter(|p| {
			p.parent() == Some(&folder) && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
		});
		let refused = std::cell::Cell::new(false);
		let rename = |to: &Path| {
			patient(|| std::fs::rename(&part, to)).inspect_err(|e| refused.set(one_file(e)))
		};
		let here = match ours {
			Some(p) => {
				let r = rename(&p);
				self.one_file = refused.get();
				r.map_err(|e| disk(&e))?;
				self.journal
					.add_file(&e, None, flushed)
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
				self.one_file = refused.get();
				let here = here?;
				let expected = if parent.is_empty() {
					plain
				} else {
					format!("{parent}/{plain}")
				};
				self.journal
					.add_file(&e, (here != expected).then_some(&here[..]), flushed)
					.map_err(|e| disk(&e))?;
				self.at(&here)
			}
		};
		if names.len() == 1 {
			report.status.saved_as.get_or_insert(here);
		}
		report.status.files += 1;
		Ok(())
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
		let mut config = Config::new(dir.join("state"));
		let target = dir.join("target");
		config.accept = Arc::new(move |_| Ok(target.clone()));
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
		let inc = Incoming {
			peer: "aa".into(),
			id: id.into(),
			name: "x".into(),
			dest: String::new(),
			folder: true,
			into: None,
		};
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
		let mut v = vec![c(Control::Entry(e)), c(Control::Begin { from: 0 })];
		for b in data.chunks(BLOCK as usize) {
			v.extend(
				b.chunks(super::super::wire::PIECE)
					.map(|p| Record::Data(p.to_vec())),
			);
			v.push(Record::Check(Sha256::digest(b).into()));
		}
		v.push(c(Control::End { ok: true }));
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
		assert_eq!(s.saved_as, Some(t.join("Game (1)")));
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
		r.push(c(Control::Begin { from: BLOCK }));
		let (end, got, _) = feed(&d, &store::new_id(), r, |_| {});
		assert_eq!(end, End::Stopped(Reason::Protocol));
		assert!(
			matches!(got[2], Control::Want { from: 0, .. }),
			"another transfer knows nothing: {got:?}"
		);

		let mut r = head();
		r.push(c(Control::Begin { from: 2 * BLOCK }));
		// 64 pieces and a checksum per block.
		r.extend(file("g/big", &big).into_iter().skip(2 + 2 * 65));
		r.push(done());
		let (end, got, s) = feed(&d, &id, r, |_| {});
		assert_eq!(end, End::Done);
		assert_eq!(got[1], Control::Skip { problem: None });
		let sum = store::hex(&Sha256::digest(&big[BLOCK as usize..2 * BLOCK as usize]));
		assert_eq!(
			got[2],
			Control::Want {
				from: 2 * BLOCK,
				tail: sum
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
		let b = c(Control::Begin { from: 0 });
		for (what, recs) in [
			(
				"more data than announced",
				vec![e(1), b.clone(), Record::Data(vec![0; 2])],
			),
			("data for nothing", vec![Record::Data(vec![0; 2])]),
			(
				"less data than announced",
				vec![e(9), b.clone(), c(Control::End { ok: true })],
			),
			(
				"a start never offered",
				vec![e(9), c(Control::Begin { from: 5 })],
			),
			("an absurd size", vec![e(u64::MAX)]),
			(
				"no checksum",
				vec![
					e(1),
					b.clone(),
					Record::Data(vec![0]),
					c(Control::End { ok: true }),
				],
			),
			("done too early", vec![e(1), done()]),
			("receiver talk", vec![c(Control::Accept {})]),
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
		let full = |c: &mut Config| {
			c.before_write = Some(Arc::new(|_| Err(ErrorKind::StorageFull.into())))
		};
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
			(End::Done, &Control::Skip { problem: None })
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
