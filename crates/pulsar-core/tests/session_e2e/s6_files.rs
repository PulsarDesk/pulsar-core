//! Copying files and folders over a session (`pulsar_core::transfer`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use pulsar_core::service::DataMsg;
use pulsar_core::transfer::{self, stored, Config, Peer, Reason, Source, State, Status, Transfers};

use super::*;

/// One side's folders, settings, and what its app was told.
pub struct Side {
	pub dir: PathBuf,
	seen: Arc<Mutex<BTreeMap<String, Status>>>,
	states: Arc<Mutex<Vec<State>>>,
	pub config: Config,
}

impl Side {
	/// Takes whatever comes into `saved`; shares everything below `src`.
	pub fn new(name: &str) -> Self {
		let dir = std::env::temp_dir().join(format!("pulsar-e2e-{}-{name}", std::process::id()));
		let _ = std::fs::remove_dir_all(&dir);
		for d in ["src", "saved"] {
			std::fs::create_dir_all(dir.join(d)).unwrap();
		}
		let mut config = Config::new(dir.join("state"));
		let (saved, src) = (dir.join("saved"), dir.join("src"));
		config.accept = Arc::new(move |o| Ok(o.target_or(&saved)));
		config.resolve = Arc::new(move |p| {
			let p = src.join(p);
			p.exists().then(|| Source::path(p))
		});
		let seen = Arc::new(Mutex::new(BTreeMap::new()));
		let states = Arc::new(Mutex::new(Vec::new()));
		let (s, t) = (seen.clone(), states.clone());
		config.on_status = Arc::new(move |x: Status| {
			t.lock().unwrap().push(x.state);
			s.lock().unwrap().insert(x.id.clone(), x);
		});
		Self {
			dir,
			seen,
			states,
			config,
		}
	}

	pub fn src(&self) -> PathBuf {
		self.dir.join("src")
	}
	pub fn saved(&self) -> PathBuf {
		self.dir.join("saved")
	}
	pub fn status(&self, id: &str) -> Option<Status> {
		self.seen.lock().unwrap().get(id).cloned()
	}
	pub fn is(&self, id: &str, state: State) -> bool {
		self.status(id).is_some_and(|s| s.state == state)
	}
	pub fn bytes(&self, id: &str) -> u64 {
		self.status(id).map_or(0, |s| s.bytes)
	}

	/// A file of pseudo-random bytes.
	pub fn file(&self, path: &str, len: usize) -> PathBuf {
		let p = self.src().join(path);
		std::fs::create_dir_all(p.parent().unwrap()).unwrap();
		let mut x = len as u64 ^ path.len() as u64 ^ 0x9e37_79b9;
		let data: Vec<u8> = (0..len)
			.map(|_| {
				x = x
					.wrapping_mul(6364136223846793005)
					.wrapping_add(1442695040888963407);
				(x >> 56) as u8
			})
			.collect();
		std::fs::write(&p, data).unwrap();
		p
	}
}

impl Drop for Side {
	fn drop(&mut self) {
		if std::thread::panicking() {
			eprintln!("{}: {:#?}", self.dir.display(), self.seen.lock().unwrap());
		} else {
			let _ = std::fs::remove_dir_all(&self.dir);
		}
	}
}

/// Everything below a folder: path -> content, `None` for a folder.
pub fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
	fn walk(d: &Path, rel: &str, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
		for e in std::fs::read_dir(d).unwrap().flatten() {
			let name = format!("{rel}{}", e.file_name().to_string_lossy());
			if e.file_type().unwrap().is_dir() {
				walk(&e.path(), &format!("{name}/"), out);
				out.insert(name, None);
			} else {
				out.insert(name, Some(std::fs::read(e.path()).unwrap()));
			}
		}
	}
	let mut out = BTreeMap::new();
	walk(root, "", &mut out);
	out
}

pub fn assert_same(a: &Path, b: &Path) {
	let (a, b) = (tree(a), tree(b));
	assert_eq!(a.keys().collect::<Vec<_>>(), b.keys().collect::<Vec<_>>());
	for (name, data) in &a {
		assert!(b[name] == *data, "{name} differs");
	}
}

pub struct Rig {
	pub pair: Pair,
	pub host: Host,
	pub client: Client,
	/// Files of the host and of the client.
	pub h: Side,
	pub c: Side,
}

pub const STREAM: u32 = 3_000;

pub async fn rig(name: &str, seed: u64) -> Rig {
	rig_with(name, seed, |_, _| {}).await
}

pub async fn rig_with(name: &str, seed: u64, change: impl FnOnce(&mut Config, &mut Config)) -> Rig {
	let pair = Pair::new(seed, NetworkMode::Auto).await;
	let (mut h, mut c) = (
		Side::new(&format!("{name}-h")),
		Side::new(&format!("{name}-c")),
	);
	change(&mut h.config, &mut c.config);
	let host = pair.host(Policy::unattended().files(h.config.clone()));
	let client = connect(&pair, &c).await;
	Rig {
		pair,
		host,
		client,
		h,
		c,
	}
}

pub async fn connect(pair: &Pair, c: &Side) -> Client {
	let mut session = pair.connect().await.expect("connect");
	let r = authenticate(&mut session, "").await.expect("authenticate");
	assert_eq!(r, AuthOutcome::Accepted);
	Client::with_files(session, Play::fixed(STREAM), Some(c.config.clone())).await
}

impl Rig {
	pub fn up(&self) -> &Transfers {
		self.client.transfers.as_ref().unwrap()
	}
	pub fn down(&self) -> Transfers {
		self.host.transfers.lock().unwrap().clone().unwrap()
	}
	pub async fn done(&self, id: &str, limit: Duration) {
		let end = |s: Option<Status>| s.is_some_and(|s| s.state == State::Done);
		// `limit` counts while nothing moves: a busy CI machine copies 200 MB at 2 MB/s.
		let (mut at, mut since) = (0, tokio::time::Instant::now());
		while !(end(self.h.status(id)) && end(self.c.status(id))) {
			for s in [&self.h, &self.c] {
				let st = s.status(id).map(|s| s.state);
				assert!(!matches!(st, Some(State::Failed(_))), "{st:?}");
			}
			let now = self.h.bytes(id).max(self.c.bytes(id));
			if now > at {
				(at, since) = (now, tokio::time::Instant::now());
			}
			assert!(since.elapsed() < limit, "nothing moved for {limit:?}: the copy");
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	}
}

pub const LONG: Duration = Duration::from_secs(90);

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_arrives_whole_both_ways() {
	let r = rig("folder", 600).await;
	for side in [&r.c, &r.h] {
		side.file("Game/data/big.pak", 5_000_000);
		side.file("Game/data/block.pak", 4 * 1024 * 1024);
		side.file("Game/empty.txt", 0);
		side.file("Game/Türkçe 日本語 🎮.txt", 100);
		side.file(
			&format!("Game/{}/{}.bin", "d".repeat(120), "n".repeat(200)),
			3000,
		);
		std::fs::create_dir_all(side.src().join("Game/nothing here")).unwrap();
	}
	let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
	let run = std::fs::File::options()
		.append(true)
		.open(r.c.src().join("Game/data/big.pak"))
		.unwrap();
	run.set_modified(old).unwrap();
	std::os::unix::fs::symlink("/etc/passwd", r.c.src().join("Game/link")).unwrap();

	let up = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	let down = r.up().fetch("Game", true, r.c.saved());
	r.done(&up, LONG).await;
	r.done(&down, LONG).await;
	std::fs::remove_file(r.c.src().join("Game/link")).unwrap();
	assert_same(&r.c.src(), &r.h.saved());
	assert_same(&r.h.src(), &r.c.saved());
	let m = std::fs::metadata(r.h.saved().join("Game/data/big.pak")).unwrap();
	assert_eq!(m.modified().unwrap(), old);
	let (s, t) = (r.c.status(&up).unwrap(), r.h.status(&up).unwrap());
	assert_eq!(
		(s.files, s.files_total, s.links, s.outgoing, s.confirmed),
		(5, Some(5), 1, true, true)
	);
	assert_eq!(
		(t.files, t.bytes, t.links, t.outgoing),
		(5, s.bytes, 1, false)
	);
	assert_eq!(s.bytes_total, Some(s.bytes));
	assert_eq!(t.saved_as(), Some(&*r.h.saved().join("Game")));
	for s in [&r.c, &r.h] {
		assert!(
			stored(&s.config.state_dir).is_empty(),
			"nothing is left to go on with"
		);
	}
	assert_eq!(r.client.log.corrupt(), 0);
}

/// 1 to 10 % loss and packets that overtake each other.
#[tokio::test(flavor = "multi_thread")]
async fn loss_and_reordering_are_repaired() {
	for (i, share) in [0.01, 0.05, 0.10].into_iter().enumerate() {
		let r = rig(&format!("loss{i}"), 610 + i as u64).await;
		r.pair
			.impair(Link::delay_ms(5).loss(share).reorder(0.05, 15));
		r.c.file("a.bin", 6_000_000);
		r.h.file("b.bin", 6_000_000);
		let up = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
		let down = r
			.down()
			.send(vec![Source::path(r.h.src().join("b.bin"))], "");
		r.done(&up, LONG).await;
		r.done(&down, LONG).await;
		assert_same(&r.c.src(), &r.h.saved());
		assert_same(&r.h.src(), &r.c.saved());
	}
}

/// A 12 Mbit/s link with a 3 Mbit/s stream: the copy takes what is left and the picture moves on.
#[tokio::test(flavor = "multi_thread")]
async fn the_stream_goes_first_on_a_narrow_link() {
	let r = rig("narrow", 620).await;
	r.pair.impair(Link::delay_ms(5).rate(12_000, 200));
	secs(3).await;
	r.h.file("a.bin", 60_000_000);
	let id = r
		.down()
		.send(vec![Source::path(r.h.src().join("a.bin"))], "");
	until("the copy runs", SOON, || r.c.bytes(&id) > 500_000).await;
	secs(4).await;
	let log = &r.client.log;
	log.longest_gap_ms.store(0, SeqCst);
	let (frames, bytes) = (log.frames(), r.c.bytes(&id));
	secs(10).await;
	let shown = log.frames() - frames;
	let kbps = (r.c.bytes(&id) - bytes) * 8 / 10_000;
	let gap = log.longest_gap_ms.load(SeqCst);
	eprintln!("narrow link: copy {kbps} kbit/s, {shown} frames in 10 s, longest gap {gap} ms");
	assert!(shown > 550, "{shown} of 600 frames");
	assert!(gap < 300, "{gap} ms without a frame");
	assert!(kbps > 3_000, "the copy got {kbps} kbit/s of about 8500");
}

/// Counts the bytes a side writes.
pub fn count_writes(c: &mut Config) -> Arc<AtomicU64> {
	let n = Arc::new(AtomicU64::new(0));
	let count = n.clone();
	c.before_write = Some(Arc::new(move |w| {
		count.fetch_add(w.len, SeqCst);
		Ok(())
	}));
	n
}

/// The relay's limit drops whatever exceeds it, the stream's packets as well: the copy stays
/// below it on both sides, though only the client was told.
#[tokio::test(flavor = "multi_thread")]
async fn the_copy_stays_below_the_relays_limit() {
	let limits = pulsar_relay::Limits {
		per_session_bps: Some(10_000 * 125),
		..Default::default()
	};
	let world = World::with_limits(625, limits).await;
	let pair = Pair::in_world(world, NetworkMode::RelayOnly).await;
	let (h, c) = (Side::new("cap-h"), Side::new("cap-c"));
	let host = pair.host(Policy::unattended().files(h.config.clone()));
	let client = connect(&pair, &c).await;
	h.file("a.bin", 60_000_000);
	secs(3).await;
	let t = host.transfers.lock().unwrap().clone().unwrap();
	let id = t.send(vec![Source::path(h.src().join("a.bin"))], "");
	until("the copy runs", SOON, || c.bytes(&id) > 300_000).await;
	secs(4).await;
	let (frames, bytes) = (client.log.frames(), c.bytes(&id));
	secs(10).await;
	let shown = client.log.frames() - frames;
	let kbps = (c.bytes(&id) - bytes) * 8 / 10_000;
	eprintln!("relay limit: copy {kbps} kbit/s, {shown} frames in 10 s");
	assert!(shown > 550, "{shown} of 600 frames");
	assert!(kbps > 1_500, "{kbps} kbit/s of about 5000");
}

/// The link is dead for longer than a session lives; the next session goes on by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_link_and_a_new_session_go_on_where_it_stopped() {
	let mut written = None;
	let mut r = rig_with("cut", 630, |h, _| written = Some(count_writes(h))).await;
	let written = written.unwrap();
	r.pair.impair(Link::delay_ms(5).rate(40_000, 100));
	r.c.file("Game/a.bin", 30_000_000);
	r.c.file("Game/b.bin", 100_000);
	let id = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	until("a part", SOON, || r.h.bytes(&id) > 9_000_000).await;

	// A short cut: the same session goes on.
	r.pair.impair(Link::cut());
	secs(2).await;
	let at = r.h.bytes(&id);
	r.pair.impair(Link::delay_ms(5).rate(40_000, 100));
	until("it goes on", SOON, || r.h.bytes(&id) > at + 1_000_000).await;

	r.pair.impair(Link::cut());
	until("the client gave up", SOON, || {
		r.client.log.ended().is_some()
	})
	.await;
	drop(r.client.transfers.take());
	until("paused", SOON, || {
		r.c.is(&id, State::Paused(Reason::Disconnected))
	})
	.await;
	r.pair.impair(Link::delay_ms(5));
	r.client = connect(&r.pair, &r.c).await;
	r.done(&id, LONG).await;
	assert_same(&r.c.src(), &r.h.saved());
	let twice = written.load(SeqCst) - 30_100_000;
	assert!(
		twice <= 4 << 20,
		"at most the block it was in is sent again: {twice}"
	);
	assert_eq!(r.h.status(&id).unwrap().saved, [r.h.saved().join("Game")]);
}

/// Both apps end without a word and only their files are left.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_app_goes_on() {
	let mut written = None;
	let mut r = rig_with("restart", 640, |_, c| written = Some(count_writes(c))).await;
	let written = written.unwrap();
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	r.h.file("Game/a.bin", 25_000_000);
	for i in 0..50 {
		r.h.file(&format!("Game/0/{i}"), 100 + i);
	}
	let id = r.up().fetch("Game", true, r.c.saved());
	until("a part", SOON, || r.c.bytes(&id) > 10_000_000).await;
	drop(r.client);
	until("the workers are out", SOON, || {
		r.c.is(&id, State::Paused(Reason::Disconnected))
	})
	.await;
	secs(1).await;
	// As an earlier run of the app would have left it.
	for e in std::fs::read_dir(&r.c.config.state_dir).unwrap().flatten() {
		if e.path().extension().is_some_and(|x| x == "log") {
			let text = std::fs::read_to_string(e.path()).unwrap();
			let lines = text.lines().map(|l| {
				if l.starts_with("{\"run\"") {
					"{\"run\":1}"
				} else {
					l
				}
			});
			std::fs::write(e.path(), lines.collect::<Vec<_>>().join("\n")).unwrap();
		}
	}
	let left = stored(&r.c.config.state_dir);
	assert_eq!(
		(left.len(), &left[0].id, &left[0].name[..]),
		(1, &id, "Game")
	);
	r.client = connect(&r.pair, &r.c).await;
	r.done(&id, LONG).await;
	assert_same(&r.h.src(), &r.c.saved());
	let twice = written.load(SeqCst) - r.c.status(&id).unwrap().bytes;
	assert!(
		twice <= (4 << 20) + 10_000,
		"the block it was in and the small files: {twice}"
	);
}

#[tokio::test(flavor = "multi_thread")]
async fn thousands_of_small_files() {
	let r = rig("small", 650).await;
	r.pair.impair(Link::delay_ms(10));
	for i in 0..5000 {
		r.c.file(&format!("Game/{}/{}/f{i}", i % 7, i % 31), i % 900);
	}
	let t = tokio::time::Instant::now();
	let id = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	r.done(&id, LONG).await;
	eprintln!("5000 small files in {:?}", t.elapsed());
	assert!(
		t.elapsed() < Duration::from_secs(40),
		"no round trip per file"
	);
	assert_same(&r.c.src(), &r.h.saved());
	assert_eq!(r.h.status(&id).unwrap().files, 5000);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_host() {
	let pair = Pair::new(660, NetworkMode::Auto).await;
	let c = Side::new("oldhost-c");
	let shared: Vec<u8> = (0..50_000u32).map(|i| (i / 7) as u8).collect();
	let host = pair.host(Policy {
		old_file: Some(("shared.bin".into(), shared.clone())),
		..Policy::unattended()
	});
	let client = connect(&pair, &c).await;
	let t = client.transfers.clone().unwrap();
	c.file("a.bin", 100_001);
	c.file("Game/x", 5);
	let one = t.send(vec![Source::path(c.src().join("a.bin"))], "");
	until("sent the old way", SOON, || c.is(&one, State::Done)).await;
	assert_eq!(t.peer(), Peer::Old);
	assert!(!c.status(&one).unwrap().confirmed);
	until("it arrived", SOON, || {
		host.log.files.lock().unwrap().done.len() == 1
	})
	.await;
	let (name, data) = host.log.files.lock().unwrap().done[0].clone();
	assert!(name == "a.bin" && data == std::fs::read(c.src().join("a.bin")).unwrap());

	let folder = t.send(vec![Source::path(c.src().join("Game"))], "");
	until("said so", SOON, || {
		c.is(&folder, State::Failed(Reason::PeerTooOld))
	})
	.await;

	// Asked for with the old message; it may refuse.
	let got = t.fetch("docs/shared.bin", false, c.dir.join("into"));
	until("fetched", SOON, || c.is(&got, State::Done)).await;
	assert!(std::fs::read(c.dir.join("into/shared.bin")).unwrap() == shared);
	let none = t.fetch("docs/secret", false, c.dir.join("into"));
	until("told", SOON, || {
		c.is(&none, State::Failed(Reason::NotFound))
	})
	.await;
	let folder = t.fetch("docs", true, c.dir.join("into"));
	until("said so", SOON, || {
		c.is(&folder, State::Failed(Reason::PeerTooOld))
	})
	.await;

	// Pushed by the host.
	for m in [
		DataMsg::FileBegin {
			id: 9,
			name: "b.txt".into(),
			size: 5,
			chunks: 1,
		},
		DataMsg::FileChunk {
			id: 9,
			index: 0,
			data: b"hello".to_vec(),
		},
		DataMsg::FileEnd { id: 9 },
	] {
		host.push(m).await;
	}
	until("saved", SOON, || c.saved().join("b.txt").exists()).await;
	assert_eq!(std::fs::read(c.saved().join("b.txt")).unwrap(), b"hello");
	assert!(client.log.ended().is_none() && client.log.corrupt() == 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_client() {
	let pair = Pair::new(661, NetworkMode::Auto).await;
	let h = Side::new("oldclient-h");
	let host = pair.host(Policy::unattended().files(h.config.clone()));
	let client = start(pair.connect().await.expect("connect"), Play::fixed(STREAM)).await;
	for m in [
		DataMsg::FileBegin {
			id: 1,
			name: "b.txt".into(),
			size: 5,
			chunks: 1,
		},
		DataMsg::FileChunk {
			id: 1,
			index: 0,
			data: b"hello".to_vec(),
		},
		DataMsg::FileEnd { id: 1 },
	] {
		client.data(m);
	}
	until("saved", SOON, || h.saved().join("b.txt").exists()).await;
	h.file("a.bin", 100_001);
	let t = host.transfers.lock().unwrap().clone().unwrap();
	let id = t.send(vec![Source::path(h.src().join("a.bin"))], "");
	until("sent the old way", SOON, || h.is(&id, State::Done)).await;
	until("it arrived", SOON, || {
		client.log.files.lock().unwrap().done.len() == 1
	})
	.await;
	assert!(
		client.log.files.lock().unwrap().done[0].1 == std::fs::read(h.src().join("a.bin")).unwrap()
	);
	let frames = client.log.frames();
	secs(1).await;
	assert!(client.log.frames() > frames + 40 && client.log.corrupt() == 0);
}

/// Control is taken away in the middle: nothing more is written, and it does not go on by itself.
#[tokio::test(flavor = "multi_thread")]
async fn losing_control_stops_it_at_once() {
	let r = rig("control", 670).await;
	r.pair.impair(Link::delay_ms(5).rate(20_000, 100));
	r.c.file("a.bin", 20_000_000);
	r.h.file("b.bin", 20_000_000);
	let up = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
	let down = r.up().fetch("b.bin", false, r.c.saved());
	until("both run", SOON, || {
		r.h.bytes(&up) > 500_000 && r.c.bytes(&down) > 500_000
	})
	.await;
	r.host.view_only.store(true, SeqCst);
	let why = State::Paused(Reason::NoControl);
	until("both sides know", SOON, || {
		[&r.h, &r.c]
			.iter()
			.all(|s| s.is(&up, why) && s.is(&down, why))
	})
	.await;
	let at = (r.h.bytes(&up), r.c.bytes(&down));
	let blocked = r.up().fetch("b.bin", false, r.c.dir.join("other"));
	until("refused", SOON, || r.c.is(&blocked, why)).await;
	r.up().resume(&up);
	secs(2).await;
	assert_eq!(at, (r.h.bytes(&up), r.c.bytes(&down)));
	assert!(!r.h.saved().join("a.bin").exists() && !r.c.dir.join("other/b.bin").exists());

	r.host.view_only.store(false, SeqCst);
	secs(1).await;
	assert!(r.c.is(&up, why), "the user continues it");
	r.pair.impair(Link::delay_ms(5));
	r.up().resume(&up);
	r.up().resume(&down);
	r.done(&up, LONG).await;
	r.done(&down, LONG).await;
	assert_same(&r.c.src(), &r.h.saved());
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_resume_and_cancel_from_either_side() {
	let r = rig("cancel", 680).await;
	r.pair.impair(Link::delay_ms(5).rate(30_000, 100));
	r.c.file("Game/a", 1000);
	r.c.file("Game/b.bin", 30_000_000);
	let id = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	until("it runs", SOON, || r.h.bytes(&id) > 5_000_000).await;
	// The receiving side pauses and goes on.
	r.down().pause(&id);
	let paused = State::Paused(Reason::Paused);
	until("paused", SOON, || {
		r.h.is(&id, paused) && r.c.is(&id, paused)
	})
	.await;
	let at = r.h.bytes(&id);
	r.down().resume(&id);
	until("it goes on", SOON, || {
		r.h.is(&id, State::Running) && r.h.bytes(&id) > at + 500_000
	})
	.await;
	// The sending side gives up.
	r.up().cancel(&id);
	let over = State::Failed(Reason::Cancelled);
	until("cancelled", SOON, || r.h.is(&id, over) && r.c.is(&id, over)).await;
	let left: Vec<_> = tree(&r.h.saved()).into_keys().collect();
	assert_eq!(
		left,
		["Game", "Game/a"],
		"complete files stay, the partial one goes"
	);

	// Given up while paused: the other side forgets it too.
	let id = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	until("it runs", SOON, || r.h.bytes(&id) > 5_000_000).await;
	r.up().pause(&id);
	until("paused", SOON, || r.h.is(&id, paused)).await;
	assert_eq!(stored(&r.h.config.state_dir).len(), 1);
	r.up().cancel(&id);
	until("forgotten", SOON, || {
		stored(&r.h.config.state_dir).is_empty()
	})
	.await;
	assert!(stored(&r.c.config.state_dir).is_empty());
	assert!(!tree(&r.h.saved()).keys().any(|k| k.contains(".pulsar-")));
}

/// A download is paused and continued on the side that only serves it; then both sides say "go on"
/// at the same moment.
#[tokio::test(flavor = "multi_thread")]
async fn the_serving_side_and_both_at_once_go_on() {
	let r = rig("served", 685).await;
	r.pair.impair(Link::delay_ms(20).rate(40_000, 100));
	r.h.file("Game/b.bin", 40_000_000);
	let id = r.up().fetch("Game", true, r.c.saved());
	let paused = State::Paused(Reason::Paused);
	for both in [false, true, true] {
		let at = r.c.bytes(&id);
		until("it runs", SOON, || r.c.bytes(&id) > at + 2_000_000).await;
		r.down().pause(&id);
		until("paused", SOON, || {
			r.h.is(&id, paused) && r.c.is(&id, paused)
		})
		.await;
		if both {
			r.up().resume(&id);
		}
		r.down().resume(&id);
	}
	r.pair.impair(Link::delay_ms(5));
	r.done(&id, LONG).await;
	assert_same(&r.h.src(), &r.c.saved());
	assert!(stored(&r.c.config.state_dir).is_empty() && stored(&r.h.config.state_dir).is_empty());
}

/// The disk with the source goes away in the middle: the copy stands still instead of leaving out
/// all the rest, and goes on when the disk is back.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_is_unplugged() {
	let r = rig("unplugged", 686).await;
	r.pair.impair(Link::delay_ms(5).rate(40_000, 100));
	for i in 0..40 {
		r.c.file(&format!("usb/Game/{i}.bin"), 1_000_000 + i);
	}
	let (usb, away) = (r.c.src().join("usb"), r.c.dir.join("away"));
	let id = r.up().send(vec![Source::path(usb.join("Game"))], "");
	until("it runs", SOON, || r.h.bytes(&id) > 3_000_000).await;
	std::fs::rename(&usb, &away).unwrap();
	let why = State::Paused(Reason::Unreadable);
	until("both know", SOON, || r.c.is(&id, why) && r.h.is(&id, why)).await;
	assert_eq!(
		stored(&r.c.config.state_dir)[0].reason,
		Some(Reason::Unreadable)
	);
	r.up().resume(&id);
	secs(1).await;
	assert!(r.c.is(&id, why), "still not there");
	std::fs::rename(&away, &usb).unwrap();
	r.pair.impair(Link::delay_ms(5));
	r.up().resume(&id);
	r.done(&id, LONG).await;
	assert_same(&usb, &r.h.saved());
	assert_eq!(r.c.status(&id).unwrap().problem_count, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_disk_pauses_and_goes_on_once_there_is_room() {
	let room = Arc::new(AtomicU64::new(3_000_000));
	let full = room.clone();
	let r = rig_with("full", 690, move |h, _| {
		// Free space is reported as plenty; the writes fail, as on a disk others fill up too.
		h.before_write = Some(Arc::new(move |w| {
			let left = full.load(SeqCst).checked_sub(w.len);
			full.store(left.ok_or(Reason::NoSpace)?, SeqCst);
			Ok(())
		}));
	})
	.await;
	r.c.file("a.bin", 8_000_000);
	let id = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
	let why = State::Paused(Reason::NoSpace);
	until("both sides know", SOON, || {
		r.h.is(&id, why) && r.c.is(&id, why)
	})
	.await;
	assert!(!r.h.saved().join("a.bin").exists());
	room.store(u64::MAX, SeqCst);
	r.up().resume(&id);
	r.done(&id, LONG).await;
	assert_same(&r.c.src(), &r.h.saved());
}

#[tokio::test(flavor = "multi_thread")]
async fn several_at_once_and_more_waiting() {
	let r = rig("several", 700).await;
	let mut ids = Vec::new();
	for i in 0..8 {
		let f = r.c.file(&format!("{i}.bin"), 1_500_000 + i);
		ids.push(r.up().send(vec![Source::path(f)], ""));
	}
	for id in &ids {
		r.done(id, LONG).await;
	}
	assert_same(&r.c.src(), &r.h.saved());
	assert!(r.c.states.lock().unwrap().contains(&State::Waiting));
}

/// Another device that learned the id of a transfer gets nothing of it and does no harm to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_foreign_device_with_the_same_id() {
	let r = rig("foreign", 710).await;
	r.pair.impair(Link::delay_ms(5).rate(30_000, 100));
	r.c.file("Game/a.bin", 20_000_000);
	let id = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	until("a part", SOON, || r.h.bytes(&id) > 5_000_000).await;
	r.up().pause(&id);
	until("paused", SOON, || {
		r.h.is(&id, State::Paused(Reason::Paused))
	})
	.await;

	let (node, _) = r.pair.world.node(NetworkMode::Auto).await;
	let thief = Side::new("foreign-t");
	thief.file("Game/a.bin", 1000);
	std::fs::create_dir_all(&thief.config.state_dir).unwrap();
	let job = format!("job-{id}.json");
	let text = std::fs::read_to_string(r.c.config.state_dir.join(&job)).unwrap();
	let text = text
		.replace(r.c.src().to_str().unwrap(), thief.src().to_str().unwrap())
		.replace("\"paused\":true", "\"paused\":false");
	std::fs::write(thief.config.state_dir.join(&job), text).unwrap();
	let mut session = node.connect(r.pair.id).await.expect("connect");
	assert_eq!(
		authenticate(&mut session, "").await.unwrap(),
		AuthOutcome::Accepted
	);
	let other = Client::with_files(session, Play::fixed(STREAM), Some(thief.config.clone())).await;
	until("the thief's own copy", SOON, || thief.is(&id, State::Done)).await;
	assert_eq!(
		std::fs::read(r.h.saved().join("Game (1)/a.bin"))
			.unwrap()
			.len(),
		1000
	);
	other.bye();
	drop(other);

	r.pair.impair(Link::delay_ms(5));
	r.up().resume(&id);
	until("the real one", LONG, || r.c.is(&id, State::Done)).await;
	assert_same(&r.c.src().join("Game"), &r.h.saved().join("Game"));
}

/// A file that is written to while it is read is sent again, or reported; never saved torn.
#[tokio::test(flavor = "multi_thread")]
async fn files_that_change_meanwhile() {
	let r = rig("changing", 720).await;
	let quiet = r.c.file("Game/a.bin", 3_000_000);
	let busy = r.c.file("Game/log.txt", 2_000_000);
	let stop = Arc::new(AtomicBool::new(false));
	let s = stop.clone();
	let b = busy.clone();
	let writer = std::thread::spawn(move || {
		use std::io::Write;
		let mut f = std::fs::File::options().append(true).open(b).unwrap();
		while !s.load(SeqCst) {
			f.write_all(b"line\n").unwrap();
			std::thread::sleep(Duration::from_millis(2));
		}
	});
	let id = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	r.done(&id, LONG).await;
	stop.store(true, SeqCst);
	writer.join().unwrap();
	let s = r.c.status(&id).unwrap();
	assert_eq!(
		(
			s.problem_count,
			s.problems[0].path.as_str(),
			s.problems[0].reason
		),
		(1, "Game/log.txt", Reason::Changed)
	);
	assert_eq!(r.h.status(&id).unwrap().problem_count, 1);
	assert_eq!(
		tree(&r.h.saved()).into_keys().collect::<Vec<_>>(),
		["Game", "Game/a.bin"]
	);
	assert!(
		std::fs::read(quiet).unwrap() == std::fs::read(r.h.saved().join("Game/a.bin")).unwrap()
	);
}

/// What the host does not share, and a host that takes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn refusals_are_told() {
	let r = rig_with("refuse", 730, |h, _| {
		h.accept = transfer::accept_requested()
	})
	.await;
	let id = r
		.up()
		.fetch("../../etc/passwd-not-there", false, r.c.saved());
	until("not found", SOON, || {
		r.c.is(&id, State::Failed(Reason::NotFound))
	})
	.await;
	let f = r.c.file("a", 10);
	let id = r.up().send(vec![Source::path(f)], "");
	until("refused", SOON, || {
		r.c.is(&id, State::Failed(Reason::Refused))
	})
	.await;
	assert!(tree(&r.h.saved()).is_empty() && tree(&r.c.saved()).is_empty());
	assert!(stored(&r.c.config.state_dir).is_empty());
}

/// Speed and the effect on the stream; prints, asserts nothing about them. Run it alone and
/// optimized: `cargo test --release --test session_e2e -- --ignored --nocapture measure_files`.
#[ignore = "a measurement"]
#[tokio::test(flavor = "multi_thread")]
async fn measure_files() {
	let lossy = |l: f64| Link::delay_ms(3).loss(l);
	for (i, (name, link)) in [
		("no limit", Link::delay_ms(1)),
		("100 Mbit/s", Link::delay_ms(3).rate(100_000, 150)),
		("100 Mbit/s, 1 % loss", lossy(0.01).rate(100_000, 150)),
		("100 Mbit/s, 5 % loss", lossy(0.05).rate(100_000, 150)),
		("100 Mbit/s, 10 % loss", lossy(0.10).rate(100_000, 150)),
		(
			"100 Mbit/s, reordering",
			Link::delay_ms(3).reorder(0.1, 8).rate(100_000, 150),
		),
		("30 Mbit/s", Link::delay_ms(10).rate(30_000, 200)),
	]
	.into_iter()
	.enumerate()
	{
		let r = rig(&format!("measure{i}"), 800 + i as u64).await;
		r.pair.impair(link);
		let log = r.client.log.clone();
		let sample = || {
			(
				log.frames(),
				log.audio_ok.load(SeqCst),
				log.audio_lost.load(SeqCst),
				log.nacks.load(SeqCst),
			)
		};
		secs(3).await;
		log.longest_gap_ms.store(0, SeqCst);
		let a = sample();
		secs(10).await;
		let b = sample();
		let gap = log.longest_gap_ms.swap(0, SeqCst);
		r.h.file("a.bin", 1 << 30);
		let id = r
			.down()
			.send(vec![Source::path(r.h.src().join("a.bin"))], "");
		secs(3).await;
		log.longest_gap_ms.store(0, SeqCst);
		let (c, at, t) = (sample(), r.c.bytes(&id), tokio::time::Instant::now());
		while t.elapsed() < Duration::from_secs(10) && !r.c.is(&id, State::Done) {
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
		let (d, took) = (sample(), t.elapsed().as_secs_f64());
		let mbit = (r.c.bytes(&id) - at) as f64 * 8e-6 / took;
		eprintln!(
			"MEASURE {name}: copy {mbit:.1} Mbit/s over {took:.1} s | without: {} frames, gap {gap} ms, audio lost {}, nacks {} | with: {} frames, gap {} ms, audio lost {}, nacks {}",
			b.0 - a.0,
			b.2 - a.2,
			b.3 - a.3,
			d.0 - c.0,
			log.longest_gap_ms.load(SeqCst),
			d.2 - c.2,
			d.3 - c.3,
		);
	}
}
