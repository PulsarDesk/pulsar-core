//! What only Windows does: junctions, files that are in use, short names, long paths, change times.
//! Sender against receiver, without a network.

use std::fs::File;
use std::os::windows::fs::OpenOptionsExt;

use super::update_tests::{get, noise, put, set_time, tree, Rig};
use super::work::End;
use super::*;

/// A junction needs no rights, unlike a symbolic link.
fn junction(at: &Path, to: &Path) {
	let done = std::process::Command::new("cmd")
		.args(["/c", "mklink", "/J"])
		.args([at, to].map(|p| p.to_string_lossy().replace('/', "\\")))
		.output()
		.unwrap();
	assert!(done.status.success(), "{done:?}");
}

/// Open it so that nobody else may do what `share` does not name (1 read, 2 write, 4 delete).
fn hold(p: &Path, share: u32) -> File {
	File::options()
		.read(true)
		.share_mode(share)
		.open(p)
		.unwrap()
}

fn obstacles(s: &Status) -> Vec<(&str, Reason, Option<Obstacle>)> {
	let all = s.problems.iter();
	all.map(|p| (&p.path[..], p.reason, p.obstacle)).collect()
}

#[test]
fn junctions_are_never_followed() {
	let mut r = Rig::new("win-junction");
	let outside = r.dir.join("outside");
	put(&outside.join("x"), b"mine");
	put(&r.src("Game/a"), b"new");
	put(&r.src("Game/dir/x"), b"new");
	junction(&r.src("Game/link"), &outside);
	// The source's is not copied.
	let x = r.run(Existing::NewCopy);
	assert_eq!((x.rx, x.r.files, x.s.links), (End::Done, 2, 1));
	assert!(!r.dst("Game/link").exists());
	// The target's is not written through.
	std::fs::remove_dir_all(r.dst("Game/dir")).unwrap();
	junction(&r.dst("Game/dir"), &outside);
	put(&r.src("Game/a"), b"newer");
	r.id = store::new_id();
	let x = r.run(Existing::Update);
	assert_eq!(x.rx, End::Done);
	let way = Some(Obstacle::InTheWay);
	assert!(x.r.problem_count > 0 && x.r.problems.iter().all(|p| p.obstacle == way));
	assert_eq!(get(&r.dst("Game/a")), b"newer");
	assert_eq!(get(&outside.join("x")), b"mine");
	assert_eq!(tree(&outside).len(), 1);
	// The folder itself is one: a new copy.
	std::fs::rename(r.dst("Game"), r.dst("Old")).unwrap();
	junction(&r.dst("Game"), &outside);
	r.id = store::new_id();
	let x = r.run(Existing::Update);
	assert_eq!(x.r.saved_as(), Some(&*r.dst("Game (1)")));
	assert_eq!(tree(&outside).len(), 1);
	// What was picked itself is followed, and so is the target.
	r.id = store::new_id();
	let target = r.dir.join("target");
	std::fs::rename(&target, r.dir.join("real")).unwrap();
	junction(&target, &r.dir.join("real"));
	junction(&r.src("picked"), &r.src("Game/dir"));
	let x = r.run_from(vec![Source::path(r.src("picked"))], Existing::NewCopy);
	assert_eq!(x.rx, End::Done);
	assert_eq!(get(&r.dir.join("real/picked/x")), b"new");
	for j in ["Game/link", "picked"] {
		std::fs::remove_dir(r.src(j)).unwrap();
	}
	assert_eq!(get(&outside.join("x")), b"mine");
}

#[test]
fn files_in_use() {
	let mut r = Rig::new("win-inuse");
	for f in ["open", "free", "same", "source"] {
		r.both(&format!("Game/{f}"), b"old");
	}
	for f in ["open", "free", "source"] {
		put(&r.src(&format!("Game/{f}")), b"new!");
	}
	let held = hold(&r.dst("Game/open"), 1);
	let same = hold(&r.dst("Game/same"), 1);
	let source = hold(&r.src("Game/source"), 0);
	let x = r.run(Existing::Update);
	assert_eq!(x.rx, End::Done);
	let mut left = obstacles(&x.r);
	left.sort_unstable_by_key(|p| p.0);
	let in_use = Some(Obstacle::InUse);
	assert_eq!(
		left,
		[
			("Game/open", Reason::DiskError, in_use),
			("Game/source", Reason::Unreadable, None)
		]
	);
	assert_eq!(get(&r.dst("Game/open")), b"old");
	assert_eq!(get(&r.dst("Game/free")), b"new!");
	drop((held, same, source));
	r.id = store::new_id();
	assert_eq!(r.run(Existing::Update).r.problem_count, 0);
	assert!(tree(&r.src("Game")) == tree(&r.dst("Game")));

	// A scanner holds it for a moment only.
	put(&r.src("Game/open"), b"newest");
	let held = hold(&r.dst("Game/open"), 1);
	let free = std::thread::spawn(move || {
		std::thread::sleep(std::time::Duration::from_millis(600));
		drop(held);
	});
	r.id = store::new_id();
	let x = r.run(Existing::Update);
	free.join().unwrap();
	assert_eq!(x.rx, End::Done);
	if x.r.problem_count == 0 {
		assert_eq!(get(&r.dst("Game/open")), b"newest");
	} else {
		// Looked at before anything is sent.
		assert_eq!(obstacles(&x.r), [("Game/open", Reason::DiskError, in_use)]);
	}
}

#[test]
fn a_change_whose_time_was_put_back_is_found() {
	let r = Rig::new("win-changed");
	r.both("Game/a", b"old");
	let time = std::fs::metadata(r.src("Game/a"))
		.unwrap()
		.modified()
		.unwrap();
	std::thread::sleep(std::time::Duration::from_millis(50));
	put(&r.src("Game/a"), b"new");
	set_time(&r.src("Game/a"), time);
	let m = std::fs::metadata(r.src("Game/a")).unwrap();
	assert_eq!(m.modified().unwrap(), time);
	assert!(existing::change_time(&r.src("Game/a"), &m) > existing::mtime(&m) + 40);
	assert_eq!(r.run(Existing::Update).rx, End::Done);
	assert_eq!(get(&r.dst("Game/a")), b"new");
}

#[test]
fn a_short_name_is_no_way_to_another_file() {
	let mut r = Rig::new("win-short");
	put(&r.dst("Game/long file name.txt"), b"mine");
	put(&r.src("Game/LONGFI~1.TXT"), b"theirs");
	if !r.dst("Game/LONGFI~1.TXT").exists() {
		eprintln!("this drive makes no short names: not tested");
		return;
	}
	let x = r.run(Existing::Update);
	assert_eq!(x.rx, End::Done);
	assert_eq!(get(&r.dst("Game/long file name.txt")), b"mine");
	// The same for a single file, and for a new copy.
	put(&r.dst("another long name.txt"), b"mine");
	put(&r.src("ANOTHE~1.TXT"), b"theirs");
	r.id = store::new_id();
	let one = vec![Source::path(r.src("ANOTHE~1.TXT"))];
	assert_eq!(r.run_from(one, Existing::NewCopy).rx, End::Done);
	assert_eq!(get(&r.dst("another long name.txt")), b"mine");
}

#[test]
fn read_only_files() {
	let mut r = Rig::new("win-ro");
	for f in ["changed", "same"] {
		r.both(&format!("Game/{f}"), b"old");
	}
	put(&r.src("Game/changed"), b"new!");
	put(&r.src("Game/fresh"), b"new");
	let protect = |p: PathBuf, on: bool| {
		let mut m = std::fs::metadata(&p).unwrap().permissions();
		m.set_readonly(on);
		std::fs::set_permissions(p, m).unwrap();
	};
	protect(r.dst("Game/changed"), true);
	protect(r.dst("Game/same"), true);
	protect(r.src("Game/fresh"), true);
	let x = r.run(Existing::Update);
	let ro = Some(Obstacle::ReadOnly);
	assert_eq!(obstacles(&x.r), [("Game/changed", Reason::DiskError, ro)]);
	assert_eq!(get(&r.dst("Game/changed")), b"old");
	assert_eq!(get(&r.dst("Game/fresh")), b"new");
	protect(r.dst("Game/changed"), false);
	r.id = store::new_id();
	assert_eq!(r.run(Existing::Update).r.problem_count, 0);
	assert_eq!(get(&r.dst("Game/changed")), b"new!");
	protect(r.dst("Game/same"), false);
	protect(r.src("Game/fresh"), false);
}

/// Below a long path everything works, the count of free space too, and a break in the middle.
#[test]
fn long_paths() {
	let mut r = Rig::new("win-long");
	let deep = (0..8).fold(r.dir.join("target"), |d, _| d.join("n".repeat(60)));
	std::fs::create_dir_all(&deep).unwrap();
	assert!(deep.as_os_str().len() > 480);
	let all = free_space(&r.dir).unwrap();
	let here = free_space(&deep).unwrap();
	assert!(here.abs_diff(all) < 10 << 30, "{here} {all}");
	assert!(free_space(&deep.join("not there")).is_none_or(|f| f > 0));
	let d = deep.clone();
	r.config.accept = Arc::new(move |_| Ok(d.clone().into()));
	put(&r.src("Game/a"), &noise(12 << 20, 1));
	put(&r.src(&format!("Game/{}/b", "m".repeat(120))), b"b");
	r.cut = Some(6 << 20);
	assert_eq!(
		r.run(Existing::NewCopy).rx,
		End::Stopped(Reason::Disconnected)
	);
	r.cut = None;
	assert_eq!(r.run(Existing::NewCopy).rx, End::Done);
	assert!(r.sent() < 9 << 20);
	assert!(tree(&deep.join("Game")) == tree(&r.src("Game")));
}
