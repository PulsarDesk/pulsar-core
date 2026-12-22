//! Updating a folder that exists: the sender and the receiver against each other, without a
//! network. What needs a session is in `tests/session_e2e/s7_update.rs`.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::time::{Duration, SystemTime};

use super::receiver::{self, Incoming};
use super::sender::{self, Outgoing};
use super::store::new_id;
use super::wire::{Control, Record, Records, BLOCK};
use super::work::{test_dir, End, Port, Stop};
use super::*;

const MIB: usize = 1 << 20;

/// Two devices: `src` on one, `target` on the other.
pub(super) struct Rig {
	pub dir: PathBuf,
	pub id: String,
	/// The sender, as the target knows it.
	pub peer: String,
	pub config: Config,
	/// File bytes that were sent.
	sent: Arc<AtomicU64>,
	/// The link breaks after so many of them.
	pub cut: Option<u64>,
	/// Fetched by the receiving side.
	pub fetch: bool,
}

pub(super) struct Result {
	pub tx: End,
	pub rx: End,
	/// What each app was told last.
	pub s: Status,
	pub r: Status,
}

impl Rig {
	pub fn new(name: &str) -> Self {
		let dir = test_dir(name);
		for d in ["src/Game", "target"] {
			std::fs::create_dir_all(dir.join(d)).unwrap();
		}
		let mut config = Config::new(dir.join("state"));
		let target = dir.join("target");
		config.accept = Arc::new(move |_| Ok(target.clone().into()));
		config.overwrite = Some(Arc::new(|_| true));
		Self {
			dir,
			id: new_id(),
			peer: "aa".into(),
			config,
			sent: Arc::default(),
			cut: None,
			fetch: false,
		}
	}

	pub fn src(&self, p: &str) -> PathBuf {
		self.dir.join("src").join(p)
	}
	pub fn dst(&self, p: &str) -> PathBuf {
		self.dir.join("target").join(p)
	}

	/// The same file on both sides, copied a while ago as far as the file systems tell.
	pub fn both(&self, p: &str, data: &[u8]) {
		put(&self.src(p), data);
		std::thread::sleep(Duration::from_millis(5));
		put(&self.dst(p), data);
		let t = std::fs::metadata(self.src(p)).unwrap().modified().unwrap();
		set_time(&self.dst(p), t);
	}

	pub fn run(&self, existing: Existing) -> Result {
		self.run_from(vec![Source::path(self.src("Game"))], existing)
	}

	pub fn run_from(&self, sources: Vec<Source>, existing: Existing) -> Result {
		self.sent.store(0, SeqCst);
		let (tx_stop, rx_stop) = (Arc::new(Stop::default()), Arc::new(Stop::default()));
		// Bounded, as the window of a real pipe is.
		let (to_rx, rx_in) = std_mpsc::sync_channel(8);
		let (to_tx, tx_in) = std_mpsc::channel();
		let port = |stop: &Arc<Stop>, input| {
			let (out, taken) = tokio::sync::mpsc::channel(64);
			let p = Port {
				out,
				input,
				used: Arc::default(),
				wake: Arc::default(),
				stop: stop.clone(),
				records: Records::default(),
			};
			(p, taken)
		};
		let (tx_port, mut tx_out) = port(&tx_stop, tx_in);
		let (rx_port, mut rx_out) = port(&rx_stop, rx_in);
		let (sent, cut) = (self.sent.clone(), self.cut);
		let stops = (tx_stop.clone(), rx_stop.clone());
		std::thread::spawn(move || {
			while let Some(b) = tx_out.blocking_recv() {
				if b[0] == 1 {
					let n = sent.fetch_add(b.len() as u64 - 5, SeqCst);
					if cut.is_some_and(|c| n >= c) {
						stops.0.stop(Reason::Disconnected);
						stops.1.stop(Reason::Disconnected);
					}
				}
				let _ = to_rx.send(b);
			}
			std::thread::sleep(Duration::from_secs(60));
		});
		std::thread::spawn(move || {
			while let Some(b) = rx_out.blocking_recv() {
				let _ = to_tx.send(b);
			}
			std::thread::sleep(Duration::from_secs(60));
		});

		let told = || {
			let last = Arc::new(Mutex::new(None));
			let l = last.clone();
			let mut c = self.config.clone();
			c.on_status = Arc::new(move |s| *l.lock().unwrap() = Some(s));
			(c, last)
		};
		let ((tx_config, s), (rx_config, r)) = (told(), told());
		let name = sender::name_of(&sources[0]);
		let out = Outgoing {
			peer: "bb".into(),
			id: self.id.clone(),
			name: name.clone(),
			dest: String::new(),
			sources: Some(sources),
			job: None,
			begun: false,
			// The one who fetches decides.
			existing: if self.fetch {
				Existing::NewCopy
			} else {
				existing
			},
		};
		let tx = std::thread::spawn(move || sender::run(tx_port, out, tx_config));
		// What the pump does with the offer.
		let mut rx_port = rx_port;
		let offer = loop {
			if let Some(Record::Control(c)) = rx_port.next(Duration::from_secs(5)).unwrap() {
				break c;
			}
		};
		let Control::Offer {
			folders,
			now,
			folder,
			existing: told,
			..
		} = offer
		else {
			panic!("{offer:?}")
		};
		assert!(told.is_some());
		let inc = Incoming {
			peer: self.peer.clone(),
			id: self.id.clone(),
			name,
			dest: String::new(),
			folder,
			into: self.fetch.then(|| self.dir.join("target")),
			wanted: self.fetch.then(|| "Game".into()),
			existing: Some(existing),
			modern: true,
			folders,
			now,
		};
		let rx = std::thread::spawn(move || receiver::run(rx_port, inc, rx_config));
		// ... and with their ends.
		while !(tx.is_finished() && rx.is_finished()) {
			for (n, other) in [(0, &rx_stop), (1, &tx_stop)] {
				let a = [&tx, &rx][n];
				if a.is_finished() && !tx.is_finished() | !rx.is_finished() {
					// The last words arrive first.
					std::thread::sleep(Duration::from_millis(100));
					let asked = [&s, &r].iter().any(|s| {
						let s = s.lock().unwrap();
						s.as_ref().is_some_and(|s: &Status| s.question.is_some())
					});
					let state = [&s, &r][n].lock().unwrap().as_ref().map(|s| s.state);
					match state {
						_ if asked => other.asked(),
						Some(State::Paused(why) | State::Failed(why)) => other.stop(why),
						_ => other.stop(Reason::Disconnected),
					}
				}
			}
			std::thread::sleep(Duration::from_millis(1));
		}
		let take = |s: &Mutex<Option<Status>>| s.lock().unwrap().take().unwrap();
		Result {
			tx: tx.join().unwrap(),
			rx: rx.join().unwrap(),
			s: take(&s),
			r: take(&r),
		}
	}

	fn update(&self) -> Result {
		let r = self.run(Existing::Update);
		assert_eq!((r.tx, r.rx), (End::Done, End::Done), "{:?} {:?}", r.s, r.r);
		assert_eq!(
			(r.s.files, r.s.bytes, r.s.problem_count),
			(r.r.files, r.r.bytes, r.r.problem_count)
		);
		assert_eq!(problems(&r.s), problems(&r.r));
		assert!(!tree(&self.dir.join("target"))
			.keys()
			.any(|k| k.contains(".pulsar-")));
		r
	}

	pub fn sent(&self) -> usize {
		self.sent.load(SeqCst) as usize
	}
}

impl Drop for Rig {
	fn drop(&mut self) {
		if !std::thread::panicking() {
			let _ = std::fs::remove_dir_all(&self.dir);
		}
	}
}

pub(super) fn put(p: &Path, data: &[u8]) {
	std::fs::create_dir_all(p.parent().unwrap()).unwrap();
	std::fs::write(p, data).unwrap();
}

pub(super) fn get(p: &Path) -> Vec<u8> {
	std::fs::read(p).unwrap()
}

pub(super) fn set_time(p: &Path, t: SystemTime) {
	let f = std::fs::File::options().write(true).open(p).unwrap();
	f.set_modified(t).unwrap();
}

/// Milliseconds: more is not sent.
fn time(p: &Path) -> i64 {
	super::existing::mtime(&std::fs::metadata(p).unwrap())
}

/// The same time, as far as the disk of the tests can tell.
fn assert_same_time(a: &Path, b: &Path) {
	let step = super::existing::time_step(&std::env::temp_dir());
	assert!((time(a) - time(b)).abs() < step, "{a:?}");
}

pub(super) fn noise(len: usize, seed: u64) -> Vec<u8> {
	let mut x = seed ^ 0x9e37_79b9;
	let next = |_| {
		x = x
			.wrapping_mul(6364136223846793005)
			.wrapping_add(1442695040888963407);
		(x >> 56) as u8
	};
	(0..len).map(next).collect()
}

pub(super) fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
	fn walk(d: &Path, rel: &str, out: &mut BTreeMap<String, Vec<u8>>) {
		for e in std::fs::read_dir(d).unwrap().flatten() {
			let name = format!("{rel}{}", e.file_name().to_string_lossy());
			let t = e.file_type().unwrap();
			if t.is_dir() {
				walk(&e.path(), &format!("{name}/"), out);
				out.insert(format!("{name}/"), vec![]);
			} else if t.is_file() {
				out.insert(name, get(&e.path()));
			}
		}
	}
	let mut out = BTreeMap::new();
	walk(root, "", &mut out);
	out
}

fn problems(s: &Status) -> Vec<(&str, Reason, Option<Obstacle>)> {
	let p = s.problems.iter();
	let mut v: Vec<_> = p.map(|p| (&p.path[..], p.reason, p.obstacle)).collect();
	v.sort_by_key(|p| p.0);
	v
}

#[test]
fn it_asks_before_anything_is_written() {
	for fetch in [false, true] {
		let mut r = Rig::new(&format!("up-ask{fetch}"));
		r.fetch = fetch;
		r.both("Game/a", b"one");
		put(&r.src("Game/b"), b"new");
		let before = tree(&r.dir);
		let x = r.run(Existing::Ask);
		assert_eq!((x.s.state, x.r.state), (State::Waiting, State::Waiting));
		let (q, other) = if fetch { (&x.r, &x.s) } else { (&x.s, &x.r) };
		assert_eq!(
			q.question.clone(),
			Some(Question {
				folders: vec!["Game".into()],
				answer_here: true
			})
		);
		assert!(!other.question.clone().unwrap().answer_here);
		assert!(tree(&r.dir) == before, "not even a journal");
		assert_eq!(r.sent(), 0);

		// The same transfer again, with an answer.
		let x = r.run(Existing::NewCopy);
		assert_eq!(x.rx, End::Done);
		assert_eq!(x.r.saved_as(), Some(&*r.dst("Game (1)")));
		assert!(!r.dst("Game/b").exists());
		r.id = new_id();
		let x = r.update();
		assert_eq!(x.r.saved_as(), Some(&*r.dst("Game")));
		assert_eq!(get(&r.dst("Game/b")), b"new");
		assert_eq!((r.sent(), x.r.files, x.r.bytes), (3, 2, 6));
	}
}

/// Who fetches `Game` agrees to an update of `Game`, whatever else the other side sends.
#[test]
fn the_other_side_does_not_choose_what_is_updated() {
	let mut r = Rig::new("up-choose");
	r.fetch = true;
	r.both("Game/a", b"old");
	put(&r.src("Game/a"), b"new!");
	put(&r.src("Documents/a"), b"evil");
	put(&r.dst("Documents/a"), b"mine");
	let both = ["Game", "Documents"]
		.map(|n| Source::path(r.src(n)))
		.to_vec();
	let x = r.run_from(both.clone(), Existing::Ask);
	assert_eq!(x.r.question.clone().unwrap().folders, ["Game"]);
	assert_eq!(r.run_from(both, Existing::Update).rx, End::Done);
	assert_eq!(get(&r.dst("Game/a")), b"new!");
	assert_eq!(get(&r.dst("Documents/a")), b"mine");
	assert_eq!(get(&r.dst("Documents (1)/a")), b"evil");
}

#[test]
fn no_question_where_an_update_is_not_possible() {
	let r = Rig::new("up-noask");
	put(&r.src("Game/a"), b"one");
	// Nothing there.
	assert_eq!(r.run(Existing::Ask).r.saved_as(), Some(&*r.dst("Game")));
	assert_eq!(get(&r.dst("Game/a")), b"one");
	// The host's app does not allow updates, or not of this folder.
	for allow in [None, Some(false)] {
		let mut r = Rig::new("up-noask2");
		r.both("Game/a", b"one");
		r.config.overwrite = allow.map(|a| Arc::new(move |_: &Path| a) as Overwrite);
		for how in [Existing::Ask, Existing::Update] {
			r.id = new_id();
			let x = r.run(how);
			assert_eq!(x.rx, End::Done);
			assert_ne!(x.r.saved_as(), Some(&*r.dst("Game")), "{how:?}");
			assert_eq!(get(&r.dst("Game/a")), b"one");
		}
	}
	// A single file gets a number, whatever the answer.
	let r = Rig::new("up-noask3");
	put(&r.src("save"), b"theirs");
	put(&r.dst("save"), b"mine");
	let x = r.run_from(vec![Source::path(r.src("save"))], Existing::Update);
	assert_eq!(x.r.saved_as(), Some(&*r.dst("save (1)")));
	assert_eq!(get(&r.dst("save")), b"mine");
}

#[test]
fn only_what_changed_is_sent_and_nothing_is_deleted() {
	let r = Rig::new("up-diff");
	r.both("Game/same", &noise(100_000, 1));
	r.both("Game/data/big same", &noise(9 * MIB, 2));
	r.both("Game/data/longer", b"short");
	r.both("Game/data/other", b"abc");
	put(&r.dst("Game/only here/save"), b"mine");
	put(&r.dst("Game/mine"), b"mine");
	put(&r.src("Game/data/longer"), b"not short any more");
	put(&r.src("Game/data/other"), b"xyz");
	put(&r.src("Game/new/deep/file"), b"new");
	std::fs::create_dir_all(r.src("Game/empty")).unwrap();
	let kept = time(&r.dst("Game/same"));
	let x = r.update();
	assert_eq!(r.sent(), 18 + 3 + 3);
	assert_eq!((x.r.files, x.r.problem_count), (5, 0));
	assert_eq!(x.r.bytes_total, Some(x.r.bytes));
	let (src, dst) = (tree(&r.src("Game")), tree(&r.dst("Game")));
	for (k, v) in &src {
		assert!(dst[k] == *v, "{k}");
	}
	assert_eq!(dst["mine"], b"mine");
	assert_eq!(dst["only here/save"], b"mine");
	assert_eq!(dst.len(), src.len() + 3);
	assert_eq!(time(&r.dst("Game/same")), kept);
	assert_same_time(&r.dst("Game/data/other"), &r.src("Game/data/other"));
}

/// Same size and time, other content: the change time gives it away.
#[test]
fn a_change_with_the_old_time_is_found() {
	let r = Rig::new("up-hidden");
	for (name, len) in [("small", 1000), ("big", 9 * MIB)] {
		let p = format!("Game/{name}");
		r.both(&p, &noise(len, 1));
		std::thread::sleep(Duration::from_millis(20));
		let t = std::fs::metadata(r.src(&p)).unwrap().modified().unwrap();
		let mut data = noise(len, 1);
		data[len / 2] ^= 1;
		put(&r.src(&p), &data);
		set_time(&r.src(&p), t);
	}
	r.update();
	assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));
	assert_eq!(r.sent(), 1000 + BLOCK as usize);
}

/// Other times, same content: nothing is sent, and the next look needs no reading.
#[test]
fn a_file_that_was_only_touched_is_not_sent() {
	let r = Rig::new("up-touched");
	r.both("Game/small", b"abc");
	r.both("Game/big", &noise(9 * MIB, 1));
	let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
	for f in ["Game/small", "Game/big"] {
		set_time(&r.dst(f), old);
	}
	let x = r.update();
	assert_eq!((r.sent(), x.r.files), (0, 2));
	assert_eq!(x.r.bytes, 9 * MIB as u64 + 3);
	for f in ["Game/small", "Game/big"] {
		assert_same_time(&r.dst(f), &r.src(f));
	}
}

#[test]
fn unchanged_blocks_of_a_large_file_are_not_sent() {
	let block = BLOCK as usize;
	let old = noise(5 * block + 1000, 1);
	let mut middle = old.clone();
	middle[2 * block + 7] ^= 1;
	let mut ends = old.clone();
	ends[0] ^= 1;
	ends[5 * block + 3] ^= 1;
	let longer = [&old[..], &noise(block, 2)].concat();
	for (i, (new, sent)) in [
		(middle, block),
		(ends, block + 1000),
		(longer, block + 1000),
		(old[..3 * block + 5].to_vec(), 0),
		(old[..2 * block].to_vec(), 0),
		(noise(5 * block + 1000, 3), 5 * block + 1000),
	]
	.into_iter()
	.enumerate()
	{
		let r = Rig::new(&format!("up-delta{i}"));
		r.both("Game/data.pak", &old);
		put(&r.src("Game/data.pak"), &new);
		// Not the time of the old one by chance.
		set_time(&r.src("Game/data.pak"), SystemTime::now());
		let x = r.update();
		assert!(get(&r.dst("Game/data.pak")) == new, "case {i}");
		assert_eq!((r.sent(), x.r.bytes), (sent, new.len() as u64), "case {i}");
	}
}

/// Whenever the link breaks, each file is the old one or the new one, and the rest follows later.
#[test]
fn an_interrupted_update_leaves_whole_files_and_goes_on() {
	let block = BLOCK as usize;
	let old = noise(6 * block, 1);
	let mut new = old.clone();
	for b in [1, 3, 5] {
		new[b * block] ^= 1;
	}
	for cut in [0, 100_000, 5 * MIB, 9 * MIB] {
		let mut r = Rig::new(&format!("up-cut{cut}"));
		r.both("Game/a", b"old");
		r.both("Game/b.pak", &old);
		r.both("Game/c", b"old");
		put(&r.src("Game/a"), b"new!");
		put(&r.src("Game/b.pak"), &new);
		put(&r.src("Game/c"), b"new!");
		r.cut = Some(cut as u64);
		let x = r.run(Existing::Update);
		assert_eq!(x.r.state, State::Paused(Reason::Disconnected));
		let there = tree(&r.dst("Game"));
		assert!(there["b.pak"] == old && there["c"] == b"old");
		assert!([&b"old"[..], b"new!"].contains(&&there["a"][..]));
		let before = r.sent();
		// Asked or not: it goes on as it began.
		r.cut = None;
		let x = r.run(Existing::Ask);
		assert_eq!(x.rx, End::Done, "{:?}", x.r);
		assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));
		// 4 MB may be under way when it breaks, and the block it was in starts again.
		let twice = before + r.sent() - (3 * block + 8);
		assert!(twice <= 9 * MIB, "cut at {cut}: {twice} sent twice");
		assert!(cut < 9 * MIB || r.sent() <= 2 * block + 4, "goes on");
	}
}

#[test]
fn what_is_in_the_way_stays_and_is_reported() {
	let r = Rig::new("up-way");
	put(&r.src("Game/file"), b"new");
	put(&r.src("Game/dir/x"), b"new");
	put(&r.src("Game/ok"), b"new");
	put(&r.dst("Game/file/inside"), b"mine");
	put(&r.dst("Game/dir"), b"mine");
	let x = r.update();
	let way = |p| (p, Reason::DiskError, Some(Obstacle::InTheWay));
	assert_eq!(
		problems(&x.r),
		[way("Game/dir"), way("Game/dir/x"), way("Game/file")]
	);
	assert_eq!(get(&r.dst("Game/file/inside")), b"mine");
	assert_eq!(get(&r.dst("Game/dir")), b"mine");
	assert_eq!(get(&r.dst("Game/ok")), b"new");
	assert_eq!(x.r.files, 1);

	// A file where the folder itself belongs: nothing to update, so a new copy beside it.
	let r = Rig::new("up-way2");
	put(&r.src("Game/x"), b"new");
	put(&r.dst("Game"), b"mine");
	let x = r.run(Existing::Ask);
	assert_eq!(x.r.saved_as(), Some(&*r.dst("Game (1)")));
	assert_eq!(get(&r.dst("Game")), b"mine");
}

#[cfg(unix)]
#[test]
fn links_in_the_folder_are_never_followed() {
	use std::os::unix::fs::symlink;
	let r = Rig::new("up-link");
	let out = r.dir.join("outside");
	put(&out.join("x"), b"mine");
	put(&r.src("Game/dir/x"), b"new");
	put(&r.src("Game/dir/y"), b"new");
	put(&r.src("Game/file"), b"new");
	put(&r.src("Game/dangling"), b"new");
	std::fs::create_dir_all(r.dst("Game")).unwrap();
	symlink(&out, r.dst("Game/dir")).unwrap();
	symlink(out.join("x"), r.dst("Game/file")).unwrap();
	symlink(out.join("not there"), r.dst("Game/dangling")).unwrap();
	let x = r.update();
	assert_eq!((x.r.problem_count, x.r.files), (5, 0));
	assert!(x
		.r
		.problems
		.iter()
		.all(|p| p.obstacle == Some(Obstacle::InTheWay)));
	assert_eq!(tree(&out).len(), 1);
	assert_eq!(get(&out.join("x")), b"mine");
	assert!(r.dst("Game/file").is_symlink() && r.dst("Game/dir").is_symlink());

	// The folder itself is a link: a new copy.
	let r = Rig::new("up-link2");
	let out = r.dir.join("outside");
	put(&out.join("x"), b"mine");
	put(&r.src("Game/x"), b"new");
	symlink(&out, r.dst("Game")).unwrap();
	let x = r.run(Existing::Update);
	assert_eq!(x.r.saved_as(), Some(&*r.dst("Game (1)")));
	assert_eq!(get(&out.join("x")), b"mine");

	// A folder is swapped for a link while a file for it is on its way.
	let mut r = Rig::new("up-link3");
	let out = r.dir.join("outside");
	put(&out.join("x"), b"mine");
	r.both("Game/dir/x", b"old");
	put(&r.src("Game/dir/x"), b"new!");
	let (dir, once, o) = (r.dst("Game/dir"), AtomicBool::new(true), out.clone());
	r.config.before_write = Some(Arc::new(move |_| {
		if once.swap(false, SeqCst) {
			std::fs::rename(&dir, dir.with_extension("moved"))?;
			symlink(&o, &dir)?;
		}
		Ok(())
	}));
	let x = r.update();
	assert_eq!(x.r.problems[0].obstacle, Some(Obstacle::InTheWay));
	assert_eq!(tree(&out).len(), 1);
	assert_eq!(get(&out.join("x")), b"mine");
}

#[test]
fn read_only_files_stay_and_same_ones_are_no_problem() {
	let r = Rig::new("up-ro");
	for f in ["same", "touched", "big touched", "changed", "big", "longer"] {
		let data = noise(if f.starts_with("big") { 9 * MIB } else { 10 }, 1);
		r.both(&format!("Game/{f}"), &data);
	}
	let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
	set_time(&r.dst("Game/touched"), old);
	set_time(&r.dst("Game/big touched"), old);
	put(&r.src("Game/changed"), &noise(10, 2));
	put(&r.src("Game/big"), &noise(9 * MIB, 2));
	put(&r.src("Game/longer"), &noise(11, 2));
	for f in ["changed", "big", "longer"] {
		set_time(
			&r.src(&format!("Game/{f}")),
			SystemTime::now() + Duration::from_secs(5),
		);
	}
	let set = |on| {
		for f in std::fs::read_dir(r.dst("Game")).unwrap().flatten() {
			let mut p = f.metadata().unwrap().permissions();
			#[allow(clippy::permissions_set_readonly_false)]
			p.set_readonly(on);
			std::fs::set_permissions(f.path(), p).unwrap();
		}
	};
	set(true);
	let before = tree(&r.dst("Game"));
	let x = r.update();
	let ro = |p| (p, Reason::DiskError, Some(Obstacle::ReadOnly));
	assert_eq!(
		problems(&x.r),
		[ro("Game/big"), ro("Game/changed"), ro("Game/longer")]
	);
	assert_eq!((r.sent(), x.r.files), (0, 3));
	assert!(tree(&r.dst("Game")) == before);
	set(false);
}

/// Windows refuses to replace a file that a program holds.
#[test]
fn a_file_in_use_is_left_and_the_rest_goes_on() {
	let mut r = Rig::new("up-use");
	for f in ["a", "game.exe", "z"] {
		r.both(&format!("Game/{f}"), b"old");
		put(&r.src(&format!("Game/{f}")), b"new!");
	}
	r.config.before_replace = Some(Arc::new(|p| {
		if p.ends_with("game.exe") {
			return Err(ErrorKind::ResourceBusy.into());
		}
		Ok(())
	}));
	let x = r.update();
	assert_eq!(
		problems(&x.s),
		[("Game/game.exe", Reason::DiskError, Some(Obstacle::InUse))]
	);
	assert_eq!((x.r.files, x.r.bytes), (2, 8));
	assert_eq!(get(&r.dst("Game/game.exe")), b"old");
	assert_eq!(get(&r.dst("Game/z")), b"new!");
	// Closed now; only that one is sent.
	r.config.before_replace = None;
	r.id = new_id();
	r.update();
	assert_eq!(r.sent(), 4);
	assert_eq!(get(&r.dst("Game/game.exe")), b"new!");
}

/// The app is asked about every path, with the name the file really has.
#[test]
fn private_paths_are_not_touched() {
	let mut r = Rig::new("up-private");
	put(&r.dst("Game/.ssh/keys"), b"mine");
	put(&r.dst("Game/config"), b"mine");
	put(&r.src("Game/.ssh/keys"), b"evil");
	put(&r.src("Game/.ssh/more"), b"evil");
	put(&r.src("Game/config"), b"evil");
	put(&r.src("Game/not there yet"), b"evil");
	put(&r.src("Game/ok"), b"fine");
	let asked = Arc::new(Mutex::new(Vec::new()));
	let (a, root) = (asked.clone(), r.dir.join("target"));
	r.config.overwrite = Some(Arc::new(move |p| {
		let rel = p
			.strip_prefix(&root)
			.expect("below the target")
			.to_path_buf();
		a.lock().unwrap().push(rel.clone());
		let private = ["Game/.ssh", "Game/config", "Game/not there yet"];
		!private.iter().any(|x| rel.starts_with(x))
	}));
	let x = r.update();
	let no = |p| (p, Reason::Refused, None);
	assert_eq!(
		problems(&x.r),
		[
			no("Game/.ssh"),
			no("Game/.ssh/keys"),
			no("Game/.ssh/more"),
			no("Game/config"),
			no("Game/not there yet")
		]
	);
	assert_eq!(r.sent(), 4);
	assert_eq!(get(&r.dst("Game/config")), b"mine");
	assert_eq!(tree(&r.dst("Game/.ssh")).len(), 1);
	assert!(!r.dst("Game/not there yet").exists());
	assert!(asked.lock().unwrap().contains(&"Game/ok".into()));
}

/// The host's app stops allowing updates while one is unfinished.
#[test]
fn an_update_does_not_outlive_the_permission() {
	let mut r = Rig::new("up-revoke");
	r.both("Game/a", &noise(9 * MIB, 1));
	put(&r.src("Game/a"), &noise(9 * MIB, 2));
	r.cut = Some(5 * MIB as u64);
	r.run(Existing::Update);
	(r.cut, r.config.overwrite) = (None, None);
	let x = r.run(Existing::Update);
	assert_eq!(x.r.state, State::Failed(Reason::Refused));
	assert!(get(&r.dst("Game/a")) == noise(9 * MIB, 1));
	assert_eq!(tree(&r.dst("")).len(), 2, "no partial file");
}

/// Names that are one and the same on the target.
#[test]
fn two_names_for_one_file_do_not_replace_each_other() {
	let mut r = Rig::new("up-collide");
	std::fs::create_dir_all(r.dst("Game")).unwrap();
	let a = r.src("Game/a\\b");
	if cfg!(windows) || std::fs::write(&a, b"one").is_err() {
		return;
	}
	put(&r.src("Game/a_b"), b"two");
	put(&r.dst("Game/a_b (1)"), b"mine");
	for round in 0..3 {
		r.update();
		let t = tree(&r.dst("Game"));
		let mut v: Vec<_> = t.values().map(|v| &v[..]).collect();
		v.sort();
		assert_eq!(v, [&b"mine"[..], b"one", b"two"], "round {round}: {t:?}");
		assert_eq!(r.sent(), if round == 0 { 6 } else { 0 });
		r.id = new_id();
	}
}

#[test]
fn a_name_in_another_case() {
	let mut r = Rig::new("up-case");
	put(&r.dst("Game/Data/Save.TXT"), b"old");
	put(&r.src("Game/data/save.txt"), b"new!");
	let ignores = r.dst("GAME").exists();
	let seen = Arc::new(Mutex::new(Vec::new()));
	let s = seen.clone();
	r.config.overwrite = Some(Arc::new(move |p| {
		s.lock().unwrap().push(p.to_path_buf());
		true
	}));
	r.update();
	let t = tree(&r.dst("Game"));
	if ignores {
		assert_eq!(t.len(), 2, "{t:?}");
		assert_eq!(get(&r.dst("Game/Data/Save.TXT")), b"new!");
		assert!(
			seen.lock().unwrap().contains(&r.dst("Game/Data/Save.TXT")),
			"asked with the real name"
		);
	} else {
		assert_eq!(t["Data/Save.TXT"], b"old");
		assert_eq!(t["data/save.txt"], b"new!");
	}
}

#[test]
fn a_full_disk_leaves_the_old_file_and_goes_on_later() {
	let mut r = Rig::new("up-full");
	let old = noise(9 * MIB, 1);
	r.both("Game/a.pak", &old);
	put(&r.src("Game/a.pak"), &noise(9 * MIB, 2));
	let room = Arc::new(AtomicU64::new(5 * MIB as u64));
	let left = room.clone();
	r.config.before_write = Some(Arc::new(move |w| {
		let l = left.load(SeqCst).checked_sub(w.len);
		left.store(l.ok_or(Reason::NoSpace)?, SeqCst);
		Ok(())
	}));
	let x = r.run(Existing::Update);
	assert_eq!(x.r.state, State::Paused(Reason::NoSpace));
	assert!(get(&r.dst("Game/a.pak")) == old);
	room.store(u64::MAX, SeqCst);
	r.update();
	assert_eq!(r.sent(), 5 * MIB, "the first block is there");
	assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));

	// There is no room for the folder, but for what changed: that must not be refused.
	let mut r = Rig::new("up-full2");
	r.both("Game/a.pak", &old);
	put(&r.src("Game/b"), b"new");
	r.config.free_space = Arc::new(|_| Some(receiver::SPARE + MIB as u64));
	r.update();
	assert_eq!(r.sent(), 3);
}

/// The file that is there is written to while its unchanged blocks are taken over.
#[test]
fn an_old_file_that_changes_meanwhile_is_not_mixed_in() {
	let mut r = Rig::new("up-race");
	let old = noise(12 * MIB, 1);
	let mut new = old.clone();
	new[9 * MIB] ^= 1;
	r.both("Game/a.pak", &old);
	put(&r.src("Game/a.pak"), &new);
	let (p, once) = (r.dst("Game/a.pak"), AtomicBool::new(true));
	// Before the first block is copied from it: the second one is not what was compared.
	r.config.before_write = Some(Arc::new(move |w| {
		if w.len > 0 && once.swap(false, SeqCst) {
			let mut f = std::fs::File::options().write(true).open(&p)?;
			f.seek(SeekFrom::Start(5 * MIB as u64))?;
			f.write_all(b"game")?;
		}
		Ok(())
	}));
	let x = r.update();
	assert_eq!(problems(&x.r), [("Game/a.pak", Reason::Changed, None)]);
	let mut mine = old.clone();
	mine[5 * MIB..5 * MIB + 4].copy_from_slice(b"game");
	assert!(get(&r.dst("Game/a.pak")) == mine, "left as it is");
	r.id = new_id();
	r.update();
	assert!(get(&r.dst("Game/a.pak")) == new);
}

#[cfg(unix)]
#[test]
fn who_may_use_a_file_stays() {
	use std::os::unix::fs::PermissionsExt;
	let r = Rig::new("up-mode");
	r.both("Game/a", b"old");
	put(&r.src("Game/a"), b"new!");
	std::fs::set_permissions(r.dst("Game/a"), PermissionsExt::from_mode(0o600)).unwrap();
	std::fs::set_permissions(r.src("Game/a"), PermissionsExt::from_mode(0o755)).unwrap();
	r.update();
	let m = std::fs::metadata(r.dst("Game/a")).unwrap();
	assert_eq!(m.permissions().mode() & 0o777, 0o700);
}

/// Several sources: one answer for all folders, and single files get their numbers.
#[test]
fn several_sources_at_once() {
	let r = Rig::new("up-many");
	r.both("Game/a", b"same");
	put(&r.src("Mods/m"), b"new");
	put(&r.dst("Mods/n"), b"mine");
	put(&r.src("New/x"), b"new");
	put(&r.src("save"), b"theirs");
	put(&r.dst("save"), b"mine");
	let all = || {
		["Game", "Mods", "New", "save"]
			.map(|n| Source::path(r.src(n)))
			.to_vec()
	};
	let x = r.run_from(all(), Existing::Ask);
	assert_eq!(x.s.question.clone().unwrap().folders, ["Game", "Mods"]);
	let x = r.run_from(all(), Existing::Update);
	assert_eq!(x.rx, End::Done);
	let names: Vec<_> = tree(&r.dir.join("target")).into_keys().collect();
	assert_eq!(
		names,
		["Game/", "Game/a", "Mods/", "Mods/m", "Mods/n", "New/", "New/x", "save", "save (1)"]
	);
}

/// A receiver that is fed by hand, to do things between two records.
struct Live {
	input: std_mpsc::Sender<Vec<u8>>,
	out: tokio::sync::mpsc::Receiver<Vec<u8>>,
	last: Arc<Mutex<Option<Status>>>,
	thread: std::thread::JoinHandle<End>,
}

impl Live {
	/// An update of `Game` in the rig's target.
	fn new(r: &Rig, now: i64) -> Self {
		Self::start(r, now, true)
	}

	fn start(r: &Rig, now: i64, modern: bool) -> Self {
		let mut config = r.config.clone();
		let last = Arc::new(Mutex::new(None));
		let l = last.clone();
		config.on_status = Arc::new(move |s| *l.lock().unwrap() = Some(s));
		let (out, taken) = tokio::sync::mpsc::channel(10_000);
		let (input, input_rx) = std_mpsc::channel();
		let port = Port {
			out,
			input: input_rx,
			used: Arc::default(),
			wake: Arc::default(),
			stop: Arc::default(),
			records: Records::default(),
		};
		let inc = Incoming {
			peer: "aa".into(),
			id: r.id.clone(),
			name: "Game".into(),
			dest: String::new(),
			folder: true,
			into: None,
			wanted: None,
			existing: Some(Existing::Update),
			modern,
			folders: vec!["Game".into()],
			now,
		};
		Self {
			input,
			out: taken,
			last,
			thread: std::thread::spawn(move || receiver::run(port, inc, config)),
		}
	}

	fn send(&self, r: Record) {
		self.input.send(r.encode()).unwrap();
	}

	fn control(&self, c: Control) {
		self.send(Record::Control(c));
	}

	/// The next answer that is not about the progress.
	fn answer(&mut self) -> Option<Control> {
		loop {
			let mut r = Records::default();
			r.push(&self.out.blocking_recv()?);
			match r.next().unwrap() {
				Some(Record::Control(Control::Progress { .. })) => {}
				Some(Record::Control(c)) => return Some(c),
				r => panic!("{r:?}"),
			}
		}
	}

	fn finish(self) -> (End, Status) {
		self.control(Control::Finish { links: 0 });
		drop(self.input);
		let end = self.thread.join().unwrap();
		let s = self.last.lock().unwrap().take().unwrap();
		(end, s)
	}
}

fn entry(path: &str, size: usize, mtime: i64) -> Control {
	Control::Entry(wire::Entry {
		path: path.into(),
		size: size as u64,
		mtime,
		..wire::Entry::default()
	})
}

/// The target is written to after it was compared. It must not get the source's time: from then
/// on it would pass for the same file.
#[test]
fn a_file_written_to_after_the_comparison_is_not_the_same() {
	for (size, same_bytes) in [(1000, false), (9 * MIB, false), (9 * MIB, true)] {
		let r = Rig::new("up-late");
		let data = noise(size, 1);
		put(&r.dst("Game/a"), &data);
		let mut l = Live::new(&r, 0);
		assert_eq!(l.answer(), Some(Control::Accept { update: true }));
		l.control(entry("Game/a", size, 1_000_000_000_000));
		let small = size as u64 <= BLOCK;
		assert!(matches!(l.answer(), Some(Control::Want { old, .. }) if old == size as u64));
		l.control(Control::Begin {
			from: 0,
			compare: 1,
		});
		let blocks = (size as u64).div_ceil(BLOCK);
		for _ in 0..blocks {
			if !small {
				assert!(matches!(l.answer(), Some(Control::Sum { of: 1, .. })));
			}
		}
		std::thread::sleep(Duration::from_millis(30));
		let mut mine = data.clone();
		if !same_bytes {
			mine[10] ^= 1;
		}
		put(&r.dst("Game/a"), &mine);
		for _ in 0..blocks {
			l.control(Control::Same {});
		}
		l.control(Control::End {
			ok: true,
			differs: false,
		});
		let (end, s) = l.finish();
		assert_eq!(end, End::Done);
		assert!(get(&r.dst("Game/a")) == mine);
		if same_bytes {
			assert_eq!((s.files, problems(&s)), (1, vec![]));
		} else {
			assert_eq!(problems(&s), [("Game/a", Reason::Changed, None)]);
			assert_ne!(time(&r.dst("Game/a")), 1_000_000_000_000);
		}
	}
}

/// What this transfer saved may be another file when it goes on: somebody wrote to it, or the
/// machine lost power and the old file is back.
#[test]
fn a_file_saved_before_the_break_is_looked_at_again() {
	let mut r = Rig::new("up-trust");
	put(&r.src("Game/a"), &noise(1000, 1));
	put(&r.src("Game/b"), &noise(9 * MIB, 2));
	put(&r.dst("Game/a"), &noise(1000, 3));
	r.cut = Some(5 * MIB as u64);
	r.run(Existing::Update);
	assert!(get(&r.dst("Game/a")) == noise(1000, 1), "saved");
	put(&r.dst("Game/a"), &noise(1000, 3));
	r.cut = None;
	r.update();
	assert!(get(&r.dst("Game/a")) == noise(1000, 1));
}

/// Times from a hostile sender.
#[test]
fn absurd_times_are_harmless() {
	let r = Rig::new("up-times");
	put(&r.dst("Game/a"), b"mine");
	let mut l = Live::new(&r, 1);
	assert_eq!(l.answer(), Some(Control::Accept { update: true }));
	let here = time(&r.dst("Game/a"));
	for (mtime, changed) in [(i64::MIN, 0), (here, i64::MAX), (i64::MAX, i64::MIN)] {
		l.control(Control::Entry(wire::Entry {
			path: "Game/a".into(),
			size: 4,
			mtime,
			changed,
			..wire::Entry::default()
		}));
		assert!(matches!(l.answer(), Some(Control::Want { .. })), "{mtime}");
	}
}

/// A peer that names one folder thousands of times does not fill the memory or the prompt.
#[test]
fn a_folder_is_asked_about_once() {
	let r = Rig::new("up-dup");
	put(&r.dst("Game/a"), b"mine");
	let port = {
		let (out, _keep) = tokio::sync::mpsc::channel(8);
		let (input, input_rx) = std_mpsc::channel();
		drop(input);
		Port {
			out,
			input: input_rx,
			used: Arc::default(),
			wake: Arc::default(),
			stop: Arc::default(),
			records: Records::default(),
		}
	};
	let inc = Incoming {
		peer: "aa".into(),
		id: r.id.clone(),
		name: "Game".into(),
		dest: String::new(),
		folder: true,
		into: Some(r.dir.join("target")),
		wanted: Some("Game".into()),
		existing: Some(Existing::Ask),
		modern: true,
		folders: vec!["Game".into(); 5000],
		now: 0,
	};
	let end = receiver::run(port, inc, r.config.clone());
	assert!(matches!(end, End::Asked { .. }), "{end:?}");
	let q = work::Asked::take("aa", &r.id).unwrap().question;
	assert_eq!(q.folders, ["Game"]);
}

/// Something takes a file's place in the last moment: it is not replaced unseen.
#[cfg(unix)]
#[test]
fn what_appears_in_the_last_moment_stays() {
	for link in [true, false] {
		let mut r = Rig::new("up-moment");
		put(&r.src("Game/a"), b"theirs");
		put(&r.dst("Game/keep"), b"");
		let out = r.dir.join("outside");
		put(&out, b"outside");
		r.config.before_replace = Some(Arc::new(move |p| {
			if link {
				std::os::unix::fs::symlink(&out, p)
			} else {
				std::fs::create_dir(p)
			}
		}));
		let x = r.update();
		let way = Some(Obstacle::InTheWay);
		assert_eq!(problems(&x.r), [("Game/a", Reason::DiskError, way)]);
		let m = std::fs::symlink_metadata(r.dst("Game/a")).unwrap();
		assert_eq!((m.is_symlink(), m.is_dir()), (link, !link));
		assert_eq!(get(&r.dir.join("outside")), b"outside");
	}
}

/// Two devices update one folder at the same time: whole files of one or the other, and nobody is
/// told about obstacles that are none.
#[test]
fn two_updates_of_one_folder() {
	let a = Rig::new("up-two-a");
	let mut b = Rig::new("up-two-b");
	let target = a.dir.join("target");
	b.config.accept = Arc::new(move |_| Ok(target.clone().into()));
	put(&a.dst("Game/mine"), b"mine");
	for i in 0..300 {
		for (r, seed) in [(&a, 1), (&b, 2)] {
			put(&r.src(&format!("Game/d{i}/x")), &noise(3000 + i, seed));
		}
	}
	let (x, y) = std::thread::scope(|s| {
		let x = s.spawn(|| a.run(Existing::Update));
		let y = b.run(Existing::Update);
		(x.join().unwrap(), y)
	});
	for r in [&x, &y] {
		assert_eq!((r.tx, r.rx), (End::Done, End::Done));
		assert_eq!((problems(&r.r), r.r.files), (vec![], 300));
	}
	for i in 0..300 {
		let got = get(&a.dst(&format!("Game/d{i}/x")));
		assert!([1, 2].iter().any(|s| got == noise(3000 + i, *s)), "{i}");
	}
	assert_eq!(get(&a.dst("Game/mine")), b"mine");
}

/// A finished update is no permission for another one under its id.
#[test]
fn a_finished_update_asks_the_app_again() {
	let mut r = Rig::new("up-ended");
	r.both("Game/a", b"old");
	put(&r.src("Game/a"), b"new!");
	r.update();
	put(&r.src("Game/a"), b"newer");
	r.config.accept = accept_requested();
	let x = r.run(Existing::Update);
	assert_eq!(x.r.state, State::Failed(Reason::Refused));
	assert_eq!(get(&r.dst("Game/a")), b"new!");
	// Fetched: it goes where it was fetched to, and nobody has to be asked.
	r.fetch = true;
	r.update();
	assert_eq!(get(&r.dst("Game/a")), b"newer");
}

/// Where the app says which permissions files get, replaced ones get them as well.
#[cfg(unix)]
#[test]
fn a_file_mode_counts_for_replaced_files_too() {
	use std::os::unix::fs::PermissionsExt;
	let mut r = Rig::new("up-mode2");
	r.config.file_mode = Some(0o755);
	r.both("Game/a", b"old");
	put(&r.src("Game/a"), b"new!");
	put(&r.src("Game/b"), b"new");
	std::fs::set_permissions(r.dst("Game/a"), PermissionsExt::from_mode(0o600)).unwrap();
	r.update();
	for f in ["Game/a", "Game/b"] {
		let m = std::fs::metadata(r.dst(f)).unwrap();
		assert_eq!(m.permissions().mode() & 0o777, 0o755, "{f}");
	}
}

/// A game save has a fixed size, and both sides saved at the same moment: an equal or nearly equal
/// time proves nothing, on a disk that keeps exact times and on others.
#[test]
fn files_written_at_the_same_moment_are_compared() {
	for (i, step) in [1, 10, 2000].into_iter().enumerate() {
		let mut r = Rig::new(&format!("up-moment{i}"));
		r.config.coarse = Some(step);
		for (name, len) in [("save", 10), ("big", 9 * MIB)] {
			let p = format!("Game/{name}");
			put(&r.src(&p), &noise(len, 1));
			put(&r.dst(&p), &noise(len, 2));
			let t = (time(&r.src(&p)) / step * step) as u64;
			let t = SystemTime::UNIX_EPOCH + Duration::from_millis(t);
			set_time(&r.dst(&p), t);
		}
		let x = r.update();
		assert!(tree(&r.src("Game")) == tree(&r.dst("Game")), "{step} ms");
		assert_eq!((x.r.files, x.r.problem_count), (2, 0));
	}
}

/// As written by the programs themselves, without any help.
#[test]
fn saves_written_one_after_the_other() {
	let r = Rig::new("up-saves");
	for i in 0..100 {
		put(&r.src(&format!("Game/{i}")), &noise(10, i));
		put(&r.dst(&format!("Game/{i}")), &noise(10, i + 1000));
	}
	r.update();
	assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));
}

/// A drive with coarse times: what did not change is read, and not sent.
#[test]
fn a_coarse_clock_does_not_send_everything_again() {
	let mut r = Rig::new("up-coarse");
	r.config.coarse = Some(2000);
	for i in 0..300 {
		let p = format!("Game/{}/{i}", i % 7);
		r.both(&p, &noise(1000 + i, i as u64));
		let t = Duration::from_secs(1_000_000_000 + 2 * i as u64);
		set_time(
			&r.src(&p),
			SystemTime::UNIX_EPOCH + t + Duration::from_millis(1234),
		);
		set_time(&r.dst(&p), SystemTime::UNIX_EPOCH + t);
	}
	put(&r.src("Game/3/3"), &noise(1003, 99));
	let t = std::fs::metadata(r.dst("Game/3/3")).unwrap().modified();
	set_time(&r.src("Game/3/3"), t.unwrap() + Duration::from_millis(700));
	let x = r.update();
	assert_eq!((r.sent(), x.r.files), (1003, 300));
	assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));
}

/// The sender knows no change times (exFAT, an app's own files): the time alone has to look like
/// one that a copy was given. One from before updates cannot compare; nothing is sent for nothing.
#[test]
fn a_time_nobody_set_is_not_trusted() {
	for modern in [true, false] {
		for (nanos, coarse, off, asks) in [
			(0, 1, 0, false),
			(1, 1, 0, modern),
			(0, 10, 7, modern),
			(0, 2000, 7, true),
			(0, 1, 7, true),
			// Whoever writes there leaves such a time.
			(0, 10, 0, modern),
			(0, 2000, 0, modern),
		] {
			let mut r = Rig::new("up-unset");
			r.config.coarse = Some(coarse);
			put(&r.dst("Game/a"), b"mine");
			let t = Duration::new(1_000_000_000, nanos);
			set_time(&r.dst("Game/a"), SystemTime::UNIX_EPOCH + t);
			// (Windows keeps 100 ns.)
			let set = std::fs::metadata(r.dst("Game/a"))
				.unwrap()
				.modified()
				.unwrap();
			if nanos > 0 && set == SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000) {
				continue;
			}
			let mut l = Live::start(&r, 0, modern);
			assert_eq!(l.answer(), Some(Control::Accept { update: true }));
			l.control(entry("Game/a", 4, 1_000_000_000_000 + off));
			let a = l.answer().unwrap();
			let what = format!("{modern} {nanos} {coarse} {off}: {a:?}");
			match a {
				Control::Skip { problem: None, .. } => assert!(!asks, "{what}"),
				Control::Want { old, .. } => {
					assert!(asks && (old == 4) == modern, "{what}");
				}
				_ => panic!("{what}"),
			}
		}
	}
}

/// `a_b (1)` has the size and nearly the time of a file that would get this name. Whose it is
/// cannot be told, so it is not replaced.
#[test]
fn a_numbered_file_that_only_looks_like_ours_stays() {
	let mut r = Rig::new("up-guess");
	r.config.coarse = Some(2000);
	let a = r.src("Game/a\\b");
	if cfg!(windows) || std::fs::write(&a, b"one").is_err() {
		return;
	}
	put(&r.src("Game/a_b"), b"two!");
	put(&r.dst("Game/a_b (1)"), b"mine");
	let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
	set_time(&r.src("Game/a_b"), t + Duration::from_millis(700));
	set_time(&r.dst("Game/a_b (1)"), t);
	let x = r.update();
	let way = Some(Obstacle::InTheWay);
	assert_eq!(problems(&x.r), [("Game/a_b", Reason::DiskError, way)]);
	assert_eq!(get(&r.dst("Game/a_b (1)")), b"mine");
	assert_eq!(get(&r.dst("Game/a_b")), b"one");
}

/// Offering one file again and again makes the target read it a few times, not for ever.
#[test]
fn a_sender_that_asks_for_the_same_comparison_for_ever() {
	for size in [1000, 9 * MIB] {
		let r = Rig::new("up-hostile");
		put(&r.dst("Game/a"), &noise(size, 1));
		let mut l = Live::new(&r, 0);
		assert_eq!(l.answer(), Some(Control::Accept { update: true }));
		let mut wanted = 0;
		for i in 0..1000 {
			let e = entry("Game/a", size, 1_000_000_000_000 + i);
			if l.input.send(Record::Control(e).encode()).is_err() {
				break;
			}
			let mut a = l.answer();
			while matches!(a, Some(Control::Sum { .. })) {
				a = l.answer();
			}
			match a {
				Some(Control::Want { .. }) => wanted += 1,
				None => break,
				a => panic!("{a:?}"),
			}
			let begin = Control::Begin {
				from: 0,
				compare: i as u32 + 1,
			};
			let end = Control::End {
				ok: false,
				differs: false,
			};
			for c in [begin, end] {
				let _ = l.input.send(Record::Control(c).encode());
			}
		}
		assert!((3..=20).contains(&wanted), "{size}: {wanted}");
		assert_eq!(l.thread.join().unwrap(), End::Stopped(Reason::Protocol));
	}
}

/// How long a look at a folder takes in which nothing changed. `PULSAR_TARGET`: a folder on the
/// disk to measure (FAT, exFAT); the source is in `TMPDIR`.
#[ignore = "a measurement: --release --ignored --nocapture measure_update"]
#[test]
fn measure_update() {
	let mut r = Rig::new("up-measure");
	let target = std::env::var_os("PULSAR_TARGET").map_or(r.dir.join("target"), PathBuf::from);
	std::fs::create_dir_all(target.join("Game")).unwrap();
	let to = target.clone();
	r.config.accept = Arc::new(move |_| Ok(to.clone().into()));
	let mut bytes = 0;
	for i in 0..20_003 {
		let len = if i < 20_000 { i * 7919 % 40_000 } else { 300 * MIB };
		bytes += len;
		let p = r.src(&format!("Game/{}/{i}", i % 97));
		put(&p, &noise(len, i as u64));
		let t = Duration::from_millis(1_600_000_000_000 + i as u64 * 12_347);
		set_time(&p, SystemTime::UNIX_EPOCH + t);
	}
	// Older than any doubt about the same moment.
	std::thread::sleep(Duration::from_secs(4));
	let step = super::existing::time_step(&target);
	for what in ["copy", "unchanged", "unchanged again"] {
		r.id = new_id();
		let t = std::time::Instant::now();
		let x = r.run(Existing::Update);
		assert_eq!((x.rx, x.r.problem_count), (End::Done, 0));
		eprintln!(
			"times of {step} ms, {} files, {} MB: {what} in {:.1?}, {} bytes sent",
			x.r.files,
			bytes / 1_000_000,
			t.elapsed(),
			r.sent()
		);
	}
	std::fs::remove_dir_all(target.join("Game")).unwrap();
}
