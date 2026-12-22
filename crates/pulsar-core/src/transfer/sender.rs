//! The side that reads. Runs on its own thread.
//!
//! The tree is walked while the copy runs: entries go ahead of the data by a bounded number, the
//! receiver answers each with "want it" (from where) or "have it", and the wanted files follow in
//! order. So nothing is scanned or hashed up front, tens of thousands of small files need no round
//! trip each, and going on after a break costs one entry per file that is there already. A second
//! thread counts the tree for the progress display.

use std::collections::{HashSet, VecDeque};
use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::store::hex;
use super::wire::{Control, Entry, Problem, Record, BLOCK, PIECE};
use super::work::{Claim, End, Port, Reporter};
use super::{paths, Config, Reason, Source, State};

/// Files announced ahead of the one being sent.
const AHEAD: usize = 512;
/// A file that changed while it was read is sent again so often.
const TRIES: u32 = 3;

/// The name a source gets on the other side.
pub fn name_of(s: &Source) -> String {
	match &s.name {
		Some(n) => n.clone(),
		// `..`, a drive: named after what they are.
		None => s.path.file_name().map(wire_name).unwrap_or_else(|| {
			let full = std::fs::canonicalize(&s.path).unwrap_or_else(|_| s.path.clone());
			full.file_name()
				.map(wire_name)
				.unwrap_or_else(|| "Files".into())
		}),
	}
}

/// A file name as UTF-8. One that is not gets a checksum, so two of them stay apart.
fn wire_name(n: &std::ffi::OsStr) -> String {
	match n.to_str() {
		Some(s) => s.into(),
		None => format!(
			"{}~{:08x}",
			n.to_string_lossy(),
			paths::hash(&[n.as_encoded_bytes()]) as u32
		),
	}
}

struct Found {
	entry: Entry,
	path: PathBuf,
	tries: u32,
}

enum Step {
	Item(Found),
	Problem(Problem),
}

/// Walks the sources in a fixed order, one folder listing in memory per level.
struct Walk {
	sources: std::vec::IntoIter<(Source, String)>,
	filter: Option<super::Filter>,
	/// Names still to visit, per level: (path, path over there).
	levels: Vec<std::vec::IntoIter<(PathBuf, String)>>,
	links: u64,
	/// A folder whose listing broke off: told after the folder itself.
	cut: Option<Problem>,
}

impl Walk {
	fn new(sources: Vec<Source>) -> Self {
		// Two sources with one name: the second gets a number.
		let mut taken = HashSet::new();
		let named: Vec<_> = sources
			.into_iter()
			.map(|s| {
				let name = name_of(&s).replace(['/', '\0'], "_");
				let mut unique = name.clone();
				let mut n = 1;
				while !taken.insert(unique.clone()) {
					unique = paths::numbered(&name, n, s.path.is_dir());
					n += 1;
				}
				(s, unique)
			})
			.collect();
		Self {
			sources: named.into_iter(),
			filter: None,
			levels: Vec::new(),
			links: 0,
			cut: None,
		}
	}

	fn next(&mut self) -> Option<Step> {
		if let Some(p) = self.cut.take() {
			return Some(Step::Problem(p));
		}
		loop {
			let (path, rel, top) = match self.levels.last_mut() {
				Some(l) => match l.next() {
					Some((p, r)) => (p, r, false),
					None => {
						self.levels.pop();
						continue;
					}
				},
				None => {
					let (s, name) = self.sources.next()?;
					self.filter = s.filter;
					(s.path, name, true)
				}
			};
			if self.filter.as_ref().is_some_and(|keep| !keep(&path)) {
				continue;
			}
			// What the user picked may be a link; below it links are left out: they can lead
			// anywhere, also round in circles.
			let meta = if top {
				std::fs::metadata(&path)
			} else {
				std::fs::symlink_metadata(&path)
			};
			let problem = |reason| {
				Some(Step::Problem(Problem {
					path: rel.clone(),
					reason,
				}))
			};
			let Ok(meta) = meta else {
				return problem(Reason::Unreadable);
			};
			if meta.is_dir() {
				let Ok(list) = std::fs::read_dir(&path) else {
					return problem(Reason::Unreadable);
				};
				let mut names = Vec::new();
				for e in list {
					match e {
						Ok(e) => names.push(e.file_name()),
						Err(_) => {
							self.cut = Some(Problem {
								path: rel.clone(),
								reason: Reason::Unreadable,
							});
							break;
						}
					}
				}
				names.sort();
				let below = names
					.into_iter()
					.map(|n| (path.join(&n), format!("{rel}/{}", wire_name(&n))));
				self.levels.push(below.collect::<Vec<_>>().into_iter());
				let entry = Entry {
					path: rel,
					dir: true,
					..Entry::default()
				};
				return Some(Step::Item(Found {
					entry,
					path,
					tries: 0,
				}));
			}
			if meta.is_file() {
				return Some(Step::Item(Found {
					entry: describe(rel, &meta),
					path,
					tries: 0,
				}));
			}
			// A link, or a device, pipe or socket.
			self.links += meta.is_symlink() as u64;
		}
	}
}

fn describe(path: String, m: &Metadata) -> Entry {
	#[cfg(unix)]
	let exec = std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o100 != 0;
	#[cfg(not(unix))]
	let exec = false;
	Entry {
		path,
		dir: false,
		size: m.len(),
		mtime: mtime(m),
		exec,
	}
}

fn mtime(m: &Metadata) -> i64 {
	let since = m
		.modified()
		.ok()
		.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
	since.map_or(0, |d| d.as_millis() as i64)
}

/// Never wait on a pipe that took the place of a file.
fn open(path: &Path) -> std::io::Result<(File, Metadata)> {
	let mut o = File::options();
	o.read(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NONBLOCK);
	let f = o.open(path)?;
	let m = f.metadata()?;
	if !m.is_file() {
		return Err(std::io::ErrorKind::InvalidInput.into());
	}
	Ok((f, m))
}

/// The size of it all, counted next to the copy.
#[derive(Default)]
struct Count {
	files: AtomicU64,
	bytes: AtomicU64,
	done: AtomicBool,
	stop: AtomicBool,
}

/// Ends the counting thread with the transfer.
struct Counting(Arc<Count>);

impl Counting {
	fn start(sources: Vec<Source>) -> Self {
		let c = Arc::new(Count::default());
		let count = c.clone();
		let _ = std::thread::Builder::new()
			.name("xfer-count".into())
			.spawn(move || {
				let mut walk = Walk::new(sources);
				while let Some(step) = walk.next() {
					if count.stop.load(SeqCst) {
						return;
					}
					if let Step::Item(Found {
						entry: Entry {
							dir: false, size, ..
						},
						..
					}) = step
					{
						count.files.fetch_add(1, SeqCst);
						count.bytes.fetch_add(size, SeqCst);
					}
				}
				count.done.store(true, SeqCst);
			});
		Self(c)
	}
}

impl Drop for Counting {
	fn drop(&mut self) {
		self.0.stop.store(true, SeqCst);
	}
}

pub struct Outgoing {
	pub peer: String,
	pub id: String,
	pub name: String,
	pub dest: String,
	pub sources: Vec<Source>,
	/// It ran before, so its source was there once.
	pub begun: bool,
}

pub fn run(mut port: Port, out: Outgoing, config: Config) -> End {
	let dir = config.state_dir.clone();
	let mut report = Reporter::new(config, &out.id, &out.peer, true, &out.name);
	// Held until the last report: the worker that takes over reports after it.
	let claim = Claim::take(&dir, &out.peer, &out.id, true, &port.stop);
	let r = match &claim {
		Ok(_) => send(&mut port, out, &mut report),
		Err(why) => Err(*why),
	};
	let r = r.map_err(|why| if port.stop.on() { port.stop.why() } else { why });
	report.finish(r)
}

struct Reader<'a> {
	port: &'a mut Port,
	report: &'a mut Reporter,
	walk: Walk,
	walked: bool,
	/// Announced, not answered yet.
	asked: VecDeque<Found>,
	/// To send: from where, and the checksum of the block before.
	wanted: VecDeque<(Found, u64, String)>,
	/// Changed while they were read: announced again.
	again: Vec<Found>,
	count: Counting,
	told_total: (u64, bool),
	/// What the user picked, as far as it was there at the start.
	roots: Vec<PathBuf>,
	complete: bool,
}

fn send(port: &mut Port, out: Outgoing, report: &mut Reporter) -> Result<(), Reason> {
	if out
		.sources
		.iter()
		.all(|s| std::fs::metadata(&s.path).is_err())
	{
		// A disk that is not plugged in just now must not end a copy that is half done.
		return Err(if out.begun {
			Reason::Unreadable
		} else {
			Reason::NotFound
		});
	}
	let folder = out.sources.len() > 1 || out.sources[0].path.is_dir();
	port.control(Control::Offer {
		id: out.id,
		name: out.name,
		dest: out.dest,
		folder,
	})?;
	loop {
		match port.next(Duration::from_secs(1))? {
			Some(Record::Control(Control::Accept {})) => break,
			Some(_) => return Err(Reason::Protocol),
			None => {}
		}
	}
	report.set(State::Running);
	let count = Counting::start(out.sources.clone());
	let there = |p: &PathBuf| std::fs::metadata(p).is_ok();
	let roots = out.sources.iter().map(|s| s.path.clone()).filter(there);
	let roots = roots.collect();
	let mut r = Reader {
		port,
		report,
		walk: Walk::new(out.sources),
		walked: false,
		asked: VecDeque::new(),
		wanted: VecDeque::new(),
		again: Vec::new(),
		count,
		told_total: (0, false),
		roots,
		complete: false,
	};
	r.work()
}

impl Reader<'_> {
	fn work(&mut self) -> Result<(), Reason> {
		loop {
			self.totals()?;
			while self.asked.len() + self.wanted.len() < AHEAD && self.announce()? {}
			self.answers(Duration::ZERO)?;
			if let Some((f, from, tail)) = self.wanted.pop_front() {
				self.file(f, from, &tail)?;
			} else if !self.asked.is_empty() {
				self.answers(Duration::from_millis(250))?;
			} else if self.walked && self.again.is_empty() {
				break;
			}
		}
		self.report.status.current.clear();
		self.report.status.links = self.walk.links;
		self.port.control(Control::Finish {
			links: self.walk.links,
		})?;
		while !self.complete {
			self.totals()?;
			self.answers(Duration::from_millis(250))?;
		}
		Ok(())
	}

	/// Announce the next entry; `false`: none is left.
	fn announce(&mut self) -> Result<bool, Reason> {
		let step = match self.again.pop() {
			Some(f) => Step::Item(f),
			None if self.walked => return Ok(false),
			None => match self.walk.next() {
				Some(s) => s,
				None => {
					self.walked = true;
					return Ok(false);
				}
			},
		};
		match step {
			Step::Item(f) => {
				self.port.control(Control::Entry(f.entry.clone()))?;
				if !f.entry.dir {
					self.asked.push_back(f);
				}
			}
			Step::Problem(p) => self.problem(p.path, p.reason)?,
		}
		Ok(true)
	}

	fn problem(&mut self, path: String, reason: Reason) -> Result<(), Reason> {
		// Not this file but the disk it is on went away: stand still, or all the rest would be left
		// out one by one and the copy end as done.
		if reason == Reason::Unreadable && self.roots.iter().any(|r| std::fs::metadata(r).is_err())
		{
			return Err(reason);
		}
		let p = Problem { path, reason };
		self.report.problem(p.clone());
		self.port.control(Control::Problem(p))
	}

	fn totals(&mut self) -> Result<(), Reason> {
		let c = &self.count.0;
		let done = c.done.load(SeqCst);
		let (files, bytes) = (c.files.load(SeqCst), c.bytes.load(SeqCst));
		// While counting: now and then, so a copy that will not fit is refused early.
		if self.told_total.1 || (!done && bytes < self.told_total.0 + (1 << 30)) {
			return Ok(());
		}
		self.told_total = (bytes, done);
		if done {
			(
				self.report.status.files_total,
				self.report.status.bytes_total,
			) = (Some(files), Some(bytes));
		}
		self.port.control(Control::Totals { files, bytes, done })
	}

	/// Take in what the receiver said; waits up to `wait` for the first of it.
	fn answers(&mut self, mut wait: Duration) -> Result<(), Reason> {
		while let Some(rec) = self.port.next(wait)? {
			wait = Duration::ZERO;
			let Record::Control(c) = rec else {
				return Err(Reason::Protocol);
			};
			match c {
				Control::Want { from, tail } => {
					let f = self.asked.pop_front().ok_or(Reason::Protocol)?;
					if from > f.entry.size || from % BLOCK != 0 {
						return Err(Reason::Protocol);
					}
					self.wanted.push_back((f, from, tail));
				}
				Control::Skip { problem } => {
					let f = self.asked.pop_front().ok_or(Reason::Protocol)?;
					if let Some(reason) = problem {
						self.report.problem(Problem {
							path: f.entry.path,
							reason,
						});
					}
				}
				Control::Progress { files, bytes } => {
					(self.report.status.files, self.report.status.bytes) = (files, bytes);
					self.report.tick();
				}
				Control::Complete {
					files,
					bytes,
					problems,
					problem_count,
				} => {
					(self.report.status.files, self.report.status.bytes) = (files, bytes);
					// They know ours; what is new to us happened over there.
					for p in problems {
						if !self.report.status.problems.contains(&p) {
							self.report.problem(p);
						}
					}
					self.report.status.problem_count =
						self.report.status.problem_count.max(problem_count);
					self.complete = true;
				}
				_ => return Err(Reason::Protocol),
			}
		}
		Ok(())
	}

	fn file(&mut self, mut f: Found, from: u64, tail: &str) -> Result<(), Reason> {
		self.report.status.current.clone_from(&f.entry.path);
		// `Err(())`: it could not be read. The receiver takes the announced size or an end.
		let ok = match open(&f.path) {
			Ok((file, m)) if same(&f.entry, &m) => self.data(file, &f.entry, from, tail)?,
			Ok(_) => {
				self.port.control(Control::Begin { from: 0 })?;
				None
			}
			Err(_) => {
				self.port.control(Control::Begin { from: 0 })?;
				self.port.control(Control::End { ok: false })?;
				return self.problem(f.entry.path, Reason::Unreadable);
			}
		};
		self.port.control(Control::End {
			ok: ok == Some(true),
		})?;
		match ok {
			Some(true) => return Ok(()),
			Some(false) => return self.problem(f.entry.path, Reason::Unreadable),
			None => {}
		}
		// It changed. Announce it again as it is now, a few times.
		f.tries += 1;
		match std::fs::metadata(&f.path) {
			Ok(m) if m.is_file() && f.tries < TRIES => {
				f.entry = describe(std::mem::take(&mut f.entry.path), &m);
				self.again.push(f);
				Ok(())
			}
			Ok(_) => self.problem(f.entry.path, Reason::Changed),
			Err(_) => self.problem(f.entry.path, Reason::Unreadable),
		}
	}

	/// Send the bytes. `Some(true)`: all of them; `Some(false)`: a read failed; `None`: the file
	/// is not what was announced any more.
	fn data(
		&mut self,
		mut file: File,
		e: &Entry,
		from: u64,
		tail: &str,
	) -> Result<Option<bool>, Reason> {
		let mut buf = vec![0u8; PIECE];
		let mut from = from;
		if from > 0 {
			// Is what they have really the start of this file? The block before tells.
			let mut h = Sha256::new();
			let r = file
				.seek(SeekFrom::Start(from - BLOCK))
				.and_then(|_| std::io::copy(&mut (&mut file).take(BLOCK), &mut Hasher(&mut h)));
			if r.is_err() || hex(&h.finalize()) != tail {
				from = 0;
				if file.seek(SeekFrom::Start(0)).is_err() {
					self.port.control(Control::Begin { from: 0 })?;
					return Ok(Some(false));
				}
			}
		}
		self.port.control(Control::Begin { from })?;
		let mut at = from;
		while at < e.size {
			let end = (at / BLOCK + 1) * BLOCK;
			let end = end.min(e.size);
			let mut block = Sha256::new();
			while at < end {
				let n = ((end - at) as usize).min(PIECE);
				match file.read(&mut buf[..n]) {
					Ok(0) => return Ok(None),
					Ok(n) => {
						block.update(&buf[..n]);
						at += n as u64;
						self.port.send(Record::Data(buf[..n].to_vec()))?;
					}
					Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
					Err(_) => return Ok(Some(false)),
				}
			}
			self.port.send(Record::Check(block.finalize().into()))?;
			self.totals()?;
			self.answers(Duration::ZERO)?;
		}
		let unchanged = file.metadata().is_ok_and(|m| same(e, &m));
		Ok(unchanged.then_some(true))
	}
}

fn same(e: &Entry, m: &Metadata) -> bool {
	m.len() == e.size && mtime(m) == e.mtime
}

struct Hasher<'a>(&'a mut Sha256);

impl std::io::Write for Hasher<'_> {
	fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
		self.0.update(b);
		Ok(b.len())
	}
	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::super::work::test_dir;
	use super::*;

	fn walk(sources: Vec<Source>) -> (Vec<String>, u64) {
		let mut w = Walk::new(sources);
		let mut out = Vec::new();
		while let Some(s) = w.next() {
			out.push(match s {
				Step::Item(f) if f.entry.dir => format!("{}/", f.entry.path),
				Step::Item(f) => f.entry.path,
				Step::Problem(p) => format!("!{}", p.path),
			});
		}
		(out, w.links)
	}

	#[test]
	fn the_walk_is_ordered_whole_and_filtered() {
		let d = test_dir("tx-walk");
		std::fs::create_dir_all(d.join("Game/b/empty")).unwrap();
		std::fs::create_dir_all(d.join("Game/private")).unwrap();
		for f in ["Game/z", "Game/b/2", "Game/b/1", "Game/private/key", "z"] {
			std::fs::write(d.join(f), b"x").unwrap();
		}
		let private = d.join("Game/private");
		let game = Source::path(d.join("Game")).filter(move |p| !p.starts_with(&private));
		let (got, links) = walk(vec![
			game,
			Source::path(d.join("z")),
			Source::path(d.join("Game/z")),
			Source::path(d.join("gone")),
		]);
		assert_eq!(
			got,
			[
				"Game/",
				"Game/b/",
				"Game/b/1",
				"Game/b/2",
				"Game/b/empty/",
				"Game/z",
				"z",
				"z (1)",
				"!gone"
			]
		);
		assert_eq!(links, 0);
	}

	#[cfg(unix)]
	#[test]
	fn links_and_odd_names() {
		use std::os::unix::ffi::OsStrExt;
		let d = test_dir("tx-links");
		std::fs::create_dir_all(d.join("g")).unwrap();
		std::os::unix::fs::symlink("/etc", d.join("g/etc")).unwrap();
		std::os::unix::fs::symlink("..", d.join("g/loop")).unwrap();
		for n in [&b"\xff.x"[..], b"\xfe.x"] {
			std::fs::write(d.join("g").join(std::ffi::OsStr::from_bytes(n)), b"x").unwrap();
		}
		let (got, links) = walk(vec![Source::path(d.join("g"))]);
		assert_eq!((got.len(), links), (3, 2));
		assert_ne!(got[1], got[2], "names that are not UTF-8 stay apart");
	}
}
