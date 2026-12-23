//! What a transfer needs to go on after a dropped connection or a restart, in a private folder of
//! the app.
//!
//! - `job-<id>.json`: something this device started (a send, or a fetch), kept until it is over;
//!   `job-<id>.at`: how far a send was.
//! - `in-<key>.log`: a journal of what an incoming transfer has saved. The key is a hash of the
//!   sender's public key AND the transfer id, so an id another device learned opens nothing.
//! - `left-<key>-<folder>.json`: the folder of partial files that could not be deleted, because
//!   their drive was not there.
//!
//! The journal says what was written, which is not what is on the disk: a power cut or a drive that
//! is pulled out loses what was written last, and the app may never hear of it. So whenever a
//! transfer goes on, the end of its partial file is read back, and so are small files that were not
//! flushed. See [`Record::load`].

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::existing::mtime;
use super::source::{Origin, Source};
use super::wire::{Entry, BLOCK};
use super::work::Asked;
use super::{Config, Existing, Question, Reason, State, Status, Target};

/// Finished incoming transfers are remembered this long: the sender may not have heard.
const ENDED_KEPT: Duration = Duration::from_secs(7 * 24 * 3600);
/// Systems write file data to the disk within about 40 s by themselves; slow drives lag behind.
const FLUSHED_AFTER: u64 = 120;
/// So many flushed blocks at the end of a partial file are read back too: drives lie about flushes.
const TAIL: usize = 8;

/// Tells this run of the app from an earlier one.
static RUN: LazyLock<u64> = LazyLock::new(rand::random);

pub fn hex(b: &[u8]) -> String {
	b.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<[u8; 32]> {
	let mut out = [0; 32];
	(s.len() == 64 && s.is_ascii()).then_some(())?;
	for (i, b) in out.iter_mut().enumerate() {
		*b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
	}
	Some(out)
}

/// Ids are ours to make and the peer's to repeat: 32 hex digits, nothing else.
pub fn valid_id(id: &str) -> bool {
	id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn new_id() -> String {
	format!("{:032x}", rand::random::<u128>())
}

fn now() -> u64 {
	SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.map_or(0, |d| d.as_secs())
}

/// Create the folder, for this user only.
pub fn open_dir(dir: &Path) -> std::io::Result<()> {
	std::fs::create_dir_all(dir)?;
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
	}
	Ok(())
}

/// Write a file so that it is the old one or the new one.
fn replace(file: &Path, data: &[u8]) -> std::io::Result<()> {
	let tmp = file.with_extension("tmp");
	std::fs::write(&tmp, data)?;
	std::fs::rename(&tmp, file)
}

/// A [`Source`] as a job keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
	/// Empty when it is not a path.
	pub path: PathBuf,
	/// The name over there.
	pub name: Option<String>,
	#[serde(default)]
	pub key: Option<String>,
	/// Only the app can make it again: the path alone would send what a filter hides, say.
	#[serde(default)]
	pub bound: bool,
}

impl Kept {
	pub fn new(s: &Source) -> Self {
		Self {
			path: match &s.origin {
				Origin::Path(p) => std::path::absolute(p).unwrap_or_else(|_| p.clone()),
				Origin::Tree(_) => PathBuf::new(),
			},
			name: s.name.clone(),
			key: s.key.clone(),
			bound: s.bound(),
		}
	}

	/// Nobody can make it again.
	fn lost(&self) -> bool {
		self.key.is_none() && (self.bound || is_descriptor(&self.path))
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
	Send {
		sources: Vec<Kept>,
		dest: String,
	},
	Fetch {
		path: String,
		into: PathBuf,
		#[serde(default)]
		folder: bool,
	},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
	pub id: String,
	/// The peer it is for, hex.
	pub peer: String,
	pub name: String,
	pub what: What,
	#[serde(default)]
	pub paused: bool,
	/// Why it stands still, when `paused`.
	#[serde(default)]
	pub why: Option<Reason>,
	/// Given up; the peer has not been told yet.
	#[serde(default)]
	pub dropped: bool,
	/// It ran before: the peer knows this protocol, and the source was there.
	#[serde(default)]
	pub begun: bool,
	/// What to do about a folder that exists at the target.
	#[serde(default)]
	pub existing: Existing,
	/// It waits for an answer about these folders.
	#[serde(default)]
	pub asked: Vec<String>,
	/// Bytes the relay has carried for it since the user last said "go".
	#[serde(default)]
	pub relayed: u64,
	pub at: u64,
}

/// What this run of the app was given to send, for sessions to come: (state folder, id).
type Live = HashMap<(PathBuf, String), Vec<Source>>;
static LIVE: LazyLock<Mutex<Live>> = LazyLock::new(Mutex::default);
/// Changing a job is reading it and writing it.
static JOBS: Mutex<()> = Mutex::new(());

/// Transfers the user has given up in this run of the app. Their jobs may still be there: the
/// engine gets to it a little later.
static GIVEN_UP: LazyLock<Mutex<HashSet<(PathBuf, String)>>> = LazyLock::new(Mutex::default);

pub fn give_up(dir: &Path, id: &str) {
	GIVEN_UP.lock().unwrap().insert((dir.into(), id.into()));
}

pub fn given_up(dir: &Path, id: &str) -> bool {
	GIVEN_UP.lock().unwrap().contains(&(dir.into(), id.into()))
}

/// Remember what a job sends for as long as the app runs.
pub fn keep(dir: &Path, id: &str, sources: Vec<Source>) {
	// (The number of an open file may be another file by then.)
	if !sources.iter().any(Source::descriptor) {
		let mut g = LIVE.lock().unwrap();
		g.insert((dir.into(), id.into()), sources);
	}
}

fn live(dir: &Path, id: &str) -> Option<Vec<Source>> {
	let key = (dir.to_path_buf(), id.to_string());
	LIVE.lock().unwrap().get(&key).cloned()
}

/// What a job sends. Asks the app for what it only had in an earlier run.
pub fn sources(job: &Job, config: &Config) -> Result<Vec<Source>, Reason> {
	let What::Send { sources, .. } = &job.what else {
		return Ok(Vec::new());
	};
	if let Some(s) = live(&config.state_dir, &job.id) {
		return Ok(s);
	}
	let one = |k: &Kept| {
		let mut s = match &k.key {
			_ if !k.bound => Source::path(&k.path),
			Some(key) => (config.restore)(key).ok_or(Reason::SourceLost)?,
			None => return Err(Reason::SourceLost),
		};
		if let Some(n) = &k.name {
			s.name = Some(n.clone());
		}
		Ok(s)
	};
	sources.iter().map(one).collect()
}

/// A transfer ended (`None`: it is complete). Its job goes, and `true` is returned, unless it can go on:
/// by itself after a lost connection, else when the user says so.
pub fn settle(dir: &Path, peer: &str, id: &str, why: Option<Reason>) -> bool {
	if !Job::load(dir, id).is_some_and(|j| j.peer == peer) {
		return false;
	}
	match why.filter(|w| w.resumable()) {
		// Given up here: the peer may not have heard it when this session ends, so the job stays until it has.
		None if why == Some(Reason::Cancelled) && given_up(dir, id) => {
			Job::update(dir, peer, id, |j| j.dropped = true);
			return true;
		}
		None => {
			Job::remove(dir, id);
			return true;
		}
		Some(Reason::Disconnected) => {}
		// Something has to change first.
		why => {
			Job::update(dir, peer, id, |j| (j.paused, j.why) = (true, why));
		}
	}
	false
}

/// Its worker begins: whatever stopped the one before is over.
pub fn runs(dir: &Path, peer: &str, id: &str) {
	if Job::load(dir, id).is_some_and(|j| j.paused) {
		Job::update(dir, peer, id, |j| (j.paused, j.why) = (false, None));
	}
}

/// Kept until the answer comes, also over a restart.
pub fn wait_for_answer(dir: &Path, peer: &str, id: &str, folders: &[String]) {
	Job::update(dir, peer, id, |j| {
		(j.paused, j.why, j.asked) = (true, None, folders.to_vec());
	});
}

impl Job {
	pub fn new(peer: String, name: String, what: What) -> Self {
		Self {
			id: new_id(),
			peer,
			name,
			what,
			paused: false,
			why: None,
			dropped: false,
			begun: false,
			existing: Existing::default(),
			asked: Vec::new(),
			relayed: 0,
			at: now(),
		}
	}

	fn file(dir: &Path, id: &str) -> PathBuf {
		dir.join(format!("job-{id}.json"))
	}

	pub fn save(&self, dir: &Path) {
		let _one = JOBS.lock().unwrap_or_else(|e| e.into_inner());
		self.write(dir);
	}

	fn write(&self, dir: &Path) {
		let write = || {
			open_dir(dir)?;
			replace(&Self::file(dir, &self.id), &serde_json::to_vec(self)?)
		};
		if let Err(e) = write() {
			tracing::warn!(%e, "transfer: not saved, it will not survive a restart");
		}
	}

	/// Change a stored job of this peer. `None`: there is none.
	pub fn update(dir: &Path, peer: &str, id: &str, f: impl FnOnce(&mut Self)) -> Option<Self> {
		let _one = JOBS.lock().unwrap_or_else(|e| e.into_inner());
		let mut job = Self::load(dir, id).filter(|j| j.peer == peer)?;
		f(&mut job);
		job.write(dir);
		Some(job)
	}

	pub fn remove(dir: &Path, id: &str) {
		let _one = JOBS.lock().unwrap_or_else(|e| e.into_inner());
		LIVE.lock().unwrap().remove(&(dir.into(), id.into()));
		let _ = std::fs::remove_file(Self::file(dir, id));
		let _ = std::fs::remove_file(Self::file(dir, id).with_extension("at"));
	}

	pub fn load(dir: &Path, id: &str) -> Option<Self> {
		serde_json::from_slice(&std::fs::read(Self::file(dir, id)).ok()?).ok()
	}

	/// The jobs for one peer, oldest first.
	pub fn all(dir: &Path, peer: Option<&str>) -> Vec<Self> {
		let mut v: Vec<Job> = names(dir)
			.filter_map(|n| Self::load(dir, n.strip_prefix("job-")?.strip_suffix(".json")?))
			.filter(|j| valid_id(&j.id) && peer.is_none_or(|p| p == j.peer))
			.collect();
		v.sort_by(|a, b| (a.at, &a.id).cmp(&(b.at, &b.id)));
		v
	}

	/// What it sends is gone with the run of the app that had it.
	pub fn lost(&self, dir: &Path) -> bool {
		match &self.what {
			What::Send { sources, .. } => {
				sources.iter().any(Kept::lost) && live(dir, &self.id).is_none()
			}
			What::Fetch { .. } => false,
		}
	}
}

/// How far a send was. (Of what comes in, the journal says it.)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
	pub files: u64,
	pub bytes: u64,
	pub files_total: Option<u64>,
	pub bytes_total: Option<u64>,
}

impl Progress {
	fn file(dir: &Path, id: &str) -> PathBuf {
		Job::file(dir, id).with_extension("at")
	}

	pub fn load(dir: &Path, id: &str) -> Self {
		let read = || serde_json::from_slice(&std::fs::read(Self::file(dir, id)).ok()?).ok();
		read().unwrap_or_default()
	}

	/// Only for a job that is stored. What went before counts: a copy that has just gone on has
	/// not come past it yet.
	pub fn save(dir: &Path, s: &Status) {
		let _one = JOBS.lock().unwrap_or_else(|e| e.into_inner());
		if !Job::file(dir, &s.id).exists() {
			return;
		}
		let old = Self::load(dir, &s.id);
		let new = Self {
			files: s.files.max(old.files),
			bytes: s.bytes.max(old.bytes),
			files_total: s.files_total.or(old.files_total),
			bytes_total: s.bytes_total.or(old.bytes_total),
		};
		if new != old {
			let _ = serde_json::to_vec(&new).map(|d| replace(&Self::file(dir, &s.id), &d));
		}
	}
}

fn names(dir: &Path) -> impl Iterator<Item = String> {
	std::fs::read_dir(dir)
		.into_iter()
		.flatten()
		.flatten()
		.filter_map(|e| e.file_name().into_string().ok())
}

/// One line of the journal. Short names: a game folder has tens of thousands of lines.
#[derive(Clone, Debug, Serialize, Deserialize)]
enum Line {
	#[serde(rename = "head")]
	Head(Head),
	/// The app opened the journal (see [`RUN`]).
	#[serde(rename = "run")]
	Run(u64),
	/// The time (s), now and then.
	#[serde(rename = "t")]
	Time(u64),
	/// Folder: path as sent, path here.
	#[serde(rename = "d")]
	Dir(String, String),
	/// File: hash of its path, hash of path + size + time, size, surely on the disk? If not, and it
	/// is known, its checksum.
	#[serde(rename = "f")]
	Saved(u64, u64, u64, bool, String),
	/// A file whose name here is not the one its path gives: hash of the path, path here.
	#[serde(rename = "n")]
	Named(u64, String),
	/// ... and, by the hash of its path, the time it got here and when that was (ms since 1970).
	#[serde(rename = "k")]
	Placed(u64, i64, i64),
	/// A name at the top of the transfer, here.
	#[serde(rename = "o")]
	Top(String),
	/// The partial file is this one now, empty.
	#[serde(rename = "p")]
	Part(u64),
	/// A small file was begun: from now on there may be one that is not complete.
	#[serde(rename = "q")]
	Small,
	/// It is complete up to this byte; checksum of the block that ends there.
	#[serde(rename = "b")]
	Block(u64, String),
	/// The blocks so far are surely on the disk.
	#[serde(rename = "s")]
	Synced,
	/// It was read back: only this much is there.
	#[serde(rename = "c")]
	Cut(u64),
	/// What was saved since that time and is not surely on the disk has to be read back, however
	/// often the transfer goes on before that is done.
	#[serde(rename = "u")]
	Doubt(u64),
	/// Files and bytes there are in all.
	#[serde(rename = "m")]
	Totals(u64, u64),
	/// It stopped, and why.
	#[serde(rename = "w")]
	Stop(Reason),
	#[serde(rename = "end")]
	End,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
	pub peer: String,
	pub id: String,
	pub name: String,
	#[serde(flatten)]
	pub target: Target,
	/// These folders exist there and are updated (names as sent). Anything else gets a free name.
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub update: Vec<String>,
}

/// The identity of a file as offered: another size or time is another file.
pub fn signature(e: &Entry) -> u64 {
	super::paths::hash(&[
		e.path.as_bytes(),
		&e.size.to_be_bytes(),
		&e.mtime.to_be_bytes(),
	])
}

pub fn path_hash(path: &str) -> u64 {
	super::paths::hash(&[path.as_bytes()])
}

/// The partial file as far as it is known to be good.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Part {
	/// [`signature`] of the file it is of.
	pub of: u64,
	pub upto: u64,
	/// Checksum (hex) of the last block.
	pub tail: String,
}

/// A file this transfer has saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Saved {
	/// [`signature`]; 0: ours, but matching no offered file.
	pub sig: u64,
	pub size: u64,
	/// What was written may be lost: it is there if this is its checksum.
	pub doubt: Option<[u8; 32]>,
}

/// What a journal says.
#[derive(Default)]
struct Scan {
	head: Option<Head>,
	run: u64,
	ended: bool,
	dirs: HashMap<String, String>,
	saved: HashMap<u64, Saved>,
	named: HashMap<u64, String>,
	placed: HashMap<u64, (i64, i64)>,
	top: Vec<String>,
	/// Files not surely on the disk: when they were saved, their checksum, still to be read back?
	loose: HashMap<u64, (u64, Option<[u8; 32]>, bool)>,
	/// Of the partial file: signature, blocks (end, checksum), how many of them are flushed.
	of: u64,
	blocks: Vec<(u64, String)>,
	synced: usize,
	/// Was a small file ever begun?
	small: bool,
	totals: Option<(u64, u64)>,
	/// Since the app opened it last: the last reason, and whether the target failed at any time.
	stop: Option<Reason>,
	failed: bool,
	time: u64,
}

impl Scan {
	fn read(log: &Path) -> Option<Self> {
		let mut s = Self::default();
		for line in BufReader::new(File::open(log).ok()?).split(b'\n') {
			// The last line may be torn.
			if let Some(line) = line.ok().and_then(|l| serde_json::from_slice(&l).ok()) {
				s.line(line);
			}
		}
		s.head.is_some().then_some(s)
	}

	fn line(&mut self, line: Line) {
		match line {
			Line::Head(h) => self.head = Some(h),
			Line::Run(r) => (self.run, self.stop, self.failed) = (r, None, false),
			Line::Time(t) => self.time = t,
			Line::Dir(sent, here) => {
				self.ended = false;
				self.dirs.insert(sent, here);
			}
			Line::Saved(path, sig, size, flushed, sum) => {
				let new = Saved {
					sig,
					size,
					doubt: None,
				};
				// (One that was read back is no new file.)
				self.ended &= self.saved.insert(path, new) == Some(new);
				if flushed {
					self.loose.remove(&path);
				} else {
					self.loose.insert(path, (self.time, unhex(&sum), false));
				}
				if self.of == sig {
					(self.of, self.synced) = (0, 0);
					self.blocks.clear();
				}
			}
			Line::Named(path, here) => {
				self.named.insert(path, here);
			}
			Line::Placed(path, time, at) => {
				self.placed.insert(path, (time, at));
			}
			Line::Top(here) => self.top.push(here),
			Line::Part(sig) => {
				(self.of, self.synced, self.ended) = (sig, 0, false);
				self.blocks.clear();
			}
			Line::Small => self.small = true,
			Line::Block(to, sum) => self.blocks.push((to, sum)),
			Line::Synced => self.synced = self.blocks.len(),
			Line::Cut(to) => {
				self.blocks.retain(|b| b.0 <= to);
				self.synced = self.blocks.len();
			}
			Line::Doubt(since) => {
				for l in self.loose.values_mut() {
					l.2 |= l.0 >= since;
				}
			}
			Line::Totals(files, bytes) => self.totals = Some((files, bytes)),
			Line::Stop(why) => {
				self.stop = Some(why);
				self.failed |= why.target_failed();
			}
			Line::End => self.ended = true,
		}
	}

	fn bytes(&self) -> u64 {
		let saved = self.saved.values().map(|s| s.size);
		let part = self.blocks.last().map_or(0, |b| b.0);
		saved.fold(part, u64::saturating_add)
	}
}

/// What became of a file since this transfer saved it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Since {
	/// Nobody has written to it, though a power cut may have damaged it.
	Ours,
	/// Somebody has written to it.
	Edited,
	/// Perhaps another file.
	Unknown,
}

/// Is there nothing but zeros in it? Larger files than one block are not looked at.
fn is_blank(file: &Path, m: &std::fs::Metadata) -> bool {
	if m.len() == 0 || m.len() > BLOCK {
		return m.len() == 0;
	}
	std::fs::read(file).is_ok_and(|d| d.iter().all(|b| *b == 0))
}

/// The journal of one incoming transfer, open for writing.
pub struct Record {
	pub head: Head,
	pub dirs: HashMap<String, String>,
	/// By path hash.
	pub saved: HashMap<u64, Saved>,
	pub named: HashMap<u64, String>,
	/// By path hash: the time a saved file got, and when it was put in its place.
	placed: HashMap<u64, (i64, i64)>,
	/// The names at the top, here.
	pub top: Vec<String>,
	pub part: Part,
	file: File,
	path: PathBuf,
	timed: u64,
	/// The journal has [`Line::Small`].
	small: bool,
}

fn key(peer: &str, id: &str) -> String {
	let mut h = Sha256::new();
	h.update(peer.as_bytes());
	h.update(b"/");
	h.update(id.as_bytes());
	hex(&h.finalize()[..12])
}

fn log_path(dir: &Path, key: &str) -> PathBuf {
	dir.join(format!("in-{key}.log"))
}

/// One per folder: a transfer may have been sent to another drive since.
fn left_path(dir: &Path, key: &str, folder: &Path) -> PathBuf {
	let folder = path_hash(&folder.to_string_lossy());
	dir.join(format!("left-{key}-{folder:016x}.json"))
}

/// Where the partial file of a transfer is: next to what it becomes, on the same disk.
fn part_path(root: &Path, key: &str) -> PathBuf {
	root.join(format!(".pulsar-{key}.part"))
}

impl Record {
	/// Start a journal.
	pub fn create(dir: &Path, head: Head) -> std::io::Result<Self> {
		open_dir(dir)?;
		let key = key(&head.peer, &head.id);
		let path = log_path(dir, &key);
		let file = File::options().append(true).create_new(true).open(&path)?;
		// A partial file of this name is ours again.
		let _ = std::fs::remove_file(left_path(dir, &key, &head.target.folder));
		let mut r = Self {
			head: head.clone(),
			dirs: HashMap::new(),
			saved: HashMap::new(),
			named: HashMap::new(),
			placed: HashMap::new(),
			top: Vec::new(),
			part: Part::default(),
			file,
			path,
			timed: 0,
			small: false,
		};
		r.line(&Line::Head(head))?;
		r.line(&Line::Run(*RUN))?;
		Ok(r)
	}

	/// Where the unfinished or ended transfer `id` of `peer` goes, if there is one.
	pub fn head(dir: &Path, peer: &str, id: &str) -> Option<Head> {
		let head = head_of(&log_path(dir, &key(peer, id)))?.0;
		(head.peer == peer && head.id == id).then_some(head)
	}

	/// The journal of `peer`'s transfer `id`, if there is one.
	///
	/// Its end is not taken at face value. The last blocks of the partial file are read back and
	/// compared, further back if they are bad, and it is cut where the good part ends. Small files
	/// that were not flushed get a [doubt](Saved::doubt): those of the last two minutes, or all of
	/// them when the app was restarted or the target failed.
	pub fn load(dir: &Path, peer: &str, id: &str) -> Option<Self> {
		let key = key(peer, id);
		let path = log_path(dir, &key);
		let mut s = Scan::read(&path)?;
		let head = s.head.take()?;
		if head.peer != peer || head.id != id {
			return None;
		}
		let since = if s.run != *RUN || s.stop.is_none() || s.failed {
			0
		} else {
			s.time.saturating_sub(FLUSHED_AFTER)
		};
		s.line(Line::Doubt(since));
		for (path, (_, sum, doubt)) in &s.loose {
			if let Some(f) = s.saved.get_mut(path).filter(|_| *doubt) {
				match sum {
					Some(_) => f.doubt = *sum,
					// Still ours, so its next copy replaces it.
					None => f.sig = 0,
				}
			}
		}
		let good = check_blocks(&part_path(&head.target.folder, &key), &s.blocks, s.synced);
		let lost = s.blocks.len() - good;
		if lost > 0 {
			tracing::warn!(
				lost,
				"transfer: blocks are not on the disk, they are sent again"
			);
		}
		s.blocks.truncate(good);
		let part = s
			.blocks
			.pop()
			.map(|(upto, tail)| Part {
				of: s.of,
				upto,
				tail,
			})
			.unwrap_or_default();
		let file = File::options().append(true).open(&path).ok()?;
		let mut r = Self {
			head,
			dirs: s.dirs,
			saved: s.saved,
			named: s.named,
			placed: s.placed,
			top: s.top,
			part,
			file,
			path,
			timed: 0,
			small: s.small,
		};
		// The torn line, if any, ends here.
		r.file.write_all(b"\n").ok()?;
		// Noted, or the next one would trust them: the time in the journal goes on.
		r.line(&Line::Doubt(since)).ok()?;
		if s.of != 0 {
			r.line(&Line::Cut(r.part.upto)).ok()?;
		}
		r.line(&Line::Run(*RUN)).ok()?;
		Some(r)
	}

	fn line(&mut self, l: &Line) -> std::io::Result<()> {
		let t = now();
		let mut out = Vec::new();
		if t >= self.timed + 5 {
			self.timed = t;
			out = serde_json::to_vec(&Line::Time(t))?;
			out.push(b'\n');
		}
		out.extend(serde_json::to_vec(l)?);
		out.push(b'\n');
		self.file.write_all(&out)
	}

	/// Bytes of this transfer that are on the disk already: saved files, and the partial one.
	pub fn there(&self) -> u64 {
		let saved = self.saved.values().map(|s| s.size);
		saved.fold(self.part.upto, u64::saturating_add)
	}

	/// Is a file that was saved here, and is in doubt, really what was written?
	pub fn read_back(&mut self, e: &Entry, here: &Path) -> bool {
		let path = path_hash(&e.path);
		let Some(s) = self.saved.get(&path).copied() else {
			return false;
		};
		let Some(sum) = s.doubt else {
			return s.sig != 0;
		};
		let mut open = File::options();
		// (Windows flushes only what may be written to.)
		let file = open.read(true).write(true).open(here);
		let Ok(mut f) = file.or_else(|_| File::open(here)) else {
			return false;
		};
		let flushed = to_disk(&f);
		let mut buf = Vec::new();
		let read = (&mut f).take(BLOCK + 1).read_to_end(&mut buf);
		if read.is_err() || <[u8; 32]>::from(Sha256::digest(&buf)) != sum {
			return false;
		}
		self.saved.insert(path, Saved { doubt: None, ..s });
		if flushed {
			let _ = self.line(&Line::Saved(path, s.sig, s.size, true, String::new()));
		}
		true
	}

	pub fn part_file(&self) -> PathBuf {
		let key = key(&self.head.peer, &self.head.id);
		part_path(&self.head.target.folder, &key)
	}

	/// For a file too small to go on with: it must not cost a large one its partial file.
	pub fn small_file(&self) -> PathBuf {
		self.part_file().with_extension("tmp")
	}

	pub fn add_dir(&mut self, sent: &str, here: &str) -> std::io::Result<()> {
		self.dirs.insert(sent.into(), here.into());
		self.line(&Line::Dir(sent.into(), here.into()))
	}

	/// `here` is at the top of the transfer.
	pub fn add_top(&mut self, here: &str) -> std::io::Result<()> {
		self.top.push(here.into());
		self.line(&Line::Top(here.into()))
	}

	pub fn totals(&mut self, files: u64, bytes: u64) -> std::io::Result<()> {
		self.line(&Line::Totals(files, bytes))
	}

	/// `flushed`: the file is surely on the disk. Else `sum` is its checksum, if known.
	pub fn add_file(
		&mut self,
		e: &Entry,
		renamed: Option<&str>,
		flushed: bool,
		sum: Option<&[u8; 32]>,
	) -> std::io::Result<()> {
		let (path, sig) = (path_hash(&e.path), signature(e));
		if let Some(here) = renamed {
			self.named.insert(path, here.into());
			self.line(&Line::Named(path, here.into()))?;
		}
		let size = e.size;
		let saved = Saved {
			sig,
			size,
			doubt: None,
		};
		self.saved.insert(path, saved);
		if self.part.of == sig {
			self.part = Part::default();
		}
		let sum = sum.filter(|_| !flushed).map_or(String::new(), |s| hex(s));
		self.line(&Line::Saved(path, sig, size, flushed, sum))
	}

	/// The file saved last got this time, and its place at `at` (ms since 1970).
	pub fn add_placed(&mut self, e: &Entry, time: i64, at: i64) -> std::io::Result<()> {
		let path = path_hash(&e.path);
		self.placed.insert(path, (time, at));
		self.line(&Line::Placed(path, time, at))
	}

	/// What became of the saved file that is `here` now.
	pub fn since_saved(&self, e: &Entry, here: &Path) -> Since {
		let Ok(m) = std::fs::symlink_metadata(here) else {
			return Since::Unknown;
		};
		if !m.is_file() {
			return Since::Unknown;
		}
		// Nothing in it that anybody could miss, and what a power cut leaves.
		if is_blank(here, &m) {
			return Since::Ours;
		}
		let Some((time, at)) = self.placed.get(&path_hash(&e.path)).copied() else {
			return Since::Unknown;
		};
		let now = mtime(&m);
		// (exFAT keeps 10 ms, FAT 2 s, and that may show only once the drive was away.)
		let coarse = |step: i64| now % step == 0 && now.abs_diff(time) < step as u64;
		match now {
			_ if now == time || coarse(10) || coarse(2000) => Since::Ours,
			_ if now > at => Since::Edited,
			// The time of its last write: a power cut took the one it was given.
			_ if now > at.saturating_sub(60_000) => Since::Ours,
			_ => Since::Unknown,
		}
	}

	pub fn start_part(&mut self, e: &Entry) -> std::io::Result<()> {
		self.part = Part {
			of: signature(e),
			..Part::default()
		};
		self.line(&Line::Part(self.part.of))
	}

	/// A small file is about to be made in [`small_file`](Self::small_file).
	pub fn start_small(&mut self) -> std::io::Result<()> {
		if !std::mem::replace(&mut self.small, true) {
			self.line(&Line::Small)?;
		}
		Ok(())
	}

	pub fn add_block(&mut self, upto: u64, sum: &[u8; 32]) -> std::io::Result<()> {
		(self.part.upto, self.part.tail) = (upto, hex(sum));
		self.line(&Line::Block(upto, self.part.tail.clone()))
	}

	/// The partial file is no good.
	pub fn drop_part(&mut self) -> std::io::Result<()> {
		self.part = Part::default();
		self.line(&Line::Part(0))
	}

	pub fn synced(&mut self) -> std::io::Result<()> {
		self.line(&Line::Synced)
	}

	/// It stands still.
	pub fn stopped(&mut self, why: Reason) {
		let _ = self.line(&Line::Stop(why));
	}

	pub fn end(&mut self) {
		let _ = self.line(&Line::End);
		let _ = std::fs::remove_file(self.part_file());
		let _ = std::fs::remove_file(self.small_file());
	}

	/// Forget it, the partial file included. What is complete stays.
	pub fn discard(self) {
		drop(self.file);
		delete_log(&self.path);
	}
}

/// Flush, and let go of what the system keeps in memory: what is read next comes from the disk.
fn to_disk(f: &File) -> bool {
	let flushed = f.sync_data().is_ok();
	#[cfg(any(target_os = "linux", target_os = "android"))]
	{
		use std::os::fd::AsRawFd;
		// SAFETY: an open file; it is only advice.
		unsafe { libc::posix_fadvise(f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
	}
	flushed
}

/// How many of the blocks are good. The ones that are not flushed and the last [`TAIL`] flushed ones
/// are read, and more as long as the first one read is bad.
fn check_blocks(file: &Path, blocks: &[(u64, String)], synced: usize) -> usize {
	if blocks.is_empty() || !std::fs::symlink_metadata(file).is_ok_and(|m| m.is_file()) {
		return 0;
	}
	let mut open = File::options();
	let opened = open.read(true).write(true).open(file);
	let Ok(mut f) = opened.or_else(|_| File::open(file)) else {
		return 0;
	};
	to_disk(&f);
	let mut buf = Vec::new();
	let mut is_good = |i: usize| {
		let (to, sum) = &blocks[i];
		buf.clear();
		let Some(from) = to.checked_sub(BLOCK) else {
			return false;
		};
		let read = f
			.seek(SeekFrom::Start(from))
			.and_then(|_| (&mut f).take(BLOCK).read_to_end(&mut buf));
		read.is_ok() && buf.len() as u64 == BLOCK && hex(&Sha256::digest(&buf)) == *sum
	};
	let (mut from, mut upto) = (synced.min(blocks.len()).saturating_sub(TAIL), blocks.len());
	loop {
		let good = (from..upto).take_while(|i| is_good(*i)).count();
		if good > 0 || from == 0 {
			return from + good;
		}
		upto = from;
		from = from.saturating_sub(2 * TAIL);
	}
}

/// The head of a journal, and whether it ended.
fn head_of(log: &Path) -> Option<(Head, bool)> {
	let mut f = File::open(log).ok()?;
	let mut head = None;
	// The time comes before the head.
	for l in BufReader::new(&mut f).split(b'\n').take(3) {
		if let Ok(Line::Head(h)) = serde_json::from_slice(&l.ok()?) {
			head = Some(h);
			break;
		}
	}
	let len = f.metadata().ok()?.len();
	f.seek(SeekFrom::Start(len.saturating_sub(16))).ok()?;
	let mut tail = Vec::new();
	f.read_to_end(&mut tail).ok()?;
	Some((head?, tail.ends_with(b"\"end\"\n")))
}

fn logs(dir: &Path) -> Vec<PathBuf> {
	names(dir)
		.filter(|n| n.starts_with("in-") && n.ends_with(".log"))
		.map(|n| dir.join(n))
		.collect()
}

/// A transfer that is not over, for an app that wants to show them without a connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Stored {
	pub id: String,
	/// The peer's public key (hex).
	pub peer: String,
	/// This device sends.
	pub outgoing: bool,
	pub name: String,
	/// It does not go on by itself with the next connection.
	pub paused: bool,
	/// Why it stands still. [`Reason::Disconnected`]: it goes on with the next connection.
	pub reason: Option<Reason>,
	/// It waits for an answer, see [`answer`].
	pub question: Option<Question>,
	/// Copied so far.
	pub files: u64,
	pub bytes: u64,
	/// `None`: the sender had not counted them all.
	pub files_total: Option<u64>,
	pub bytes_total: Option<u64>,
	/// Incoming, once it has begun: the target, as [`Config::accept`] said.
	pub target: Option<Target>,
	/// Incoming: what is at the top of it, as in [`Status::saved`].
	pub saved: Vec<PathBuf>,
}

impl Stored {
	/// As the engine reports it when a session starts.
	pub fn status(&self) -> Status {
		Status {
			id: self.id.clone(),
			peer: self.peer.clone(),
			outgoing: self.outgoing,
			name: self.name.clone(),
			state: match self.question {
				Some(_) => State::Waiting,
				None => State::Paused(self.reason.unwrap_or(Reason::Disconnected)),
			},
			question: self.question.clone(),
			files: self.files,
			bytes: self.bytes,
			files_total: self.files_total,
			bytes_total: self.bytes_total,
			folder: self.target.as_ref().map(|t| t.folder.clone()),
			saved: self.saved.iter().take(super::SAVED_KEPT).cloned().collect(),
			saved_count: self.saved.len() as u64,
			confirmed: true,
			..Status::default()
		}
	}

	fn job(dir: &Path, j: Job) -> Self {
		let outgoing = matches!(j.what, What::Send { .. });
		let p = if outgoing {
			Progress::load(dir, &j.id)
		} else {
			Progress::default()
		};
		Self {
			outgoing,
			// (A source that was not there is asked for again each time.)
			paused: j.paused && j.why != Some(Reason::SourceLost),
			reason: Some(j.why.filter(|_| j.paused).unwrap_or(if j.paused {
				Reason::Paused
			} else {
				Reason::Disconnected
			})),
			question: (!j.asked.is_empty()).then_some(Question {
				folders: j.asked,
				answer_here: true,
			}),
			files: p.files,
			bytes: p.bytes,
			files_total: p.files_total,
			bytes_total: p.bytes_total,
			target: None,
			saved: Vec::new(),
			id: j.id,
			peer: j.peer,
			name: j.name,
		}
	}

	fn journal(s: Scan) -> Option<Self> {
		let (files, bytes) = (s.saved.len() as u64, s.bytes());
		let h = s.head?;
		Some(Self {
			id: h.id,
			peer: h.peer,
			name: h.name,
			paused: s.stop.is_some_and(|w| w != Reason::Disconnected),
			reason: Some(s.stop.unwrap_or(Reason::Disconnected)),
			files,
			bytes,
			files_total: s.totals.map(|t| t.0),
			bytes_total: s.totals.map(|t| t.1),
			saved: s.top.iter().map(|t| h.target.folder.join(t)).collect(),
			target: Some(h.target),
			..Self::default()
		})
	}
}

/// The unfinished transfers kept in a [`Config::state_dir`](super::Config::state_dir), as far as
/// they were. Reads a line per saved file, so not for every frame of a user interface.
pub fn stored(state_dir: &Path) -> Vec<Stored> {
	stored_for(state_dir, None)
}

pub fn stored_for(dir: &Path, peer: Option<&str>) -> Vec<Stored> {
	let mut out: Vec<Stored> = Job::all(dir, peer)
		.into_iter()
		.filter(|j| !j.dropped && !j.lost(dir))
		.map(|j| Stored::job(dir, j))
		.collect();
	for l in logs(dir) {
		if !head_of(&l).is_some_and(|(h, ended)| !ended && peer.is_none_or(|p| p == h.peer)) {
			continue;
		}
		let Some(j) = Scan::read(&l).and_then(Stored::journal) else {
			continue;
		};
		match out.iter_mut().find(|s| s.id == j.id && s.peer == j.peer) {
			// Something fetched: the job knows how it stands, the journal how far it is.
			Some(s) if !s.outgoing => {
				let (name, paused, reason) = (s.name.clone(), s.paused, s.reason);
				let question = s.question.take();
				*s = Stored {
					name,
					paused,
					reason,
					question,
					..j
				};
			}
			Some(_) => {}
			None => out.push(j),
		}
	}
	out
}

/// Its name, if `peer`'s incoming transfer `id` is unfinished here.
pub fn started(dir: &Path, peer: &str, id: &str) -> Option<String> {
	let (h, ended) = head_of(&log_path(dir, &key(peer, id)))?;
	(!ended && h.peer == peer && h.id == id).then_some(h.name)
}

/// The target could not be used, before the journal was opened.
pub fn note_stop(dir: &Path, peer: &str, id: &str, why: Reason) {
	let log = log_path(dir, &key(peer, id));
	let line = serde_json::to_string(&Line::Stop(why)).unwrap_or_default();
	if started(dir, peer, id).is_some() {
		let _ = File::options()
			.append(true)
			.open(log)
			.and_then(|mut f| f.write_all(format!("\n{line}\n").as_bytes()));
	}
}

/// What a transfer in a [`Config::state_dir`](super::Config::state_dir) waits to be told, for an app
/// that wants to ask without a connection. (With one, see [`Status::question`].)
pub fn question(state_dir: &Path, id: &str) -> Option<Question> {
	let j = Job::load(state_dir, id).filter(|j| !j.dropped && !j.asked.is_empty())?;
	Some(Question {
		folders: j.asked,
		answer_here: true,
	})
}

/// Answer [`question`] without a connection: the transfer goes on that way when the devices are
/// connected next. `false`: it does not wait for an answer. With a connection call
/// [`Transfers::answer`](super::Transfers::answer).
pub fn answer(state_dir: &Path, id: &str, existing: Existing) -> bool {
	let waits = |j: &Job| !j.dropped && !j.asked.is_empty();
	let Some(peer) = Job::load(state_dir, id).filter(waits).map(|j| j.peer) else {
		return false;
	};
	Asked::take(&peer, id);
	answer_later(state_dir, &peer, id, existing).is_some()
}

/// The same through a [`Transfers`](super::Transfers) whose session is over. Returns the transfer.
pub fn answer_later(state_dir: &Path, peer: &str, id: &str, existing: Existing) -> Option<Job> {
	let j = Job::update(state_dir, peer, id, |j| {
		if !j.dropped {
			(j.existing, j.paused, j.why, j.relayed) = (existing, false, None, 0);
			j.asked.clear();
		}
	});
	j.filter(|j| !j.dropped)
}

/// Partial files on a drive that was not there when their transfer was given up.
#[derive(Serialize, Deserialize)]
struct Left {
	folder: PathBuf,
	/// Names the transfer has saved in it: with one of them there the drive is back, and what is
	/// missing then is gone.
	#[serde(default)]
	beside: Vec<String>,
}

impl Left {
	/// Is what the transfer saved there?
	fn drive_is_there(&self) -> bool {
		let there = |n: &String| std::fs::symlink_metadata(self.folder.join(n)).is_ok();
		self.beside.iter().any(there)
	}
}

/// What deleting a partial file came to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Gone {
	Deleted,
	/// It is not there. Neither is it if its drive is out.
	Missing,
	/// The drive does not let it go, or is not ready.
	Stuck,
}

/// Are these one folder? A drive may be back under another name, or the app writes it in another way.
fn same_folder(a: &Path, b: &Path) -> bool {
	if a == b {
		return true;
	}
	#[cfg(unix)]
	{
		use std::os::unix::fs::MetadataExt;
		let id = |p: &Path| std::fs::metadata(p).map(|m| (m.dev(), m.ino())).ok();
		if id(a).is_some_and(|i| id(b) == Some(i)) {
			return true;
		}
	}
	let real = |p: &Path| std::fs::canonicalize(p).ok();
	real(a).is_some_and(|r| real(b) == Some(r))
}

/// Delete a file of ours. A folder or a link of that name is not one. `may` is asked last: a drive
/// that has to wake up answers after seconds, and a copy may have begun there by then.
fn delete_part(file: &Path, may: impl Fn() -> bool) -> Gone {
	let deleted = std::fs::symlink_metadata(file).and_then(|m| {
		if !m.is_file() || !may() {
			return Ok(Gone::Missing);
		}
		std::fs::remove_file(file).map(|_| Gone::Deleted)
	});
	deleted.unwrap_or_else(|e| match e.kind() {
		ErrorKind::NotFound => Gone::Missing,
		_ => Gone::Stuck,
	})
}

/// Delete a journal and the partial files of its transfer.
fn delete_log(log: &Path) {
	let scan = Scan::read(log);
	if let Some((h, s)) = scan.and_then(|mut s| Some((s.head.take()?, s))) {
		let key = key(&h.peer, &h.id);
		let part = part_path(&h.target.folder, &key);
		let left = Left {
			folder: h.target.folder,
			beside: s.top.into_iter().take(16).collect(),
		};
		let delete = |p: &Path| delete_part(p, || true);
		let (small, large) = (delete(&part.with_extension("tmp")), delete(&part));
		// The folder may be there, though its drive is not. The large file is missed for sure; a
		// small one that was begun may have got its name since, and then that is there.
		let missed = small == Gone::Stuck
			|| large == Gone::Stuck
			|| large == Gone::Missing && s.of != 0
			|| small == Gone::Missing && s.small && !s.ended && !left.drive_is_there();
		if missed {
			let note = left_path(log.parent().unwrap_or(Path::new("")), &key, &left.folder);
			let _ = serde_json::to_vec(&left).map(|d| replace(&note, &d));
		}
	}
	let _ = std::fs::remove_file(log);
}

/// The transfer a note is about, if it is one of ours: `left-<key>-<folder>.json`, or without the
/// folder from earlier versions.
fn key_of_note(name: &str) -> Option<&str> {
	let name = name.strip_prefix("left-")?.strip_suffix(".json")?;
	let key = name.split_once('-').map_or(name, |(key, _)| key);
	let ours = key.len() == 24 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
	ours.then_some(key)
}

/// Delete the partial files whose drive is back.
pub fn clean_left(dir: &Path) {
	for n in names(dir) {
		let Some(key) = key_of_note(&n) else { continue };
		let note = dir.join(&n);
		let read = || serde_json::from_slice::<Left>(&std::fs::read(&note).ok()?).ok();
		let again = |l: &Left| {
			// A transfer that began again there uses the file.
			let head = head_of(&log_path(dir, key));
			head.is_some_and(|(h, _)| same_folder(&h.target.folder, &l.folder))
		};
		let done = match read() {
			Some(l) if !again(&l) => {
				let part = part_path(&l.folder, key);
				let delete = |p: &Path| delete_part(p, || !again(&l));
				let gone = [delete(&part.with_extension("tmp")), delete(&part)];
				!gone.contains(&Gone::Stuck)
					&& (gone.contains(&Gone::Deleted) || l.drive_is_there())
			}
			_ => true,
		};
		if done {
			let _ = std::fs::remove_file(note);
		}
	}
}

/// A path that names an open file of this process: later, or in the next run, that number is
/// another file.
pub fn is_descriptor(p: &Path) -> bool {
	p.starts_with("/proc") || p.starts_with("/dev/fd")
}

/// Forget what an incoming transfer has saved, its partial file included.
pub fn forget(dir: &Path, peer: &str, id: &str) {
	delete_log(&log_path(dir, &key(peer, id)));
}

/// Give up an unfinished transfer without a connection. The files that are complete stay. The
/// other side is told when it is connected next.
pub fn discard(state_dir: &Path, peer: &str, id: &str) {
	Job::update(state_dir, peer, id, |j| {
		j.dropped = true;
		j.asked.clear();
	});
	LIVE.lock().unwrap().remove(&(state_dir.into(), id.into()));
	Asked::take(peer, id);
	delete_log(&log_path(state_dir, &key(peer, id)));
}

/// A pairing was removed: nothing of that device goes on any more. Call it once its sessions are
/// closed or have lost control ([`Config::allowed`](super::Config::allowed)). What still runs is
/// ended first; that takes a moment.
pub fn forget_peer(state_dir: &Path, pubkey: &[u8; 32]) {
	let peer = hex(pubkey);
	super::work::end_all(state_dir, &peer);
	Asked::forget(&peer);
	for j in Job::all(state_dir, Some(&peer)) {
		Job::remove(state_dir, &j.id);
	}
	for l in logs(state_dir) {
		if head_of(&l).is_some_and(|(h, _)| h.peer == peer) {
			delete_log(&l);
		}
	}
}

/// Drop what was not touched for `max_age` (partial files too), and partial files that could not be
/// deleted earlier because their drive was out. Call it when the app starts; two weeks are a good
/// value.
pub fn sweep(state_dir: &Path, max_age: Duration) {
	let old = |p: &Path, age: Duration| {
		let t = std::fs::metadata(p).and_then(|m| m.modified());
		t.is_ok_and(|t| t.elapsed().is_ok_and(|e| e > age))
	};
	// (By a clock that was wrong when it began, what runs may be as old as anything.)
	let runs = |peer: &str, id: &str| super::work::in_use(state_dir, peer, id);
	for l in logs(state_dir) {
		let ended = head_of(&l).is_none_or(|(_, ended)| ended);
		let age = if ended {
			max_age.min(ENDED_KEPT)
		} else {
			max_age
		};
		if old(&l, age) && !head_of(&l).is_some_and(|(h, _)| runs(&h.peer, &h.id)) {
			delete_log(&l);
		}
	}
	for j in Job::all(state_dir, None) {
		if old(&Job::file(state_dir, &j.id), max_age) && !runs(&j.peer, &j.id) {
			Job::remove(state_dir, &j.id);
		}
	}
	clean_left(state_dir);
	for n in names(state_dir).filter(|n| n.starts_with("left-")) {
		// A drive that never comes back.
		let note = state_dir.join(n);
		if old(&note, max_age.max(Duration::from_secs(180 * 24 * 3600))) {
			let _ = std::fs::remove_file(note);
		}
	}
}

/// Make the journals look like those of an earlier run.
#[cfg(test)]
pub fn as_after_a_restart(dir: &Path) {
	let ours = format!("{{\"run\":{}}}", *RUN);
	for l in logs(dir) {
		let text = std::fs::read_to_string(&l).unwrap();
		std::fs::write(&l, text.replace(&ours, "{\"run\":1}")).unwrap();
	}
}

#[cfg(test)]
mod tests {
	use super::super::work::test_dir;
	use super::*;

	fn entry(path: &str, size: u64) -> Entry {
		Entry {
			path: path.into(),
			size,
			mtime: 5,
			..Entry::default()
		}
	}

	fn head(root: &Path, peer: &str) -> Head {
		Head {
			peer: peer.into(),
			id: new_id(),
			name: "Game".into(),
			target: root.to_path_buf().into(),
			update: Vec::new(),
		}
	}

	/// Make the journal look like one of an earlier run.
	fn restart(r: Record) -> Head {
		let text = std::fs::read_to_string(&r.path).unwrap();
		std::fs::write(
			&r.path,
			text.replace(&format!("{{\"run\":{}}}", *RUN), "{\"run\":1}"),
		)
		.unwrap();
		r.head
	}

	#[test]
	fn another_device_does_not_get_at_a_transfer() {
		let d = test_dir("store-peer");
		let r = Record::create(&d, head(&d, "aa")).unwrap();
		let id = r.head.id.clone();
		drop(r);
		assert!(Record::load(&d, "bb", &id).is_none());
		assert!(Record::load(&d, "aa", &new_id()).is_none());
		assert!(Record::load(&d, "aa", &id).is_some());
		discard(&d, "bb", &id);
		assert!(
			Record::load(&d, "aa", &id).is_some(),
			"bb cannot discard it"
		);
		forget_peer(&d, &[0xbb; 32]);
		assert_eq!(stored(&d).len(), 1);
	}

	/// A small file at the top, saved with its checksum but not flushed.
	fn small(r: &mut Record, name: &str) -> (Entry, PathBuf) {
		let (e, p) = (entry(name, 5), r.head.target.folder.join(name));
		std::fs::write(&p, b"hello").unwrap();
		r.add_file(&e, None, false, Some(&Sha256::digest(b"hello").into()))
			.unwrap();
		(e, p)
	}

	#[test]
	fn the_end_of_a_partial_file_is_read_back() {
		let d = test_dir("store-tail");
		let mut r = Record::create(&d, head(&d, "aa")).unwrap();
		r.add_dir("a", "a (1)").unwrap();
		r.add_top("a (1)").unwrap();
		r.add_file(&entry("a/big", 9), Some("a (1)/big_"), true, None)
			.unwrap();
		r.totals(3, 77).unwrap();
		const N: usize = 30;
		let size = BLOCK as usize;
		let data: Vec<u8> = (0..N * size).map(|i| (i / 977) as u8).collect();
		std::fs::write(r.part_file(), &data).unwrap();
		r.start_part(&entry("a/huge", 1 << 30)).unwrap();
		for (i, b) in data.chunks(size).enumerate() {
			r.add_block((i as u64 + 1) * BLOCK, &Sha256::digest(b).into())
				.unwrap();
			if i == 26 {
				r.synced().unwrap();
			}
		}
		// A torn last line, not even text.
		r.file.write_all(b"{\"f\":[1,\xc3").unwrap();
		let (id, part) = (r.head.id.clone(), r.part_file());
		drop(r);
		let log = std::fs::read(log_path(&d, &key("aa", &id))).unwrap();

		let r = Record::load(&d, "aa", &id).unwrap();
		assert_eq!((r.saved.len(), r.part.upto), (1, N as u64 * BLOCK));
		assert_eq!(
			(&r.dirs["a"][..], &r.top[..]),
			("a (1)", &["a (1)".into()][..])
		);
		assert_eq!(r.named[&path_hash("a/big")], "a (1)/big_");
		drop(r);
		let s = &stored(&d)[0];
		assert_eq!((s.files, s.bytes), (1, N as u64 * BLOCK + 9));
		assert_eq!((s.files_total, s.bytes_total), (Some(3), Some(77)));
		assert_eq!((&s.saved, s.paused), (&vec![d.join("a (1)")], false));

		// Bytes are bad from here on. What is flushed is not always there: some drives lie.
		for bad in [29, 27, 24, 12, 1, 0] {
			std::fs::write(log_path(&d, &key("aa", &id)), &log).unwrap();
			let mut lost = data.clone();
			lost[bad * size + 5..].fill(0);
			std::fs::write(&part, &lost).unwrap();
			let r = Record::load(&d, "aa", &id).unwrap();
			assert_eq!(r.part.upto, bad as u64 * BLOCK);
			let tail = bad
				.checked_sub(1)
				.map(|i| hex(&Sha256::digest(&data[i * size..bad * size])));
			assert_eq!(r.part.tail, tail.unwrap_or_default());
			// And again, by what the first look wrote down.
			drop(r);
			let again = Record::load(&d, "aa", &id).unwrap();
			assert_eq!(again.part.upto, bad as u64 * BLOCK);
		}
		// It is shorter, or gone.
		std::fs::write(log_path(&d, &key("aa", &id)), &log).unwrap();
		std::fs::write(&part, &data[..3 * size + 9]).unwrap();
		assert_eq!(Record::load(&d, "aa", &id).unwrap().part.upto, 3 * BLOCK);
		std::fs::remove_file(&part).unwrap();
		assert_eq!(Record::load(&d, "aa", &id).unwrap().part, Part::default());
	}

	#[test]
	fn small_files_are_in_doubt_when_their_drive_may_have_lost_them() {
		let doubts = |d: &Path, id: &str, e: &Entry| {
			let r = Record::load(d, "aa", id).unwrap();
			r.saved[&path_hash(&e.path)].doubt.is_some()
		};
		let old = |log: &Path| {
			let text = std::fs::read_to_string(log).unwrap();
			let t = now();
			// Everything so far was hours ago.
			let text = (t - 5..=t).fold(text, |s, t| {
				s.replace(
					&format!("{{\"t\":{t}}}"),
					&format!("{{\"t\":{}}}", t - 9999),
				)
			});
			std::fs::write(log, format!("{text}{{\"t\":{t}}}\n")).unwrap();
		};
		for (n, stop, long_ago, doubt) in [
			(0, Some(Reason::Paused), true, false),
			(1, Some(Reason::Paused), false, true),
			(2, Some(Reason::NoDrive), true, true),
			(3, Some(Reason::DiskError), true, true),
			// The app or the machine died.
			(4, None, true, true),
		] {
			let d = test_dir(&format!("store-doubt{n}"));
			let mut r = Record::create(&d, head(&d, "aa")).unwrap();
			let (e, p) = small(&mut r, "a");
			if let Some(why) = stop {
				r.stopped(why);
			}
			let (id, log) = (r.head.id.clone(), r.path.clone());
			drop(r);
			if long_ago {
				old(&log);
				if let Some(why) = stop {
					note_stop(&d, "aa", &id, why);
				}
			}
			assert_eq!(doubts(&d, &id, &e), doubt, "{n}");
			if doubt {
				// Until it was looked at.
				assert!(doubts(&d, &id, &e));
				let mut r = Record::load(&d, "aa", &id).unwrap();
				assert!(r.read_back(&e, &p));
				drop(r);
				assert!(!doubts(&d, &id, &e));
			}
		}
		let d = test_dir("store-doubt-lost");
		let mut r = Record::create(&d, head(&d, "aa")).unwrap();
		let (e, p) = small(&mut r, "a");
		let (_, gone) = small(&mut r, "b");
		// Without a checksum there is nothing to compare: it is sent again.
		r.add_file(&entry("c", 5), None, false, None).unwrap();
		let h = restart(r);
		std::fs::write(&p, [0; 5]).unwrap();
		std::fs::remove_file(&gone).unwrap();
		let mut r = Record::load(&d, "aa", &h.id).unwrap();
		assert!(!r.read_back(&e, &p) && !r.read_back(&entry("b", 5), &gone));
		assert_eq!(r.saved[&path_hash("c")].sig, 0);
	}

	/// The drive goes, then there is another reason to stand still. The first one counts.
	#[test]
	fn a_later_reason_does_not_hide_that_the_target_failed() {
		let d = test_dir("store-two-reasons");
		let mut r = Record::create(&d, head(&d, "aa")).unwrap();
		let (e, _) = small(&mut r, "a");
		let (id, log) = (r.head.id.clone(), r.path.clone());
		r.stopped(Reason::NoDrive);
		drop(r);
		let text = std::fs::read_to_string(&log).unwrap();
		let time = now();
		std::fs::write(&log, format!("{text}{{\"t\":{}}}\n", time + 9999)).unwrap();
		note_stop(&d, "aa", &id, Reason::NoSpace);
		let r = Record::load(&d, "aa", &id).unwrap();
		assert!(r.saved[&path_hash(&e.path)].doubt.is_some());
	}

	/// The end of a journal may cut any letter of a name.
	#[test]
	fn names_in_any_script_at_the_end_of_a_journal() {
		for name in ["ğ", "日本", "🎮🎮🎮"] {
			for pad in 0..16 {
				let d = test_dir("store-script");
				let peer = hex(&[7; 32]);
				let mut r = Record::create(&d, head(&d, &peer)).unwrap();
				r.add_dir("x", &format!("{}{}", name.repeat(6), "a".repeat(pad)))
					.unwrap();
				std::fs::write(r.part_file(), b"x").unwrap();
				let (id, part) = (r.head.id.clone(), r.part_file());
				drop(r);
				assert_eq!(stored(&d).len(), 1);
				assert!(started(&d, &peer, &id).is_some());
				match pad % 3 {
					0 => discard(&d, &peer, &id),
					1 => forget_peer(&d, &[7; 32]),
					_ => {
						std::thread::sleep(Duration::from_millis(5));
						sweep(&d, Duration::ZERO);
					}
				}
				assert!(stored(&d).is_empty() && !part.exists(), "{name} {pad}");
			}
		}
	}

	#[test]
	fn a_partial_file_on_an_absent_drive_is_deleted_when_it_is_back() {
		let d = test_dir("store-left");
		let drive = d.join("drive");
		std::fs::create_dir(&drive).unwrap();
		let mut r = Record::create(&d, head(&drive, "aa")).unwrap();
		std::fs::write(r.part_file(), b"x").unwrap();
		r.start_part(&entry("a", 1 << 30)).unwrap();
		let id = r.head.id.clone();
		drop(r);
		std::fs::rename(&drive, d.join("out")).unwrap();
		discard(&d, "aa", &id);
		assert!(stored(&d).is_empty());
		clean_left(&d);
		std::fs::rename(d.join("out"), &drive).unwrap();
		sweep(&d, Duration::from_secs(3600));
		assert_eq!(std::fs::read_dir(&drive).unwrap().count(), 0);
		assert!(!names(&d).any(|n| n.starts_with("left-")));
	}

	/// Only what a transfer made is deleted, whatever a note says or a file is called.
	#[test]
	fn a_note_deletes_nothing_but_partial_files() {
		let d = test_dir("store-notes");
		let drive = d.join("drive");
		std::fs::create_dir(&drive).unwrap();
		let note = |name: &str, folder: &Path| {
			let text = serde_json::json!({ "folder": folder }).to_string();
			std::fs::write(d.join(format!("left-{name}.json")), text).unwrap();
		};
		let (key, other, dir) = ("0a".repeat(12), "0b".repeat(12), "0c".repeat(12));
		for f in [
			".pulsar-notes.tmp".into(),
			".pulsar-notes.part".into(),
			format!(".pulsar-{other}.tmp"),
			format!("{key}.tmp"),
			"save.tmp".into(),
		] {
			std::fs::write(drive.join(f), b"mine").unwrap();
		}
		std::fs::create_dir(drive.join(format!(".pulsar-{dir}.tmp"))).unwrap();
		std::fs::write(drive.join(format!(".pulsar-{dir}.tmp/a")), b"mine").unwrap();
		let before = std::fs::read_dir(&drive).unwrap().count();
		let ours = drive.join(format!(".pulsar-{key}.tmp"));
		std::fs::write(&ours, b"x").unwrap();
		note("notes", &drive);
		note(&dir, &drive);
		// (As an earlier version named it.)
		note(&key, &drive);
		sweep(&d, Duration::from_secs(3600));
		assert!(!ours.exists() && !d.join(format!("left-{key}.json")).exists());
		assert_eq!(std::fs::read_dir(&drive).unwrap().count(), before);
	}

	#[test]
	fn jobs_whose_source_is_gone_are_lost() {
		let d = test_dir("store-lost");
		let config = Config::new(d.clone());
		let send = |s: &Source| {
			let what = What::Send {
				sources: vec![Kept::new(s)],
				dest: String::new(),
			};
			let j = Job::new("aa".into(), "x".into(), what);
			j.save(&d);
			j
		};
		let filtered = Source::path("/x").filter(|_| true);
		let (plain, bound) = (send(&Source::path("/x")), send(&filtered));
		let keyed = send(&filtered.clone().key("k"));
		assert_eq!(store_paths(&plain, &config), Ok(1));
		assert_eq!(store_paths(&bound, &config), Err(Reason::SourceLost));
		assert_eq!(store_paths(&keyed, &config), Err(Reason::SourceLost));
		assert!(bound.lost(&d) && !plain.lost(&d) && !keyed.lost(&d));
		// As long as this run of the app lasts it is known.
		keep(&d, &bound.id, vec![filtered.clone()]);
		assert_eq!(store_paths(&bound, &config), Ok(1));
		assert!(!bound.lost(&d));
		let mut config = config;
		config.restore = std::sync::Arc::new(move |k| (k == "k").then(|| filtered.clone()));
		assert_eq!(store_paths(&keyed, &config), Ok(1));
	}

	fn store_paths(j: &Job, c: &Config) -> Result<usize, Reason> {
		sources(j, c).map(|s| s.len())
	}

	#[test]
	fn jobs_and_leftovers() {
		let d = test_dir("store-jobs");
		let what = What::Send {
			sources: vec![Kept::new(&Source::path("/x"))],
			dest: String::new(),
		};
		let j = Job::new("aa".into(), "x".into(), what);
		j.save(&d);
		assert_eq!(Job::all(&d, Some("aa")), vec![j.clone()]);
		assert!(Job::all(&d, Some("bb")).is_empty());
		let mut r = Record::create(&d, head(&d, "cc")).unwrap();
		std::fs::write(r.part_file(), b"x").unwrap();
		assert_eq!(stored(&d).len(), 2);
		sweep(&d, Duration::from_secs(3600));
		assert_eq!(stored(&d).len(), 2);
		r.end();
		assert_eq!(stored(&d).len(), 1, "a finished one is not listed");
		discard(&d, "aa", &j.id);
		assert!(stored(&d).is_empty() && Job::load(&d, &j.id).unwrap().dropped);
		let r = Record::create(&d, head(&d, "dd")).unwrap();
		let part = r.part_file();
		std::fs::write(&part, b"x").unwrap();
		drop(r);
		std::thread::sleep(Duration::from_millis(30));
		sweep(&d, Duration::from_millis(10));
		assert!(stored(&d).is_empty() && !part.exists() && Job::load(&d, &j.id).is_none());
	}

	#[test]
	fn an_answer_is_no_longer_a_reason_to_stand_still() {
		let d = test_dir("store-answer");
		let what = What::Fetch {
			path: "Game".into(),
			into: d.clone(),
			folder: true,
		};
		let mut j = Job::new("aa".into(), "Game".into(), what);
		(j.paused, j.why) = (true, Some(super::super::Reason::NoSpace));
		j.asked = vec!["Game".into()];
		j.save(&d);
		assert!(answer(&d, &j.id, Existing::Update));
		let j = Job::load(&d, &j.id).unwrap();
		assert_eq!(
			(j.paused, j.why, j.existing),
			(false, None, Existing::Update)
		);
		assert!(!stored(&d)[0].paused && question(&d, &j.id).is_none());
	}

	#[test]
	fn ids() {
		assert!(valid_id(&new_id()));
		for id in [
			"",
			"../../../../etc/passwd/aaaaaaaaaaaa",
			"ABCDEF00ABCDEF00ABCDEF00ABCDEF00",
		] {
			assert!(!valid_id(id));
		}
	}
}
