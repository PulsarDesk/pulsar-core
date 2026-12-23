//! Copies across windows, restarts of the app, refusing hosts, and a relay with a data limit.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;

use pulsar_core::service::{accept, authenticate, need_password, AuthOutcome, DataMsg};
use pulsar_core::transfer::{
	stored, Existing, Item, Peer, ReadAt, Reason, Source, State, Status, Transfers, Tree,
};

use super::s6_files::{assert_same, connect, rig, rig_with, tree, Side, LONG, STREAM};
use super::*;

/// The same settings in a new run of the app: nothing but the stored files is left.
fn restarted(side: &Side) -> Side {
	let new = Side::new(&format!(
		"{}-again",
		side.dir.file_name().unwrap().to_string_lossy()
	));
	std::fs::create_dir_all(&new.config.state_dir).unwrap();
	for f in std::fs::read_dir(&side.config.state_dir).unwrap().flatten() {
		std::fs::copy(f.path(), new.config.state_dir.join(f.file_name())).unwrap();
	}
	new
}

/// Two windows show one host. One is closed: what it copied goes on in the other, both ways.
#[tokio::test(flavor = "multi_thread")]
async fn a_closed_window_leaves_its_copies_to_the_other() {
	let r = rig("windows", 900).await;
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	let second = connect(&r.pair, &r.c).await;
	r.c.file("Up/a.bin", 40_000_000);
	r.h.file("Down/b.bin", 20_000_000);
	r.c.file("last.bin", 1_000);
	// They run in the first window; the third waits there for a free place.
	let up = r.up().send(vec![Source::path(r.c.src().join("Up"))], "");
	let down = r.up().fetch("Down", true, r.c.saved());
	until("both run", SOON, || {
		r.h.bytes(&up) > 3_000_000 && r.c.bytes(&down) > 3_000_000
	})
	.await;
	r.client.bye();
	until("the window is closed", SOON, || {
		r.client.log.ended().is_some()
	})
	.await;
	for id in [&up, &down] {
		until("it goes on", SOON, || {
			(r.c.is(id, State::Running) || r.c.is(id, State::Done)) && r.c.bytes(id) > 2_000_000
		})
		.await;
	}
	// What the closed window is still told counts as well.
	let last = r
		.up()
		.send(vec![Source::path(r.c.src().join("last.bin"))], "");
	for id in [&up, &down, &last] {
		r.done(id, LONG).await;
	}
	assert_same(&r.c.src(), &r.h.saved());
	assert_same(&r.h.src(), &r.c.saved());
	assert!(second.log.ended().is_none());
}

/// The other window can pause, continue and cancel it.
#[tokio::test(flavor = "multi_thread")]
async fn any_window_controls_a_copy() {
	let r = rig("control2", 901).await;
	r.pair.impair(Link::delay_ms(5).rate(40_000, 100));
	r.c.file("a.bin", 30_000_000);
	let id = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
	until("it runs", SOON, || r.h.bytes(&id) > 2_000_000).await;
	let second = connect(&r.pair, &r.c).await;
	// (A new session takes over what runs, as the old one may be dead already.)
	until("it runs on", SOON, || r.h.bytes(&id) > 6_000_000).await;
	let paused = State::Paused(Reason::Paused);
	for t in [r.up(), second.transfers.as_ref().unwrap()] {
		t.pause(&id);
		until("paused", SOON, || {
			r.c.is(&id, paused) && r.h.is(&id, paused)
		})
		.await;
		t.resume(&id);
		until("it goes on", SOON, || r.h.is(&id, State::Running)).await;
	}
	r.up().cancel(&id);
	let over = State::Failed(Reason::Cancelled);
	until("cancelled", SOON, || r.c.is(&id, over) && r.h.is(&id, over)).await;
	assert!(tree(&r.h.saved()).is_empty());
	assert!(stored(&r.c.config.state_dir).is_empty());
}

/// A new run of the app hears at once what is unfinished, how far it is and why it stands still.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_unfinished_is_told_at_the_start() {
	let mut r = rig("told", 902).await;
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	r.c.file("Game/a.bin", 30_000_000);
	r.h.file("b.bin", 30_000_000);
	let up = r.up().send(vec![Source::path(r.c.src().join("Game"))], "");
	let down = r.up().fetch("b.bin", false, r.c.saved());
	// Each at once: the other one gets the whole link as soon as one stands still.
	tokio::join!(
		async {
			until("up runs", SOON, || r.h.bytes(&up) > 5_000_000).await;
			r.up().pause(&up);
		},
		async {
			until("down runs", SOON, || r.c.bytes(&down) > 5_000_000).await;
			r.up().pause(&down);
		}
	);
	let why = State::Paused(Reason::Paused);
	until("paused", SOON, || r.c.is(&up, why) && r.c.is(&down, why)).await;
	let (sent, got) = (r.c.bytes(&up), r.c.bytes(&down));
	r.client.bye();
	until("left", SOON, || r.client.log.ended().is_some()).await;

	let again = restarted(&r.c);
	let left = stored(&again.config.state_dir);
	assert_eq!(left.len(), 2);
	for s in &left {
		assert_eq!((s.paused, s.reason), (true, Some(Reason::Paused)));
		assert!(s.outgoing == (s.id == up));
		assert_eq!(s.bytes_total, Some(30_000_000), "{s:?}");
		let at = if s.outgoing { sent } else { got };
		assert!(s.bytes > 0 && s.bytes <= at, "{} of {at}", s.bytes);
	}
	r.client = connect(&r.pair, &again).await;
	until("told", SOON, || again.is(&up, why) && again.is(&down, why)).await;
	for id in [&up, &down] {
		let s = again.status(id).unwrap();
		assert!(
			s.bytes > 3_000_000 && s.bytes_total == Some(30_000_000),
			"{s:?}"
		);
	}
	secs(1).await;
	assert!(again.is(&up, why), "it waits for the user");
	r.pair.impair(Link::delay_ms(5));
	r.up().resume(&up);
	r.up().resume(&down);
	until("done", LONG, || {
		again.is(&up, State::Done) && again.is(&down, State::Done)
	})
	.await;
	assert_same(&r.c.src(), &r.h.saved());
	assert_same(&r.h.src(), &r.c.saved());
}

/// An app's own files: a folder with one big file.
struct Doc(Arc<Vec<u8>>);

impl ReadAt for Doc {
	fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
		let rest = &self.0[self.0.len().min(offset as usize)..];
		let n = rest.len().min(buf.len());
		buf[..n].copy_from_slice(&rest[..n]);
		Ok(n)
	}
}

impl Tree for Doc {
	fn item(&self, id: &str) -> std::io::Result<Item> {
		Ok(Item {
			id: id.into(),
			name: "film.mkv".into(),
			folder: id.is_empty(),
			size: if id.is_empty() {
				0
			} else {
				self.0.len() as u64
			},
			modified: 1_700_000_000_000,
		})
	}
	fn list(&self, _: &str) -> std::io::Result<Vec<Item>> {
		Ok(vec![self.item("content://film")?])
	}
	fn open(&self, _: &str) -> std::io::Result<Box<dyn ReadAt>> {
		Ok(Box::new(Doc(self.0.clone())))
	}
}

/// Picked documents, a folder with a filter, and an open file: after a restart they go on if the
/// app can make them again, and are given up with a reason if not.
#[tokio::test(flavor = "multi_thread")]
async fn sources_only_the_app_can_make_after_a_restart() {
	let mut written = None;
	let mut r = rig_with("sources", 903, |h, _| {
		written = Some(super::s6_files::count_writes(h))
	})
	.await;
	let written = written.unwrap();
	let film = Arc::new(std::fs::read(r.c.file("film", 12_000_000)).unwrap());
	r.c.file("Home/a.bin", 12_000_000);
	r.c.file("Home/private/key", 100);
	let filtered =
		|home: &Path| Source::path(home.join("Home")).filter(|p| !p.ends_with("private"));
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	let picked = |d: &Arc<Vec<u8>>| Source::tree("Films", Arc::new(Doc(d.clone())));
	let open = std::fs::File::open(r.c.src().join("film")).unwrap();
	let fd = {
		use std::os::fd::AsRawFd;
		format!("/proc/self/fd/{}", open.as_raw_fd())
	};
	let sources = [
		picked(&film).key("doc 1"),
		filtered(&r.c.src()).key("home"),
		picked(&film),
		filtered(&r.c.src()),
		Source::path(&fd).named("open.bin").key("fd"),
		Source::path(&fd).named("unkeyed.bin"),
	];
	let ids = sources.map(|s| r.up().send(vec![s], ""));
	until("two run", LONG, || {
		r.h.bytes(&ids[0]) > 5_000_000 && r.h.bytes(&ids[1]) > 5_000_000
	})
	.await;
	r.client.bye();
	until("left", SOON, || r.client.log.ended().is_some()).await;
	let lost = State::Paused(Reason::Disconnected);
	until("told", SOON, || ids.iter().all(|id| r.c.is(id, lost))).await;

	let mut again = restarted(&r.c);
	let names: Vec<_> = stored(&again.config.state_dir)
		.into_iter()
		.map(|s| s.id)
		.collect();
	for (i, id) in ids.iter().enumerate() {
		assert_eq!(names.contains(id), [0, 1, 4].contains(&i), "{i}");
	}
	let (src, f) = (r.c.src(), film.clone());
	again.config.restore = Arc::new(move |key| match key {
		"doc 1" => Some(picked(&f)),
		"home" => Some(filtered(&src)),
		// A path of an open file, but not the old one.
		_ => None,
	});
	let before = written.load(SeqCst);
	r.pair.impair(Link::delay_ms(5));
	r.client = connect(&r.pair, &again).await;
	for id in &ids[..2] {
		until("it goes on", LONG, || again.is(id, State::Done)).await;
	}
	assert!(
		written.load(SeqCst) - before < 16_000_000,
		"not from the start"
	);
	for id in &ids[2..4] {
		until("told", SOON, || {
			again.is(id, State::Failed(Reason::SourceLost))
		})
		.await;
	}
	until("told", SOON, || {
		again.is(&ids[4], State::Paused(Reason::SourceLost))
	})
	.await;
	assert!(again.status(&ids[5]).is_none(), "never stored");
	// (Their names came first or second.)
	let there = |id: &str| r.h.status(id).unwrap().saved[0].clone();
	assert!(std::fs::read(there(&ids[0]).join("film.mkv")).unwrap() == *film);
	let home: Vec<_> = tree(&there(&ids[1])).into_keys().collect();
	assert_eq!(home, ["a.bin"]);
}

/// The app could not make a source again when the session started. The next one asks it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_is_back_later_goes_on() {
	let mut r = rig("later", 919).await;
	let film = Arc::new(std::fs::read(r.c.file("film", 12_000_000)).unwrap());
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	let picked = Source::tree("Films", Arc::new(Doc(film.clone())));
	let id = r.up().send(vec![picked.key("doc")], "");
	until("it runs", LONG, || r.h.bytes(&id) > 3_000_000).await;
	r.client.bye();
	until("left", SOON, || r.client.log.ended().is_some()).await;
	let mut again = restarted(&r.c);
	let there = Arc::new(AtomicBool::new(false));
	let (t, f) = (there.clone(), film.clone());
	again.config.restore = Arc::new(move |_| {
		let source = Source::tree("Films", Arc::new(Doc(f.clone())));
		t.load(SeqCst).then_some(source)
	});
	r.client = connect(&r.pair, &again).await;
	let why = State::Paused(Reason::SourceLost);
	until("told", SOON, || again.is(&id, why)).await;
	r.client.bye();
	until("left", SOON, || r.client.log.ended().is_some()).await;
	there.store(true, SeqCst);
	r.client = connect(&r.pair, &again).await;
	until("done", LONG, || again.is(&id, State::Done)).await;
}

/// A callback of the app panics: the copy stands still with a word instead of hanging.
#[tokio::test(flavor = "multi_thread")]
async fn a_callback_that_panics() {
	let broken = Arc::new(AtomicBool::new(true));
	let b = broken.clone();
	let r = rig_with("panics", 920, move |h, _| {
		h.before_write = Some(Arc::new(move |w| {
			assert!(
				w.len == 0 || !b.load(SeqCst),
				"(this one is meant to happen)"
			);
			Ok(())
		}));
	})
	.await;
	r.c.file("a.bin", 9_000_000);
	let id = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
	let why = State::Paused(Reason::Other);
	until("both know", SOON, || r.c.is(&id, why) && r.h.is(&id, why)).await;
	broken.store(false, SeqCst);
	r.up().resume(&id);
	r.done(&id, LONG).await;
	assert_same(&r.c.src(), &r.h.saved());
}

/// Within one run a filter and picked documents go on after a dropped connection by themselves.
#[tokio::test(flavor = "multi_thread")]
async fn a_filter_goes_on_after_a_dropped_connection() {
	let mut r = rig("refilter", 904).await;
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	r.c.file("Home/a.bin", 20_000_000);
	r.c.file("Home/z/key", 100);
	let home = Source::path(r.c.src().join("Home")).filter(|p| !p.ends_with("z"));
	let id = r.up().send(vec![home], "");
	until("it runs", SOON, || r.h.bytes(&id) > 6_000_000).await;
	drop(r.client);
	until("told", SOON, || {
		r.c.is(&id, State::Paused(Reason::Disconnected))
	})
	.await;
	r.pair.impair(Link::delay_ms(5));
	r.client = connect(&r.pair, &r.c).await;
	r.done(&id, LONG).await;
	let got: Vec<_> = tree(&r.h.saved()).into_keys().collect();
	assert_eq!(got, ["Home", "Home/a.bin"]);
}

/// Given up while it runs, and the session is over before the other side heard it: it is told when
/// it is connected next, and its partial file goes. Then nothing is left of it on either side.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_the_other_side_did_not_hear() {
	let mut r = rig("unheard", 935).await;
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	r.c.file("a.bin", 30_000_000);
	r.h.file("b.bin", 30_000_000);
	let up = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
	let down = r.up().fetch("b.bin", false, r.c.saved());
	for (side, id) in [(&r.h, &up), (&r.c, &down)] {
		until("it runs", SOON, || side.bytes(id) > 3_000_000).await;
	}
	// Nothing gets through any more.
	r.pair.impair(Link {
		down: true,
		..Link::delay_ms(5)
	});
	for id in [&up, &down] {
		r.up().cancel(id);
		until("given up here", SOON, || r.c.is(id, CANCELLED)).await;
	}
	drop(r.client);
	let lost = State::Paused(Reason::Disconnected);
	until("the host lost it", LONG, || r.h.is(&up, lost)).await;
	assert!(stored(&r.c.config.state_dir).is_empty());
	r.pair.impair(Link::delay_ms(5));
	r.client = connect(&r.pair, &r.c).await;
	until("the host knows", SOON, || r.h.is(&up, CANCELLED)).await;
	let empty = |d: &Path| std::fs::read_dir(d).map_or(0, Iterator::count) == 0;
	until("no partial file is left", SOON, || {
		empty(&r.h.saved()) && empty(&r.c.saved())
	})
	.await;
	let jobs = |s: &Side| {
		let d = std::fs::read_dir(&s.config.state_dir).unwrap().flatten();
		d.filter(|f| f.file_name().to_string_lossy().starts_with("job-"))
			.count()
	};
	until("no job is left", SOON, || jobs(&r.c) == 0).await;
}

/// The other side is told what is wrong with the target.
#[tokio::test(flavor = "multi_thread")]
async fn the_drive_of_the_target_is_gone() {
	let there = Arc::new(AtomicBool::new(true));
	let t = there.clone();
	let r = rig_with("drive", 905, move |h, _| {
		let is_there = move || t.load(SeqCst).then_some(()).ok_or(Reason::NoDrive);
		let (ask, saved) = (is_there.clone(), h.accept.clone());
		h.accept = Arc::new(move |o| ask().and_then(|_| saved(o)));
		h.before_write = Some(Arc::new(move |_| is_there()));
	})
	.await;
	r.pair.impair(Link::delay_ms(5).rate(60_000, 100));
	r.c.file("a.bin", 20_000_000);
	let id = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
	until("it runs", SOON, || r.h.bytes(&id) > 5_000_000).await;
	there.store(false, SeqCst);
	let why = State::Paused(Reason::NoDrive);
	until("both know", SOON, || r.c.is(&id, why) && r.h.is(&id, why)).await;
	r.up().resume(&id);
	secs(1).await;
	assert!(r.c.is(&id, why) && r.h.is(&id, why), "asked again");
	assert_eq!(
		stored(&r.c.config.state_dir)[0].reason,
		Some(Reason::NoDrive)
	);
	there.store(true, SeqCst);
	r.pair.impair(Link::delay_ms(5));
	r.up().resume(&id);
	r.done(&id, LONG).await;
	assert_same(&r.c.src(), &r.h.saved());
}

/// The host asks for the password again instead of serving: nothing waits for that without a word,
/// and once it serves the copy goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_wants_the_password_again() {
	let pair = Pair::new(906, NetworkMode::Auto).await;
	let (h, c) = (Side::new("locked-h"), Side::new("locked-c"));
	let (serves, asks) = (
		Arc::new(AtomicBool::new(false)),
		Arc::new(AtomicBool::new(false)),
	);
	let (node, config) = (pair.host_node.clone(), h.config.clone());
	let (open, asking) = (serves.clone(), asks.clone());
	let host = tokio::spawn(async move {
		let mut session = node.next_incoming().await.unwrap();
		let mut transfers = None;
		while let Some(b) = session.recv().await {
			if !open.load(SeqCst) {
				transfers = None;
				let _ = match asking.load(SeqCst) {
					true => need_password(&mut session).await,
					false => accept(&mut session).await,
				};
				continue;
			}
			if transfers.is_none() {
				transfers = Some(Transfers::start(&session, config.clone()).await);
			}
			transfers.as_ref().unwrap().on_payload(&b);
		}
	});
	let mut session = pair.connect().await.expect("connect");
	let r = authenticate(&mut session, "").await.expect("authenticate");
	assert_eq!(r, AuthOutcome::Accepted);
	asks.store(true, SeqCst);
	let t = Transfers::start(&session, c.config.clone()).await;
	let mine = t.clone();
	let client = tokio::spawn(async move {
		while let Some(b) = session.recv().await {
			mine.on_payload(&b);
		}
	});
	let f = c.file("a.bin", 3_000_000);
	let id = t.send(vec![Source::path(f)], "");
	let gone = State::Paused(Reason::Disconnected);
	until("told", SOON, || c.is(&id, gone)).await;
	assert_ne!(t.peer(), Peer::Old);
	serves.store(true, SeqCst);
	until("it goes on", SOON, || {
		c.is(&id, State::Done) && h.is(&id, State::Done)
	})
	.await;

	// Again in the middle of one.
	let f = c.file("b.bin", 40_000_000);
	let id = t.send(vec![Source::path(f)], "");
	until("it runs", SOON, || h.bytes(&id) > 1_000_000).await;
	serves.store(false, SeqCst);
	until("told", SOON, || c.is(&id, gone)).await;
	serves.store(true, SeqCst);
	until("it goes on", LONG, || {
		c.is(&id, State::Done) && h.is(&id, State::Done)
	})
	.await;
	assert_same(&c.src(), &h.saved());
	host.abort();
	client.abort();
}

/// Without control nothing waits for ever, on either side, and an old client is told once.
#[tokio::test(flavor = "multi_thread")]
async fn no_control_is_said() {
	let r = rig("denied", 907).await;
	r.host.view_only.store(true, SeqCst);
	r.h.file("a.bin", 1000);
	let id = r
		.down()
		.send(vec![Source::path(r.h.src().join("a.bin"))], "");
	let why = State::Paused(Reason::NoControl);
	until("told", SOON, || r.h.is(&id, why)).await;
	r.host.view_only.store(false, SeqCst);
	r.down().resume(&id);
	r.done(&id, LONG).await;

	drop(r); // One world at a time (see `World::with_limits`).
	let pair = Pair::new(908, NetworkMode::Auto).await;
	let h = Side::new("denied-old-h");
	let host = pair.host(Policy::unattended().files(h.config.clone()));
	let client = start(pair.connect().await.expect("connect"), Play::fixed(STREAM)).await;
	until("it streams", SOON, || client.log.frames() > 10).await;
	host.view_only.store(true, SeqCst);
	for id in 0..5 {
		client.data(DataMsg::FileBegin {
			id,
			name: "b.txt".into(),
			size: 5,
			chunks: 1,
		});
		client.data(DataMsg::FileChunk {
			id,
			index: 0,
			data: b"hello".to_vec(),
		});
		client.data(DataMsg::FileEnd { id });
	}
	let said = || client.log.listed.lock().unwrap().clone();
	until("told", SOON, || !said().is_empty()).await;
	secs(1).await;
	assert_eq!(
		said(),
		["No permission: the other device has not given you control"]
	);
	let t = host.transfers.lock().unwrap().clone().unwrap();
	assert_eq!(t.peer(), Peer::Old, "it sent the old way");
	assert!(tree(&h.saved()).is_empty());
	// Later once more, and another reason in other words.
	secs(2).await;
	host.view_only.store(false, SeqCst);
	client.data(DataMsg::FileBegin {
		id: 9,
		name: "c.txt".into(),
		size: u64::MAX / 4,
		chunks: u32::MAX,
	});
	until("told", SOON, || said().len() == 2).await;
	assert_ne!(said()[0], said()[1]);
}

// ---- A relay with a data limit ----

const TOTAL: u64 = 40_000_000;

/// 40 Mbit/s. On a link without a rate many MB are on their way when a copy stops, much of a limit
/// as small as `TOTAL`: up to 96 % of it was used on a busy CI machine.
fn real_link() -> Link {
	Link::delay_ms(5).rate(40_000, 100)
}

/// The relay drops everything after `TOTAL` bytes. Tells the host, the client, or nobody.
async fn limited(seed: u64, name: &str, told: [bool; 2]) -> (Pair, Side, Side) {
	let limits = pulsar_relay::Limits {
		per_session_total: Some(TOTAL),
		..Default::default()
	};
	let world = World::with_limits(seed, limits).await;
	let pair = Pair::in_world(world, NetworkMode::RelayOnly).await;
	for (node, tell) in [pair.h, pair.c].into_iter().zip(told) {
		pair.world.tell_total(node, if tell { TOTAL } else { 0 });
	}
	pair.impair(real_link());
	let sides = ["h", "c"].map(|s| Side::new(&format!("{name}-{s}")));
	let [h, c] = sides;
	(pair, h, c)
}

/// What the relay counts: the payloads, without its own wrapping.
fn through(pair: &Pair) -> u64 {
	pair.world.count(pair.h, End::Relay).bytes + pair.world.count(pair.c, End::Relay).bytes
}

/// The copy leaves about a quarter of the limit to the picture.
fn stopped_in_time(used: u64) -> bool {
	used > TOTAL * 65 / 100 && used < TOTAL * 85 / 100
}

/// Whichever side was told, and whoever sends: the copy stops in time, says why on both sides, and
/// the picture goes on. Only the user can continue it, in another session.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_stops_before_the_relays_data_limit() {
	for (i, (told, up)) in [
		([true, false], true),
		([false, true], true),
		([false, true], false),
	]
	.into_iter()
	.enumerate()
	{
		let (pair, h, c) = limited(910 + i as u64, &format!("total{i}"), told).await;
		let host = pair.host(Policy::unattended().files(h.config.clone()));
		let mut client = connect(&pair, &c).await;
		let from = if up { &c } else { &h };
		from.file("a.bin", 34_000_000);
		let start = |t: Transfers| t.send(vec![Source::path(from.src().join("a.bin"))], "");
		let id = start(if up {
			client.transfers.clone().unwrap()
		} else {
			host.transfers.lock().unwrap().clone().unwrap()
		});
		let why = State::Paused(Reason::RelayLimit);
		until("both know", LONG, || h.is(&id, why) && c.is(&id, why)).await;
		let used = through(&pair);
		eprintln!(
			"stopped at {used} of {TOTAL}, {} copied",
			c.bytes(&id).max(h.bytes(&id))
		);
		assert!(stopped_in_time(used), "{used}");
		assert_eq!(
			stored(&from.config.state_dir)[0].reason,
			Some(Reason::RelayLimit)
		);
		// Not in this session.
		client.transfers.as_ref().unwrap().resume(&id);
		secs(2).await;
		assert!(h.is(&id, why) && c.is(&id, why));
		let frames = client.log.frames();
		secs(3).await;
		assert!(client.log.frames() > frames + 150, "the picture goes on");
		assert!(client.log.ended().is_none());

		// Nor by itself in the next one.
		client.bye();
		until("left", SOON, || client.log.ended().is_some()).await;
		client = connect(&pair, &c).await;
		secs(3).await;
		assert!(h.is(&id, why) && c.is(&id, why));
		client.transfers.as_ref().unwrap().resume(&id);
		until("done", LONG, || {
			h.is(&id, State::Done) && c.is(&id, State::Done)
		})
		.await;
		assert_same(&from.src(), &if up { h.saved() } else { c.saved() });
	}
}

/// Dropping the connection again and again does not get round it either.
#[tokio::test(flavor = "multi_thread")]
async fn reconnects_do_not_get_round_the_data_limit() {
	let (pair, h, c) = limited(915, "round", [true, true]).await;
	let _host = pair.host(Policy::unattended().files(h.config.clone()));
	c.file("a.bin", 60_000_000);
	let mut client = connect(&pair, &c).await;
	let id = client
		.transfers
		.as_ref()
		.unwrap()
		.send(vec![Source::path(c.src().join("a.bin"))], "");
	let why = State::Paused(Reason::RelayLimit);
	let mut sessions = 1;
	for at in [10_000_000, 20_000_000, 40_000_000, 60_000_000] {
		until("it runs", LONG, || h.bytes(&id) >= at || c.is(&id, why)).await;
		if c.is(&id, why) {
			break;
		}
		client.bye();
		until("left", SOON, || client.log.ended().is_some()).await;
		client = connect(&pair, &c).await;
		sessions += 1;
	}
	assert!(c.is(&id, why) && sessions == 3, "{sessions}");
	let got = h.bytes(&id);
	assert!(got > 18_000_000 && got < 30_000_000, "{got}");
}

/// A relay that says nothing: as before, the copy runs until the relay drops the session.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_does_not_tell_its_limit() {
	let (pair, h, c) = limited(916, "untold", [false, false]).await;
	let _host = pair.host(Policy::unattended().files(h.config.clone()));
	c.file("a.bin", 60_000_000);
	let client = connect(&pair, &c).await;
	let t = client.transfers.clone().unwrap();
	let id = t.send(vec![Source::path(c.src().join("a.bin"))], "");
	until("the session is over", LONG, || client.log.ended().is_some()).await;
	until("told", SOON, || {
		c.is(&id, State::Paused(Reason::Disconnected))
	})
	.await;
	assert!(h.bytes(&id) > 25_000_000, "{}", h.bytes(&id));
}

/// The real thing, without the test's help.
#[tokio::test(flavor = "multi_thread")]
async fn the_relay_itself_tells_its_limit() {
	let limits = pulsar_relay::Limits {
		per_session_total: Some(TOTAL),
		..Default::default()
	};
	let world = World::with_limits(918, limits).await;
	let pair = Pair::in_world(world, NetworkMode::RelayOnly).await;
	pair.impair(real_link());
	let (h, c) = (Side::new("real-h"), Side::new("real-c"));
	let _host = pair.host(Policy::unattended().files(h.config.clone()));
	c.file("a.bin", 45_000_000);
	let client = connect(&pair, &c).await;
	let t = client.transfers.clone().unwrap();
	let id = t.send(vec![Source::path(c.src().join("a.bin"))], "");
	let why = State::Paused(Reason::RelayLimit);
	until("both know", LONG, || h.is(&id, why) && c.is(&id, why)).await;
	let used = through(&pair);
	assert!(stopped_in_time(used), "{used}");
	assert!(client.log.ended().is_none());
}

/// On a direct path there is no such limit.
#[tokio::test(flavor = "multi_thread")]
async fn a_direct_path_has_no_data_limit() {
	let limits = pulsar_relay::Limits {
		per_session_total: Some(5_000_000),
		..Default::default()
	};
	let world = World::with_limits(917, limits).await;
	let pair = Pair::in_world(world, NetworkMode::Auto).await;
	pair.world.tell_total(pair.h, 5_000_000);
	pair.world.tell_total(pair.c, 5_000_000);
	let (h, c) = (Side::new("direct-h"), Side::new("direct-c"));
	let _host = pair.host(Policy::unattended().files(h.config.clone()));
	let client = connect(&pair, &c).await;
	c.file("a.bin", 20_000_000);
	let t = client.transfers.as_ref().unwrap();
	let id = t.send(vec![Source::path(c.src().join("a.bin"))], "");
	until("done", LONG, || {
		h.is(&id, State::Done) && c.is(&id, State::Done)
	})
	.await;
	assert_same(&c.src(), &h.saved());
}

/// The serialized form is what the apps hand to their pages.
#[test]
fn a_status_as_json() {
	let s = Status {
		state: State::Paused(Reason::RelayLimit),
		saved: vec!["/a".into()],
		saved_count: 1,
		..Status::default()
	};
	let v = serde_json::to_value(&s).unwrap();
	assert_eq!(
		(&v["state"], &v["reason"]),
		(&"paused".into(), &"relay_limit".into())
	);
	assert_eq!(
		(&v["question"], &v["saved"][0]),
		(&serde_json::Value::Null, &"/a".into())
	);
	assert_eq!(serde_json::to_value(Existing::Update).unwrap(), "update");
}

// ---- What the user says the moment a state is told ----

/// Calls the engine from the very callback that tells a state, once each time it is armed.
#[derive(Clone, Default)]
struct Quick(Arc<std::sync::Mutex<Inner>>);

#[derive(Default)]
struct Inner {
	engine: Option<Transfers>,
	armed: Option<(State, Then)>,
}

type Say = fn(&Transfers, &str);
type Then = Box<dyn FnOnce(&Transfers, &str) + Send>;

impl Quick {
	fn listen(&self, config: &mut pulsar_core::transfer::Config) {
		let (me, tell) = (self.clone(), config.on_status.clone());
		config.on_status = Arc::new(move |s| {
			let (id, state) = (s.id.clone(), s.state);
			tell(s);
			let mut g = me.0.lock().unwrap();
			if g.armed.as_ref().is_some_and(|(when, _)| *when == state) {
				let say = g.armed.take().unwrap().1;
				say(g.engine.as_ref().unwrap(), &id);
			}
		});
	}

	fn arm(&self, engine: &Transfers, when: State, say: Say) {
		self.arm_with(engine, when, say);
	}

	fn arm_with(
		&self,
		engine: &Transfers,
		when: State,
		say: impl FnOnce(&Transfers, &str) + Send + 'static,
	) {
		let then: Then = Box::new(say);
		let mut g = self.0.lock().unwrap();
		(g.engine, g.armed) = (Some(engine.clone()), Some((when, then)));
	}

	fn done(&self) -> bool {
		self.0.lock().unwrap().armed.is_none()
	}
}

const PAUSED: State = State::Paused(Reason::Paused);
const CANCELLED: State = State::Failed(Reason::Cancelled);

async fn quick_rig(name: &str, seed: u64) -> (super::s6_files::Rig, [Quick; 2]) {
	let quick = [Quick::default(), Quick::default()];
	let q = quick.clone();
	let r = rig_with(name, seed, move |h, c| {
		q[0].listen(h);
		q[1].listen(c);
	})
	.await;
	(r, quick)
}

/// `resume` the moment `Paused` is told: whoever paused, whoever sends, and with lost packets.
#[tokio::test(flavor = "multi_thread")]
async fn resume_at_once_is_not_lost() {
	for (i, up) in [true, false].into_iter().enumerate() {
		let (r, quick) = quick_rig(&format!("quick{i}"), 930 + i as u64).await;
		let id = if up {
			r.c.file("a.bin", 200_000_000);
			r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "")
		} else {
			r.h.file("a.bin", 200_000_000);
			r.up().fetch("a.bin", false, r.c.saved())
		};
		let engines = [r.down(), r.up().clone()];
		let to = if up { &r.h } else { &r.c };
		for round in 0..24 {
			let loss = if round < 12 { 0.0 } else { 0.05 };
			r.pair
				.impair(Link::delay_ms(5).rate(40_000, 100).loss(loss));
			let (pauses, resumes) = (round % 2, round / 2 % 2);
			let at = to.bytes(&id);
			until("it runs", LONG, || to.bytes(&id) > at + 500_000).await;
			quick[resumes].arm(&engines[resumes], PAUSED, |t, id| t.resume(id));
			engines[pauses].pause(&id);
			until("it was paused", SOON, || quick[resumes].done()).await;
			let at = to.bytes(&id);
			until(&format!("up {up}, round {round}: it goes on"), SOON, || {
				to.bytes(&id) > at + 300_000
			})
			.await;
		}
		r.pair.impair(Link::delay_ms(5));
		r.done(&id, LONG).await;
		assert_same(&r.c.src(), &r.h.saved());
		assert_same(&r.h.src(), &r.c.saved());
		quick
			.iter()
			.for_each(|q| *q.0.lock().unwrap() = Inner::default());
	}
}

/// Several words at once: the last one counts, on both sides.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_word_counts() {
	let (r, quick) = quick_rig("words", 932).await;
	r.pair.impair(Link::delay_ms(5).rate(40_000, 100));
	r.c.file("a.bin", 60_000_000);
	let source = || vec![Source::path(r.c.src().join("a.bin"))];
	let mut id = r.up().send(source(), "");
	let engines = [r.down(), r.up().clone()];
	let both = |id: &str, s| r.c.is(id, s) && r.h.is(id, s);
	for round in 0..12 {
		let t = &engines[round % 2];
		let runs = |id: &str| r.h.is(id, State::Running) && r.c.is(id, State::Running);
		until("it runs", SOON, || runs(&id) && r.h.bytes(&id) > 300_000).await;
		match round / 2 % 6 {
			0 => {
				t.pause(&id);
				t.resume(&id);
				secs(1).await;
			}
			1 => {
				t.pause(&id);
				t.resume(&id);
				t.pause(&id);
				until("paused", SOON, || both(&id, PAUSED)).await;
				secs(1).await;
				assert!(both(&id, PAUSED), "round {round}");
				t.resume(&id);
			}
			2 => {
				let q = &quick[round % 2];
				q.arm(t, PAUSED, |t, id| {
					t.resume(id);
					t.cancel(id);
				});
				t.pause(&id);
				until("cancelled", SOON, || both(&id, CANCELLED)).await;
				secs(1).await;
				assert!(both(&id, CANCELLED), "round {round}");
				assert!(tree(&r.h.saved()).is_empty());
				assert!(stored(&r.c.config.state_dir).is_empty());
				assert!(stored(&r.h.config.state_dir).is_empty());
				id = r.up().send(source(), "");
			}
			3 => {
				let q = &quick[round % 2];
				q.arm(t, PAUSED, |t, id| t.cancel(id));
				t.pause(&id);
				until("cancelled", SOON, || both(&id, CANCELLED)).await;
				id = r.up().send(source(), "");
			}
			4 => {
				// The same files sent again are a way to go on, too.
				t.pause(&id);
				until("paused", SOON, || r.c.is(&id, PAUSED)).await;
				assert_eq!(r.up().send(source(), ""), id);
			}
			_ => {
				t.pause(&id);
				until("paused", SOON, || both(&id, PAUSED)).await;
				let q = &quick[round % 2];
				q.arm(t, State::Running, |t, id| t.pause(id));
				t.resume(&id);
				until("paused as it began", SOON, || q.done() && both(&id, PAUSED)).await;
				t.resume(&id);
			}
		}
	}
	quick
		.iter()
		.for_each(|q| *q.0.lock().unwrap() = Inner::default());
}

/// A fetch the other side has not answered yet can be paused and cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_on_its_way_can_be_stopped() {
	let r = rig("early", 933).await;
	r.h.file("a.bin", 3_000_000);
	until("known", SOON, || r.up().peer() == Peer::New).await;
	r.pair.impair(Link::delay_ms(150));
	let fetch = || r.up().fetch("a.bin", false, r.c.saved());
	let id = fetch();
	tokio::time::sleep(Duration::from_millis(100)).await;
	r.up().pause(&id);
	until("paused", SOON, || r.c.is(&id, PAUSED)).await;
	secs(2).await;
	assert!(r.c.is(&id, PAUSED) && tree(&r.c.saved()).is_empty());
	r.up().resume(&id);
	tokio::time::sleep(Duration::from_millis(100)).await;
	r.up().cancel(&id);
	until("cancelled", SOON, || r.c.is(&id, CANCELLED)).await;
	secs(2).await;
	assert!(r.c.is(&id, CANCELLED) && tree(&r.c.saved()).is_empty());
	assert!(stored(&r.c.config.state_dir).is_empty());
	let id = fetch();
	r.done(&id, LONG).await;
}

/// Given up and sent again at once: that is a new copy, and both sides know it.
#[tokio::test(flavor = "multi_thread")]
async fn sent_again_right_after_a_cancel() {
	let (r, quick) = quick_rig("again", 934).await;
	r.pair.impair(Link::delay_ms(5).rate(40_000, 100));
	r.c.file("a.bin", 6_000_000);
	let a = r.c.src().join("a.bin");
	let send = |t: &Transfers| t.send(vec![Source::path(&a)], "");
	until("known", SOON, || r.up().peer() == Peer::New).await;
	for way in 0..5 {
		let old = send(r.up());
		if way < 4 {
			until("it runs", SOON, || r.h.bytes(&old) > 300_000).await;
		}
		let new = match way {
			0 | 4 => {
				r.up().cancel(&old);
				send(r.up())
			}
			1 => {
				r.up().pause(&old);
				until("paused", SOON, || {
					r.c.is(&old, PAUSED) && r.h.is(&old, PAUSED)
				})
				.await;
				secs(1).await;
				r.up().cancel(&old);
				send(r.up())
			}
			// In the callback, given up by either side.
			_ => {
				let new = Arc::new(std::sync::Mutex::new(None));
				let (n, a, t) = (new.clone(), a.clone(), r.up().clone());
				quick[1].arm_with(&t.clone(), CANCELLED, move |_, _| {
					*n.lock().unwrap() = Some(t.send(vec![Source::path(&a)], ""));
				});
				if way == 2 {
					r.up().cancel(&old);
				} else {
					r.down().pause(&old);
					until("paused", SOON, || r.c.is(&old, PAUSED)).await;
					secs(1).await;
					r.down().cancel(&old);
				}
				until("sent again", SOON, || new.lock().unwrap().is_some()).await;
				let new = new.lock().unwrap().clone();
				new.unwrap()
			}
		};
		// It is kept like any other, over a pause as well.
		until(&format!("way {way}: it is stored and runs"), SOON, || {
			r.h.bytes(&new) > 300_000 && stored(&r.c.config.state_dir).iter().any(|s| s.id == new)
		})
		.await;
		assert_ne!(old, new, "way {way}");
		assert!(r.c.is(&old, CANCELLED), "way {way}: {:?}", r.c.status(&old));
		r.done(&new, LONG).await;
	}
	quick
		.iter()
		.for_each(|q| *q.0.lock().unwrap() = Inner::default());
}

/// Any number of words from both sides, from the callbacks and from another window: whatever came
/// of them, what is said afterwards counts, and the copy arrives whole. (`STORM=n`: other words.)
#[tokio::test(flavor = "multi_thread")]
async fn a_storm_of_words() {
	let seed: u64 = std::env::var("STORM").map_or(1, |s| s.parse().unwrap());
	let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
	let mut next = move |n: u64| {
		x ^= x << 13;
		x ^= x >> 7;
		x ^= x << 17;
		(x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 33) % n
	};
	for up in [true, false] {
		let windows = 1 + (seed + up as u64) % 2;
		let name = format!("storm{windows}{up}");
		let (r, quick) = quick_rig(&name, 940 + seed).await;
		let second = match windows {
			2 => Some(connect(&r.pair, &r.c).await),
			_ => None,
		};
		let id = if up {
			r.c.file("a.bin", 30_000_000);
			r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "")
		} else {
			r.h.file("a.bin", 30_000_000);
			r.up().fetch("a.bin", false, r.c.saved())
		};
		let mut engines = vec![r.up().clone(), r.down()];
		engines.extend(second.as_ref().and_then(|s| s.transfers.clone()));
		let to = if up { &r.h } else { &r.c };
		until("it runs", SOON, || to.bytes(&id) > 100_000).await;
		for round in 0..4 {
			let loss = [0.0, 0.05][round % 2];
			r.pair
				.impair(Link::delay_ms(3).rate(20_000, 100).loss(loss));
			for _ in 0..1 + next(12) {
				let e = &engines[next(engines.len() as u64) as usize];
				let say: Say = match next(2) {
					0 => |t, id| t.pause(id),
					_ => |t, id| t.resume(id),
				};
				if next(3) == 0 {
					let when = [PAUSED, State::Running][next(2) as usize];
					quick[next(2) as usize].arm(e, when, say);
				} else {
					say(e, &id);
				}
				tokio::time::sleep(Duration::from_millis(
					[0, 0, 1, 7, 20, 60][next(6) as usize],
				))
				.await;
			}
			quick
				.iter()
				.for_each(|q| *q.0.lock().unwrap() = Inner::default());
			secs(1).await;
			let what = format!("seed {seed}, {name}, round {round}");
			let e = &engines[next(engines.len() as u64) as usize];
			if next(2) == 0 {
				e.pause(&id);
				until(&format!("{what}: paused"), SOON, || {
					r.c.is(&id, PAUSED) && r.h.is(&id, PAUSED)
				})
				.await;
				secs(1).await;
				assert!(r.c.is(&id, PAUSED) && r.h.is(&id, PAUSED), "{what}");
			}
			let e = &engines[next(engines.len() as u64) as usize];
			e.resume(&id);
			let runs = || r.c.is(&id, State::Running) && r.h.is(&id, State::Running);
			until(&format!("{what}: it goes on"), SOON, runs).await;
			// (It may have gone back to the last whole block, and be slow while packets get lost.)
			let mut at = to.bytes(&id);
			until(&format!("{what}: it moves"), SOON, || {
				let now = to.bytes(&id);
				runs() && std::mem::replace(&mut at, now) < now
			})
			.await;
		}
		r.pair.impair(Link::delay_ms(3));
		r.done(&id, LONG).await;
		assert_same(&r.c.src(), &r.h.saved());
		assert_same(&r.h.src(), &r.c.saved());
		assert!(stored(&r.c.config.state_dir).is_empty());
	}
}

/// One window asks for a file, the other pauses and cancels it before the answer is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_on_its_way_can_be_stopped_from_another_window() {
	let r = rig("early2", 935).await;
	r.h.file("a.bin", 3_000_000);
	let second = connect(&r.pair, &r.c).await;
	let other = second.transfers.clone().unwrap();
	until("known", SOON, || {
		r.up().peer() == Peer::New && other.peer() == Peer::New
	})
	.await;
	r.pair.impair(Link::delay_ms(150));
	let id = r.up().fetch("a.bin", false, r.c.saved());
	for round in 0..3 {
		tokio::time::sleep(Duration::from_millis(100)).await;
		assert!(r.c.is(&id, State::Waiting), "round {round}");
		other.pause(&id);
		until(&format!("paused, round {round}"), SOON, || {
			r.c.is(&id, PAUSED)
		})
		.await;
		secs(2).await;
		assert!(r.c.is(&id, PAUSED), "round {round}");
		assert!(tree(&r.c.saved()).is_empty(), "round {round}");
		r.up().resume(&id);
	}
	tokio::time::sleep(Duration::from_millis(100)).await;
	other.cancel(&id);
	secs(2).await;
	assert!(r.c.is(&id, CANCELLED) && tree(&r.c.saved()).is_empty());
	assert!(stored(&r.c.config.state_dir).is_empty());
}

/// The same folder sent again with another answer, before the first one had its turn.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_answer_counts_for_one_that_waits() {
	let r = rig_with("answers", 936, |h, c| {
		h.overwrite = Some(Arc::new(|_| true));
		c.parallel = 1;
	})
	.await;
	r.pair.impair(Link::delay_ms(5).rate(40_000, 100));
	r.c.file("a.bin", 10_000_000);
	r.c.file("Game/save", 1_000);
	std::fs::create_dir_all(r.h.saved().join("Game")).unwrap();
	let first = r.up().send(vec![Source::path(r.c.src().join("a.bin"))], "");
	until("it runs", SOON, || r.h.bytes(&first) > 300_000).await;
	let game = || vec![Source::path(r.c.src().join("Game"))];
	let id = r.up().send_with(game(), "", Existing::Ask);
	until("it waits", SOON, || r.c.is(&id, State::Waiting)).await;
	assert_eq!(r.up().send_with(game(), "", Existing::Update), id);
	r.done(&first, LONG).await;
	r.done(&id, SOON).await;
	assert_same(&r.c.src(), &r.h.saved());
}

/// Packets overtake each other: what a side takes back at once ("give me this", as the other side's
/// offer was quicker) must not begin when the question itself arrives after that.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_taken_back_that_comes_late() {
	let r = rig("late", 937).await;
	r.h.file("a.bin", 1_000_000);
	let ask = |pipe: u32, id: &str| {
		let get = serde_json::json!({ "get": { "id": id, "path": "a.bin" } }).to_string();
		let mut f = vec![0x0b, 1];
		f.extend(pipe.to_be_bytes());
		f.extend([0; 12]);
		f.push(0);
		f.extend((get.len() as u32).to_be_bytes());
		f.extend(get.as_bytes());
		f
	};
	let take_back = |pipe: u32| [&[0x0b, 4][..], &pipe.to_be_bytes(), &[1]].concat();
	let (late, usual) = ("1".repeat(32), "2".repeat(32));
	let host = r.down();
	for f in [take_back(7), ask(7, &late), ask(8, &usual)] {
		assert!(host.on_payload(&f));
	}
	until("the usual one is served", SOON, || {
		r.h.status(&usual).is_some()
	})
	.await;
	secs(1).await;
	assert!(r.h.status(&late).is_none(), "{:?}", r.h.status(&late));
}
