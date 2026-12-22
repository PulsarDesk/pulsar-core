//! What a transfer needs to go on after a dropped connection or a restart, in a private folder of
//! the app.
//!
//! - `job-<id>.json`: something this device started (a send, or a fetch), kept until it is over.
//! - `in-<key>.log`: a journal of what an incoming transfer has saved. The key is a hash of the
//!   sender's public key AND the transfer id, so an id another device learned opens nothing.
//!
//! The journal says what is on the disk. After a restart its end is not taken at face value: a
//! machine that lost power may have the journal but not the data. See [`Record::load`].

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::wire::{Entry, BLOCK};
use super::work::Asked;
use super::{Existing, Question};

/// Finished incoming transfers are remembered this long: the sender may not have heard.
const ENDED_KEPT: Duration = Duration::from_secs(7 * 24 * 3600);
/// Systems write file data to the disk within this long by themselves.
const FLUSHED_AFTER: u64 = 40;

/// Tells this run of the app from an earlier one.
static RUN: LazyLock<u64> = LazyLock::new(rand::random);

pub fn hex(b: &[u8]) -> String {
	b.iter().map(|b| format!("{b:02x}")).collect()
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
	/// (path, name over there).
	Send {
		sources: Vec<(PathBuf, Option<String>)>,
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
	pub why: Option<super::Reason>,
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
	pub at: u64,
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
			at: now(),
		}
	}

	fn file(dir: &Path, id: &str) -> PathBuf {
		dir.join(format!("job-{id}.json"))
	}

	pub fn save(&self, dir: &Path) {
		let file = Self::file(dir, &self.id);
		let tmp = file.with_extension("tmp");
		let write = || -> std::io::Result<()> {
			open_dir(dir)?;
			std::fs::write(&tmp, serde_json::to_vec(self)?)?;
			std::fs::rename(&tmp, &file)
		};
		if let Err(e) = write() {
			tracing::warn!(%e, "transfer: not saved, it will not survive a restart");
		}
	}

	pub fn remove(dir: &Path, id: &str) {
		let _ = std::fs::remove_file(Self::file(dir, id));
	}

	pub fn load(dir: &Path, id: &str) -> Option<Self> {
		serde_json::from_slice(&std::fs::read(Self::file(dir, id)).ok()?).ok()
	}

	/// The jobs for one peer, oldest first.
	pub fn all(dir: &Path, peer: Option<&str>) -> Vec<Self> {
		let mut v: Vec<Job> = names(dir)
			.filter_map(|n| Self::load(dir, n.strip_prefix("job-")?.strip_suffix(".json")?))
			.filter(|j| valid_id(&j.id) && peer.is_none_or(|p| p == j.peer))
			.filter(|j| match &j.what {
				What::Send { sources, .. } => !sources.iter().any(|s| is_descriptor(&s.0)),
				What::Fetch { .. } => true,
			})
			.collect();
		v.sort_by(|a, b| (a.at, &a.id).cmp(&(b.at, &b.id)));
		v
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
	/// File: hash of its path, hash of path + size + time, size, surely on the disk?
	#[serde(rename = "f")]
	Saved(u64, u64, u64, bool),
	/// A file whose name here is not the one its path gives: hash of the path, path here.
	#[serde(rename = "n")]
	Named(u64, String),
	/// The partial file is this one now, empty.
	#[serde(rename = "p")]
	Part(u64),
	/// It is complete up to this byte; checksum of the block that ends there.
	#[serde(rename = "b")]
	Block(u64, String),
	/// The blocks so far are surely on the disk.
	#[serde(rename = "s")]
	Synced,
	#[serde(rename = "end")]
	End,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Head {
	pub peer: String,
	pub id: String,
	pub name: String,
	/// The target folder.
	pub root: PathBuf,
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

/// The journal of one incoming transfer, open for writing.
pub struct Record {
	pub head: Head,
	pub dirs: HashMap<String, String>,
	/// By path hash: signature (0: ours, but not to be trusted) and size.
	pub saved: HashMap<u64, (u64, u64)>,
	pub named: HashMap<u64, String>,
	pub part: Part,
	file: File,
	path: PathBuf,
	timed: u64,
	ended: bool,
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

/// Where the partial file of a transfer is: next to what it becomes, on the same disk.
fn part_path(root: &Path, key: &str) -> PathBuf {
	root.join(format!(".pulsar-{key}.part"))
}

impl Record {
	/// Start a journal.
	pub fn create(dir: &Path, head: Head) -> std::io::Result<Self> {
		open_dir(dir)?;
		let path = log_path(dir, &key(&head.peer, &head.id));
		let file = File::options().append(true).create_new(true).open(&path)?;
		let mut r = Self {
			head: head.clone(),
			dirs: HashMap::new(),
			saved: HashMap::new(),
			named: HashMap::new(),
			part: Part::default(),
			file,
			path,
			timed: 0,
			ended: false,
		};
		r.line(&Line::Head(head))?;
		r.line(&Line::Run(*RUN))?;
		Ok(r)
	}

	/// The journal of `peer`'s transfer `id`, if there is one.
	///
	/// Written by an earlier run of the app, its last part is checked first: small files saved
	/// shortly before it ended are forgotten (they are sent again), and the blocks of the partial
	/// file that were not flushed are read back and compared.
	pub fn load(dir: &Path, peer: &str, id: &str) -> Option<Self> {
		let key = key(peer, id);
		let path = log_path(dir, &key);
		let mut head = None;
		let (mut dirs, mut saved, mut named) = (HashMap::new(), HashMap::new(), HashMap::new());
		let (mut run, mut time, mut ended) = (0, 0, false);
		// Of the partial file: signature, blocks (end, checksum), how many of them are flushed.
		let (mut of, mut blocks, mut synced) = (0, Vec::<(u64, String)>::new(), 0);
		let mut recent: Vec<(u64, u64)> = Vec::new();
		for line in BufReader::new(File::open(&path).ok()?).split(b'\n') {
			// The last line may be torn.
			let Some(line) = line.ok().and_then(|l| serde_json::from_slice(&l).ok()) else {
				continue;
			};
			match line {
				Line::Head(h) => head = Some(h),
				Line::Run(r) => run = r,
				Line::Time(t) => time = t,
				Line::Dir(sent, here) => {
					ended = false;
					dirs.insert(sent, here);
				}
				Line::Saved(path, sig, size, flushed) => {
					// (A doubt noted below is no new file.)
					ended &= sig == 0;
					saved.insert(path, (sig, size));
					if !flushed {
						recent.push((path, time));
					}
				}
				Line::Named(path, here) => {
					named.insert(path, here);
				}
				Line::Part(sig) => (of, blocks, synced, ended) = (sig, Vec::new(), 0, false),
				Line::Block(to, sum) => blocks.push((to, sum)),
				Line::Synced => synced = blocks.len(),
				Line::End => ended = true,
			}
		}
		let head: Head = head?;
		if head.peer != peer || head.id != id {
			return None;
		}
		let mut doubted = Vec::new();
		if run != *RUN {
			for (path, at) in recent {
				if at + FLUSHED_AFTER >= time {
					// Still ours, so its next copy replaces it, but matching no offered file.
					if let Some(s) = saved.get_mut(&path) {
						s.0 = 0;
						doubted.push((path, s.1));
					}
				}
			}
		} else {
			// This run wrote them, so only their being there is in question.
			synced = blocks.len();
		}
		let good = check_blocks(&part_path(&head.root, &key), &blocks, synced);
		blocks.truncate(good);
		let part = blocks
			.pop()
			.map(|(upto, tail)| Part { of, upto, tail })
			.unwrap_or_default();
		let file = File::options().append(true).open(&path).ok()?;
		let mut r = Self {
			head,
			dirs,
			saved,
			named,
			part,
			file,
			path,
			timed: 0,
			ended,
		};
		// The torn line, if any, ends here.
		r.file.write_all(b"\n").ok()?;
		// Noted, or the next run would trust them: the time in the journal goes on.
		for (path, size) in doubted {
			r.line(&Line::Saved(path, 0, size, true)).ok()?;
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

	/// Was it complete, and nothing new came since?
	pub fn ended(&self) -> bool {
		self.ended
	}

	/// Bytes of this transfer that are on the disk already: saved files, and the partial one.
	pub fn there(&self) -> u64 {
		let saved = self.saved.values().map(|s| s.1);
		saved.fold(self.part.upto, u64::saturating_add)
	}

	pub fn part_file(&self) -> PathBuf {
		part_path(&self.head.root, &key(&self.head.peer, &self.head.id))
	}

	/// For a file too small to go on with: it must not cost a large one its partial file.
	pub fn small_file(&self) -> PathBuf {
		self.part_file().with_extension("tmp")
	}

	pub fn add_dir(&mut self, sent: &str, here: &str) -> std::io::Result<()> {
		self.dirs.insert(sent.into(), here.into());
		self.line(&Line::Dir(sent.into(), here.into()))
	}

	/// `flushed`: the file is surely on the disk.
	pub fn add_file(
		&mut self,
		e: &Entry,
		renamed: Option<&str>,
		flushed: bool,
	) -> std::io::Result<()> {
		let (path, sig) = (path_hash(&e.path), signature(e));
		if let Some(here) = renamed {
			self.named.insert(path, here.into());
			self.line(&Line::Named(path, here.into()))?;
		}
		self.saved.insert(path, (sig, e.size));
		if self.part.of == sig {
			self.part = Part::default();
		}
		self.line(&Line::Saved(path, sig, e.size, flushed))
	}

	pub fn start_part(&mut self, e: &Entry) -> std::io::Result<()> {
		self.part = Part {
			of: signature(e),
			..Part::default()
		};
		self.line(&Line::Part(self.part.of))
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

	pub fn end(&mut self) {
		let _ = self.line(&Line::End);
		let _ = std::fs::remove_file(self.part_file());
		let _ = std::fs::remove_file(self.small_file());
	}

	/// Forget it, the partial file included. What is complete stays.
	pub fn discard(self) {
		let _ = std::fs::remove_file(self.part_file());
		let _ = std::fs::remove_file(self.small_file());
		drop(self.file);
		let _ = std::fs::remove_file(&self.path);
	}
}

/// How many of the blocks are good: the flushed ones, and those after them that read back right.
fn check_blocks(file: &Path, blocks: &[(u64, String)], synced: usize) -> usize {
	let Ok(mut f) = File::open(file) else {
		return 0;
	};
	let len = f.metadata().map_or(0, |m| m.len());
	let mut good = synced;
	while good > 0 && blocks[good - 1].0 > len {
		good -= 1;
	}
	if good < synced {
		return good;
	}
	let mut buf = Vec::new();
	for (to, sum) in &blocks[synced..] {
		buf.clear();
		let Some(from) = to.checked_sub(BLOCK) else {
			break;
		};
		let read = f
			.seek(SeekFrom::Start(from))
			.and_then(|_| (&mut f).take(BLOCK).read_to_end(&mut buf));
		if read.is_err() || hex(&Sha256::digest(&buf)) != *sum {
			break;
		}
		good += 1;
	}
	good
}

fn head_of(log: &Path) -> Option<(Head, bool)> {
	let mut text = String::new();
	let mut f = File::open(log).ok()?;
	BufReader::new(&mut f).read_line(&mut text).ok()?;
	// The time comes before the head.
	let mut head = None;
	f.seek(SeekFrom::Start(0)).ok()?;
	for l in BufReader::new(&mut f).lines().take(3) {
		if let Ok(Line::Head(h)) = serde_json::from_str(&l.ok()?) {
			head = Some(h);
		}
	}
	let len = f.metadata().ok()?.len();
	f.seek(SeekFrom::Start(len.saturating_sub(16))).ok()?;
	let mut tail = String::new();
	f.read_to_string(&mut tail).ok()?;
	Some((head?, tail.ends_with("\"end\"\n")))
}

fn logs(dir: &Path) -> Vec<PathBuf> {
	names(dir)
		.filter(|n| n.starts_with("in-") && n.ends_with(".log"))
		.map(|n| dir.join(n))
		.collect()
}

/// A transfer that is not over, for an app that wants to show them without a connection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Stored {
	pub id: String,
	/// The peer's public key (hex).
	pub peer: String,
	/// This device sends.
	pub outgoing: bool,
	pub name: String,
	/// It does not go on by itself, and why.
	pub paused: bool,
	pub reason: Option<super::Reason>,
}

/// The unfinished transfers kept in a [`Config::state_dir`](super::Config::state_dir).
pub fn stored(state_dir: &Path) -> Vec<Stored> {
	let mut out: Vec<Stored> = Job::all(state_dir, None)
		.into_iter()
		.filter(|j| !j.dropped)
		.map(|j| Stored {
			outgoing: matches!(j.what, What::Send { .. }),
			id: j.id,
			peer: j.peer,
			name: j.name,
			paused: j.paused,
			reason: j.why.filter(|_| j.paused),
		})
		.collect();
	for (h, ended) in logs(state_dir).iter().filter_map(|l| head_of(l)) {
		if !ended && !out.iter().any(|s| s.id == h.id && s.peer == h.peer) {
			out.push(Stored {
				id: h.id,
				peer: h.peer,
				outgoing: false,
				name: h.name,
				paused: false,
				reason: None,
			});
		}
	}
	out
}

/// What a transfer in a [`Config::state_dir`](super::Config::state_dir) waits to be told, for an app
/// that wants to ask without a connection. (With one, see [`Status::question`](super::Status::question).)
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
	let Some(mut j) = Job::load(state_dir, id).filter(|j| !j.dropped && !j.asked.is_empty()) else {
		return false;
	};
	(j.existing, j.paused, j.why) = (existing, false, None);
	j.asked.clear();
	j.save(state_dir);
	Asked::take(&j.peer, id);
	true
}

/// The same through a [`Transfers`](super::Transfers) whose session is over. Returns the transfer.
pub fn answer_later(state_dir: &Path, peer: &str, id: &str, existing: Existing) -> Option<Job> {
	let mut j = Job::load(state_dir, id).filter(|j| j.peer == peer && !j.dropped)?;
	(j.existing, j.paused, j.why) = (existing, false, None);
	j.asked.clear();
	j.save(state_dir);
	Some(j)
}

fn delete_log(log: &Path) {
	if let Some((h, _)) = head_of(log) {
		let part = part_path(&h.root, &key(&h.peer, &h.id));
		let _ = std::fs::remove_file(part.with_extension("tmp"));
		let _ = std::fs::remove_file(part);
	}
	let _ = std::fs::remove_file(log);
}

/// A path that names an open file of this process: later, or in the next run, that number is
/// another file.
pub fn is_descriptor(p: &Path) -> bool {
	p.starts_with("/proc") || p.starts_with("/dev/fd")
}

/// Is there an unfinished journal of `peer`'s transfer `id`?
pub fn started(state_dir: &Path, peer: &str, id: &str) -> bool {
	head_of(&log_path(state_dir, &key(peer, id))).is_some_and(|(_, ended)| !ended)
}

/// Give up an unfinished transfer without a connection. The files that are complete stay. The
/// other side is told when it is connected next.
pub fn discard(state_dir: &Path, peer: &str, id: &str) {
	if let Some(mut j) = Job::load(state_dir, id).filter(|j| j.peer == peer) {
		j.dropped = true;
		j.asked.clear();
		j.save(state_dir);
	}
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

/// Drop what was not touched for `max_age` (partial files too). Call it when the app starts;
/// two weeks are a good value.
pub fn sweep(state_dir: &Path, max_age: Duration) {
	let old = |p: &Path, age: Duration| {
		let t = std::fs::metadata(p).and_then(|m| m.modified());
		t.is_ok_and(|t| t.elapsed().is_ok_and(|e| e > age))
	};
	for l in logs(state_dir) {
		let ended = head_of(&l).is_none_or(|(_, ended)| ended);
		if old(
			&l,
			if ended {
				max_age.min(ENDED_KEPT)
			} else {
				max_age
			},
		) {
			delete_log(&l);
		}
	}
	for j in Job::all(state_dir, None) {
		if old(&Job::file(state_dir, &j.id), max_age) {
			Job::remove(state_dir, &j.id);
		}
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
			root: root.into(),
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

	#[test]
	fn the_same_run_trusts_everything_a_later_one_the_flushed_part() {
		let d = test_dir("store-trust");
		let mut r = Record::create(&d, head(&d, "aa")).unwrap();
		r.add_dir("a", "a (1)").unwrap();
		r.add_file(&entry("a/small", 1), None, false).unwrap();
		r.add_file(&entry("a/big", 9), Some("a (1)/big_"), true)
			.unwrap();
		let data: Vec<u8> = (0..3 * BLOCK as usize).map(|i| (i / 977) as u8).collect();
		std::fs::write(r.part_file(), &data).unwrap();
		r.start_part(&entry("a/huge", 1 << 30)).unwrap();
		for (i, b) in data.chunks(BLOCK as usize).enumerate() {
			r.add_block((i as u64 + 1) * BLOCK, &Sha256::digest(b).into())
				.unwrap();
			if i == 0 {
				r.synced().unwrap();
			}
		}
		// A torn last line.
		r.file.write_all(b"{\"f\":[1,2").unwrap();
		let h = r.head.clone();
		drop(r);

		let r = Record::load(&d, "aa", &h.id).unwrap();
		assert_eq!((r.saved.len(), r.part.upto), (2, 3 * BLOCK));
		assert_eq!(r.dirs["a"], "a (1)");
		assert_eq!(r.named[&path_hash("a/big")], "a (1)/big_");

		// Power loss: the third block never reached the disk.
		let part = r.part_file();
		let h = restart(r);
		let mut bad = data.clone();
		bad[2 * BLOCK as usize + 5] ^= 1;
		std::fs::write(&part, &bad).unwrap();
		let r = Record::load(&d, "aa", &h.id).unwrap();
		assert_eq!(r.part.upto, 2 * BLOCK);
		assert_eq!(
			r.part.tail,
			hex(&Sha256::digest(&data[BLOCK as usize..2 * BLOCK as usize]))
		);
		assert!(r.saved[&path_hash("a/big")].1 == 9 && r.saved[&path_hash("a/small")] == (0, 1));
		assert_eq!(r.there(), 2 * BLOCK + 10);

		// The doubt outlives a second restart, long after.
		let log = r.path.clone();
		let h = restart(r);
		let mut f = File::options().append(true).open(&log).unwrap();
		writeln!(f, "{{\"t\":{}}}", now() + 1000).unwrap();
		drop(f);
		let r = Record::load(&d, "aa", &h.id).unwrap();
		assert_eq!(r.saved[&path_hash("a/small")].0, 0);

		// The partial file is gone, also while the app runs.
		std::fs::remove_file(&part).unwrap();
		drop(r);
		let r = Record::load(&d, "aa", &h.id).unwrap();
		assert_eq!(r.part, Part::default());
		let h = restart(r);
		assert_eq!(Record::load(&d, "aa", &h.id).unwrap().part, Part::default());
	}

	#[test]
	fn jobs_and_leftovers() {
		let d = test_dir("store-jobs");
		let what = What::Send {
			sources: vec![("/x".into(), None)],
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
