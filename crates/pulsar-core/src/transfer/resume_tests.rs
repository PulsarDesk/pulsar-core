//! Going on with a copy whose target lost what was written last: a drive that was pulled out, a
//! power cut. Sender against receiver, without a network.

use super::update_tests::{get, noise, put, set_time, tree, Rig};
use super::work::End;
use super::*;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

const MIB: usize = 1 << 20;

/// The partial file of a transfer.
fn part(r: &Rig) -> PathBuf {
	let mut parts = std::fs::read_dir(r.dir.join("target"))
		.unwrap()
		.flatten()
		.map(|e| e.path())
		.filter(|p| p.extension().is_some_and(|e| e == "part"));
	parts.next().expect("a partial file")
}

/// What a lost write leaves: the length is there, the data is not.
fn lose(p: &Path, from: usize) {
	let mut data = get(p);
	data[from..].fill(0);
	std::fs::write(p, data).unwrap();
}

/// The app was never restarted, only the drive was away.
#[test]
fn a_drive_that_lost_its_last_blocks() {
	let mut r = Rig::new("re-lost");
	put(&r.src("Game/big"), &noise(40 * MIB, 1));
	r.cut = Some(30 * MIB as u64);
	assert_eq!(
		r.run(Existing::NewCopy).rx,
		End::Stopped(Reason::Disconnected)
	);
	let part = part(&r);
	lose(&part, 13 * MIB);
	r.cut = None;
	assert_eq!(r.run(Existing::NewCopy).rx, End::Done);
	assert!(get(&r.dst("Game/big")) == get(&r.src("Game/big")));
	assert!(r.sent() <= 28 * MIB, "only what was lost is sent again");
}

/// Small files too, and here the app knows nothing of it either.
#[test]
fn a_drive_that_lost_small_files() {
	let mut r = Rig::new("re-small");
	for i in 0..60 {
		put(&r.src(&format!("Game/{i:02}")), &noise(200_000, i));
	}
	r.cut = Some(8_000_000);
	assert_eq!(
		r.run(Existing::NewCopy).rx,
		End::Stopped(Reason::Disconnected)
	);
	let saved = tree(&r.dst("Game"));
	assert!(saved.len() > 20);
	for name in saved.keys().skip(3).step_by(4) {
		lose(&r.dst("Game").join(name), 0);
	}
	r.cut = None;
	assert_eq!(r.run(Existing::NewCopy).rx, End::Done);
	assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));
	assert!(r.sent() < 9_000_000, "what is there is not sent again");
}

/// What the app was asked: where, and what for.
type Asked = Arc<std::sync::Mutex<Vec<Offer>>>;

/// The app is asked each time, with what it said last, and may say another place.
#[test]
fn the_app_is_asked_where_each_time_it_goes_on() {
	let mut r = Rig::new("re-ask");
	put(&r.src("Game/a"), b"first");
	put(&r.src("Game/big"), &noise(20 * MIB, 1));
	let asked = Asked::default();
	let (seen, target) = (asked.clone(), r.dir.join("target"));
	r.config.accept = Arc::new(move |o| {
		seen.lock().unwrap().push(o.clone());
		Ok(o.target.clone().unwrap_or(Target {
			folder: target.clone(),
			note: "drive 7".into(),
		}))
	});
	r.cut = Some(12 * MIB as u64);
	r.run(Existing::NewCopy);
	r.cut = Some(5 * MIB as u64);
	r.run(Existing::NewCopy);
	{
		let a = asked.lock().unwrap();
		assert_eq!((a.len(), a[0].going_on, &a[0].target), (2, false, &None));
		let t = a[1].target.as_ref().unwrap();
		assert_eq!((a[1].going_on, &t.note[..]), (true, "drive 7"));
		assert_eq!((&t.folder, &a[1].id), (&r.dir.join("target"), &r.id));
	}

	// Somewhere else now: all of it goes there, and nothing half done stays behind.
	let other = r.dir.join("other");
	let o = other.clone();
	r.config.accept = Arc::new(move |_| Ok(o.clone().into()));
	r.cut = None;
	let x = r.run(Existing::NewCopy);
	assert_eq!(x.rx, End::Done);
	assert!(tree(&other.join("Game")) == tree(&r.src("Game")));
	assert_eq!(x.r.saved, [other.join("Game")]);
	assert_eq!(
		tree(&r.dir.join("target")).into_keys().collect::<Vec<_>>(),
		["Game/", "Game/a"]
	);
}

/// Without its drive the folder may still be there as an empty one, or not at all.
#[test]
fn a_target_that_is_gone_is_not_made_again() {
	let mut r = Rig::new("re-gone");
	put(&r.src("Game/big"), &noise(20 * MIB, 1));
	r.cut = Some(12 * MIB as u64);
	r.run(Existing::NewCopy);
	r.cut = None;
	let target = r.dir.join("target");
	std::fs::rename(&target, r.dir.join("out")).unwrap();
	let x = r.run(Existing::NewCopy);
	let why = State::Paused(Reason::NoFolder);
	assert_eq!((x.r.state, x.tx), (why, End::Stopped(Reason::NoFolder)));
	assert!(!target.exists());
	let s = &stored(&r.config.state_dir)[0];
	assert_eq!((s.reason, s.paused), (Some(Reason::NoFolder), true));
	assert!(s.bytes >= 8 * MIB as u64);

	// The app knows it better.
	let accept = r.config.accept.clone();
	r.config.accept = Arc::new(|_| Err(Reason::NoDrive));
	assert_eq!(r.run(Existing::NewCopy).tx, End::Stopped(Reason::NoDrive));
	let s = &stored(&r.config.state_dir)[0];
	assert_eq!(s.reason, Some(Reason::NoDrive));

	r.config.accept = accept;
	std::fs::rename(r.dir.join("out"), &target).unwrap();
	assert_eq!(r.run(Existing::NewCopy).rx, End::Done);
	assert!(r.sent() <= 12 * MIB);
	assert!(tree(&r.dst("Game")) == tree(&r.src("Game")));
}

/// The app is asked before each write, and says why not in its own words.
#[test]
fn a_drive_that_goes_while_it_is_written_to() {
	let mut r = Rig::new("re-drive");
	put(&r.src("Game/a"), &noise(3 * MIB, 1));
	put(&r.src("Game/big"), &noise(20 * MIB, 2));
	let left = Arc::new(std::sync::atomic::AtomicI64::new(10 * MIB as i64));
	let (l, id, target) = (left.clone(), r.id.clone(), r.dir.join("target"));
	let (seen, paths) = (Arc::new(std::sync::Mutex::new(Vec::new())), target.clone());
	let s = seen.clone();
	r.config.before_write = Some(Arc::new(move |w| {
		assert_eq!((w.id, w.peer, &w.target.folder), (&id[..], "aa", &paths));
		assert!(w.path.starts_with(&paths) && w.len <= 4 * MIB as u64);
		s.lock().unwrap().push(w.path.to_path_buf());
		match l.fetch_sub(w.len as i64, std::sync::atomic::Ordering::SeqCst) {
			n if n < w.len as i64 => Err(Reason::NoDrive),
			_ => Ok(()),
		}
	}));
	let x = r.run(Existing::NewCopy);
	let why = State::Paused(Reason::NoDrive);
	assert_eq!((x.r.state, x.tx), (why, End::Stopped(Reason::NoDrive)));
	assert!(seen.lock().unwrap().contains(&target.join("Game")));
	assert!(seen.lock().unwrap().contains(&target.join("Game/a")));
	left.store(i64::MAX, std::sync::atomic::Ordering::SeqCst);
	assert_eq!(r.run(Existing::NewCopy).rx, End::Done);
	assert!(tree(&r.dst("Game")) == tree(&r.src("Game")));
	assert!(r.sent() < 21 * MIB);
}

#[cfg(unix)]
#[test]
fn a_read_only_target_says_so() {
	use std::os::unix::fs::PermissionsExt;
	let r = Rig::new("re-ro");
	put(&r.src("Game/a"), b"x");
	let mode = |m| {
		let m = std::fs::Permissions::from_mode(m);
		std::fs::set_permissions(r.dir.join("target"), m).unwrap();
	};
	mode(0o555);
	let is_root = std::fs::write(r.dst("probe"), b"").is_ok();
	let x = r.run(Existing::NewCopy);
	mode(0o755);
	if !is_root {
		assert_eq!(x.tx, End::Stopped(Reason::ReadOnly));
		assert_eq!(x.r.state, State::Paused(Reason::ReadOnly));
	}
}

#[test]
fn everything_at_the_top_is_named() {
	let mut r = Rig::new("re-top");
	put(&r.src("Game/a/b"), &noise(9 * MIB, 1));
	put(&r.src("one"), b"1");
	put(&r.src("two"), &noise(9 * MIB, 2));
	put(&r.dst("one"), b"mine");
	let all = || {
		["one", "Game", "two"]
			.map(|n| Source::path(r.src(n)))
			.to_vec()
	};
	let sources = all();
	r.cut = Some(5 * MIB as u64);
	let x = r.run_from(sources.clone(), Existing::NewCopy);
	let first = [r.dst("Game"), r.dst("one (1)")];
	assert_eq!((&x.r.saved[..], x.r.saved_count), (&first[..], 2));
	assert_eq!(stored(&r.config.state_dir)[0].saved, first);
	r.cut = None;
	let x = r.run_from(sources, Existing::NewCopy);
	let all = [&first[..], &[r.dst("two")]].concat();
	assert_eq!((x.r.saved, x.r.saved_count), (all, 3));
	assert_eq!(x.r.folder, Some(r.dir.join("target")));
}

/// Name, folder?, time, content, what it holds.
type Entry = (&'static str, bool, i64, Vec<u8>, Vec<usize>);

/// An app's own files: ids are positions in a list.
struct Docs {
	items: Vec<Entry>,
	/// Sizes are wrong.
	lies: bool,
}

struct Doc(Vec<u8>);

impl ReadAt for Doc {
	fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
		let rest = &self.0[self.0.len().min(offset as usize)..];
		// Short reads are allowed.
		let n = rest.len().min(buf.len()).min(70_001);
		buf[..n].copy_from_slice(&rest[..n]);
		Ok(n)
	}
}

impl Docs {
	fn at(&self, id: &str) -> usize {
		id.parse().unwrap_or(0)
	}
}

impl Tree for Docs {
	fn item(&self, id: &str) -> std::io::Result<Item> {
		let i = self.at(id);
		let (name, folder, modified, data, _) = &self.items[i];
		Ok(Item {
			id: i.to_string(),
			name: name.to_string(),
			folder: *folder,
			size: data.len() as u64 + self.lies as u64,
			modified: *modified,
		})
	}
	fn list(&self, id: &str) -> std::io::Result<Vec<Item>> {
		let below = &self.items[self.at(id)].4;
		below.iter().map(|i| self.item(&i.to_string())).collect()
	}
	fn open(&self, id: &str) -> std::io::Result<Box<dyn ReadAt>> {
		Ok(Box::new(Doc(self.items[self.at(id)].3.clone())))
	}
}

fn docs(modified: i64) -> Docs {
	let file = |name, data| (name, false, modified, data, vec![]);
	Docs {
		items: vec![
			("picked", true, 0, vec![], vec![1, 2, 3]),
			file("a.txt", b"hello".to_vec()),
			("sub", true, 0, vec![], vec![4, 5]),
			file("big", noise(20 * MIB, 3)),
			file("empty", vec![]),
			file("../evil", b"evil".to_vec()),
		],
		lies: false,
	}
}

#[test]
fn an_apps_own_files_are_sent_and_go_on() {
	for time in [1_700_000_000_123, 0] {
		let mut r = Rig::new(&format!("re-tree{time}"));
		let source = |d| vec![Source::tree("Docs", Arc::new(d))];
		r.cut = Some(12 * MIB as u64);
		r.run_from(source(docs(time)), Existing::NewCopy);
		r.cut = None;
		let x = r.run_from(source(docs(time)), Existing::NewCopy);
		assert_eq!(x.rx, End::Done);
		assert_eq!(get(&r.dst("Docs/a.txt")), b"hello");
		assert_eq!(get(&r.dst("Docs/sub/empty")), b"");
		assert!(get(&r.dst("Docs/big")) == noise(20 * MIB, 3));
		assert!(!r.dir.join("evil").exists() && !r.dst("evil").exists());
		// Without a time nobody knows whether it is the same file.
		assert_eq!(r.sent() < 13 * MIB, time > 0, "{}", r.sent());
		let made = std::fs::metadata(r.dst("Docs/a.txt")).unwrap().modified();
		let secs = made.unwrap().duration_since(std::time::UNIX_EPOCH).unwrap();
		assert_eq!(secs.as_secs() == 1_700_000_000, time > 0);
	}
	// One picked file, and one whose size is a lie.
	let one = |lies| {
		let mut d = docs(5);
		d.items.swap(0, 1);
		Docs { lies, ..d }
	};
	let r = Rig::new("re-tree-one");
	let x = r.run_from(
		vec![Source::tree("a.txt", Arc::new(one(false)))],
		Existing::NewCopy,
	);
	assert_eq!((x.rx, x.r.saved), (End::Done, vec![r.dst("a.txt")]));
	let r = Rig::new("re-tree-lie");
	let x = r.run_from(
		vec![Source::tree("a.txt", Arc::new(one(true)))],
		Existing::NewCopy,
	);
	assert_eq!(x.r.problems[0].reason, Reason::Changed);
	assert!(!r.dst("a.txt").exists());
}

/// While the copy was paused somebody wrote to a small file it had saved. That is not overwritten.
#[test]
fn what_was_edited_during_a_pause_stays() {
	for restarted in [false, true] {
		let mut r = Rig::new(&format!("re-edit{restarted}"));
		for f in ["a", "b", "c", "d"] {
			put(&r.src("Game").join(f), &noise(1000, 1));
		}
		put(&r.src("Game/z"), &noise(20 * MIB, 2));
		r.cut = Some(9 * MIB as u64);
		r.run(Existing::NewCopy);
		assert!(get(&r.dst("Game/d")) == noise(1000, 1));
		std::thread::sleep(std::time::Duration::from_millis(30));
		// As long as before, longer, and one that changed over there, too.
		put(&r.dst("Game/a"), &noise(1000, 7));
		put(&r.dst("Game/b"), b"my own words");
		put(&r.dst("Game/c"), b"mine");
		put(&r.src("Game/c"), b"theirs");
		if restarted {
			super::store::as_after_a_restart(&r.config.state_dir);
		}
		r.cut = None;
		assert_eq!(r.run(Existing::NewCopy).rx, End::Done);
		assert!(get(&r.dst("Game/a")) == noise(1000, 7));
		assert_eq!(get(&r.dst("Game/b")), b"my own words");
		assert_eq!(get(&r.dst("Game/c")), b"mine");
		assert_eq!(get(&r.dst("Game/c (1)")), b"theirs");
		assert!(get(&r.dst("Game/z")) == noise(20 * MIB, 2));
		assert_eq!(tree(&r.dst("Game")).len(), 6);
	}
}

/// Once the drive is away nothing more is made in the folder it leaves behind, empty files and
/// folders included.
#[test]
fn nothing_is_made_without_asking() {
	use std::sync::atomic::AtomicI64;
	let mut r = Rig::new("re-made");
	for i in 0..300 {
		std::fs::create_dir_all(r.src(&format!("Game/d{i}/e"))).unwrap();
		put(&r.src(&format!("Game/d{i}/f")), b"");
	}
	let left = Arc::new(AtomicI64::new(400));
	let seen = Arc::new(std::sync::Mutex::new(None));
	let (l, s, target) = (left.clone(), seen.clone(), r.dir.join("target"));
	r.config.before_write = Some(Arc::new(move |_| match l.fetch_sub(1, SeqCst) {
		1.. => Ok(()),
		_ => {
			s.lock().unwrap().get_or_insert_with(|| tree(&target));
			Err(Reason::NoDrive)
		}
	}));
	assert_eq!(r.run(Existing::NewCopy).tx, End::Stopped(Reason::NoDrive));
	let then = seen.lock().unwrap().take().unwrap();
	assert!(then.len() > 100);
	assert_eq!(then, tree(&r.dir.join("target")));

	// It goes while the app is asked for the place and the end is read back.
	let changed = || {
		std::fs::metadata(r.dir.join("target"))
			.unwrap()
			.modified()
			.unwrap()
	};
	let before = changed();
	std::thread::sleep(std::time::Duration::from_millis(30));
	left.store(1, SeqCst);
	assert_eq!(r.run(Existing::NewCopy).tx, End::Stopped(Reason::NoDrive));
	assert_eq!(changed(), before, "not even to try out names");
	left.store(i64::MAX, SeqCst);
	assert_eq!(r.run(Existing::NewCopy).rx, End::Done);
	assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));
}

/// An app's files with a name of any length, and reads that are interrupted for ever.
#[test]
fn an_app_that_misbehaves_hangs_nothing() {
	struct Odd;
	impl ReadAt for Odd {
		fn read_at(&mut self, _: u64, _: &mut [u8]) -> std::io::Result<usize> {
			Err(std::io::ErrorKind::Interrupted.into())
		}
	}
	impl Tree for Odd {
		fn item(&self, id: &str) -> std::io::Result<Item> {
			let folder = id.is_empty();
			let (id, size) = (id.into(), if id == "bad" { 5 } else { 0 });
			let name = format!("{id}{}", "n".repeat(100_000));
			Ok(Item {
				id,
				name,
				folder,
				size,
				modified: 5,
			})
		}
		fn list(&self, _: &str) -> std::io::Result<Vec<Item>> {
			["bad", "good"].iter().map(|i| self.item(i)).collect()
		}
		fn open(&self, id: &str) -> std::io::Result<Box<dyn ReadAt>> {
			match id {
				"bad" => Ok(Box::new(Odd)),
				_ => Ok(Box::new(Doc(Vec::new()))),
			}
		}
	}
	let (tx, rx) = std::sync::mpsc::channel();
	std::thread::spawn(move || {
		let r = Rig::new("re-odd");
		let x = r.run_from(vec![Source::tree("Odd", Arc::new(Odd))], Existing::NewCopy);
		let _ = tx.send((x.rx, x.r.problem_count, tree(&r.dst("Odd")).len()));
	});
	let got = rx.recv_timeout(std::time::Duration::from_secs(20));
	assert_eq!(got, Ok((End::Done, 1, 1)));
}

/// The copy is given up while its drive is out: once that is back nothing of ours stays on it,
/// whether the file that was being written was small or large, and all else does.
#[test]
fn what_a_drive_that_was_out_keeps_is_deleted_later() {
	let peer = [0xaa; 32];
	for small in [true, false] {
		for beside in [false, true] {
			for way in 0..4 {
				let mut r = Rig::new(&format!("re-out{small}{beside}{way}"));
				r.peer = store::hex(&peer);
				if beside {
					put(&r.src("Game/a"), b"whole");
				}
				let size = if small { 3 * MIB } else { 9 * MIB };
				let file = if beside { "Game/b" } else { "b" };
				put(&r.src(file), &noise(size, 1));
				put(&r.dst(".pulsar-mine.tmp"), b"mine");
				r.cut = Some(size as u64 / 2);
				let source = if beside { "Game" } else { "b" };
				let source = || vec![Source::path(r.src(source))];
				let x = r.run_from(source(), Existing::NewCopy);
				assert_eq!(x.rx, End::Stopped(Reason::Disconnected));
				let ours = |r: &Rig| {
					let all = tree(&r.dir.join("target"));
					let of = |k: &&String| k.starts_with(".pulsar-") && !k.contains("mine");
					all.keys().filter(of).cloned().collect::<Vec<_>>()
				};
				assert_eq!(ours(&r).len(), 1);
				let (dir, target, out) =
					(r.dir.join("state"), r.dir.join("target"), r.dir.join("out"));
				std::fs::rename(&target, &out).unwrap();
				if way % 2 == 0 {
					// Where the drive was there is an empty folder now.
					std::fs::create_dir(&target).unwrap();
				}
				match way {
					0 => discard(&dir, &r.peer, &r.id),
					1 => forget_peer(&dir, &peer),
					2 => {
						std::thread::sleep(std::time::Duration::from_millis(5));
						sweep(&dir, std::time::Duration::ZERO);
					}
					_ => {
						// It goes on somewhere else.
						let other = r.dir.join("other");
						std::fs::create_dir(&other).unwrap();
						let mut again = Rig::new(&format!("re-out-again{small}{beside}"));
						again.config = r.config.clone();
						(again.id, again.peer) = (r.id.clone(), r.peer.clone());
						let to = other.clone();
						again.config.accept = Arc::new(move |_| Ok(to.clone().into()));
						let x = again.run_from(source(), Existing::NewCopy);
						assert_eq!(x.rx, End::Done);
						assert!(
							tree(&other).len() == tree(&r.dir.join("src")).len() - !beside as usize
						);
					}
				}
				// Not back yet.
				sweep(&dir, std::time::Duration::from_secs(3600));
				if way % 2 == 0 {
					std::fs::remove_dir(&target).unwrap();
				}
				std::fs::rename(&out, &target).unwrap();
				assert_eq!(ours(&r).len(), 1);
				let mut whole = tree(&target);
				whole.retain(|k, _| !k.starts_with(".pulsar-") || k.contains("mine"));
				sweep(&dir, std::time::Duration::from_secs(3600));
				assert!(
					tree(&target) == whole,
					"{small} {beside} {way}: {:?}",
					ours(&r)
				);
				let notes = std::fs::read_dir(&dir).unwrap().flatten();
				let notes = notes.filter(|e| e.file_name().to_string_lossy().starts_with("left-"));
				assert_eq!(notes.count(), 0, "{small} {beside} {way}");
			}
		}
	}
}

/// Given up with the drive in its place there is nothing to come back for.
#[test]
fn no_note_without_a_reason() {
	let r = Rig::new("re-nonote");
	for i in 0..5 {
		put(&r.src(&format!("Game/{i}")), &noise(100_000, i));
	}
	let mut r = r;
	r.cut = Some(250_000);
	r.run(Existing::NewCopy);
	let dir = r.dir.join("state");
	discard(&dir, "aa", &r.id);
	assert!(!tree(&r.dir.join("target"))
		.keys()
		.any(|k| k.contains(".pulsar-")));
	assert_eq!(tree(&dir).len(), 0, "{:?}", tree(&dir).keys());
}

/// The drive is back under another name for the same folder, and the copy runs there: the note of
/// before does not take its partial file away.
#[test]
#[cfg(unix)]
fn a_note_leaves_a_copy_alone_that_goes_on_by_another_name() {
	let mut r = Rig::new("re-alias");
	put(&r.src("b"), &noise(9 * MIB, 1));
	r.cut = Some(5 * MIB as u64);
	let source = || vec![Source::path(r.src("b"))];
	r.run_from(source(), Existing::NewCopy);
	let (dir, target, out) = (r.dir.join("state"), r.dir.join("target"), r.dir.join("out"));
	std::fs::rename(&target, &out).unwrap();
	let link = r.dir.join("link");
	let accept = |to: &std::path::Path| -> Config {
		let (mut c, to) = (r.config.clone(), to.to_path_buf());
		c.accept = Arc::new(move |_| Ok(to.clone().into()));
		c
	};
	// Its drive is out, and the app has another folder for now.
	let other = r.dir.join("other");
	std::fs::create_dir(&other).unwrap();
	let mut again = Rig::new("re-alias2");
	(again.id, again.peer, again.cut) = (r.id.clone(), r.peer.clone(), r.cut);
	again.config = accept(&other);
	again.run_from(source(), Existing::NewCopy);
	// Back again, by another name.
	std::fs::rename(&out, &target).unwrap();
	if std::os::unix::fs::symlink(&target, &link).is_err() {
		// (Not on FAT.)
		return;
	}
	let running = Arc::new(std::sync::Mutex::new(None));
	let (seen, state, at) = (running.clone(), dir.clone(), target.clone());
	again.config = accept(&link);
	again.config.before_write = Some(Arc::new(move |w| {
		if w.len > 0 && seen.lock().unwrap().is_none() {
			let parts = || tree(&at).keys().filter(|k| k.ends_with(".part")).count();
			let before = parts();
			sweep(&state, std::time::Duration::from_secs(3600));
			*seen.lock().unwrap() = Some((before, parts()));
		}
		Ok(())
	}));
	again.cut = None;
	let x = again.run_from(source(), Existing::NewCopy);
	assert_eq!(*running.lock().unwrap(), Some((1, 1)));
	assert_eq!(x.rx, End::Done);
	assert!(get(&target.join("b")) == noise(9 * MIB, 1));
}

/// The clock was wrong when a copy began (a device without a battery for it), and was set right
/// since: `sweep` does not take a running copy for one that nobody wants any more.
#[test]
fn sweep_leaves_a_running_copy_alone() {
	let mut r = Rig::new("re-sweep-runs");
	put(&r.src("b"), &noise(9 * MIB, 1));
	let (dir, swept) = (r.dir.join("state"), Arc::new(AtomicBool::new(false)));
	let done = swept.clone();
	let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
	r.config.before_write = Some(Arc::new(move |w| {
		if w.len > 0 && !done.swap(true, SeqCst) {
			for f in std::fs::read_dir(&dir).unwrap().flatten() {
				set_time(&f.path(), old);
			}
			sweep(&dir, std::time::Duration::from_secs(14 * 24 * 3600));
		}
		Ok(())
	}));
	let x = r.run_from(vec![Source::path(r.src("b"))], Existing::NewCopy);
	assert!(swept.load(SeqCst));
	assert_eq!((x.rx, x.r.files), (End::Done, 1), "{:?}", x.r);
}
