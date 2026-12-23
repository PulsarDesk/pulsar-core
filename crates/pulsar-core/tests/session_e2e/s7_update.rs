//! A folder that is copied exists at the target: the question, and updating it. The comparison
//! itself is tested in `src/transfer/update_tests.rs`.

use std::path::Path;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;

use pulsar_core::transfer::{
	self, stored, Config, Existing, Obstacle, Overwrite, Question, Reason, Source, State,
};

use super::s6_files::*;
use super::*;

fn everything() -> Option<Overwrite> {
	Some(Arc::new(|_| true))
}

/// The starter's app asks, the host allows updates.
fn asking(h: &mut Config, c: &mut Config) {
	(h.overwrite, c.existing) = (everything(), Existing::Ask);
}

/// `Game` on `from`, and an older one where `to` saves: a big and a small file differ, one is
/// missing, one is only there.
fn an_older_game(from: &Side, to: &Side) {
	let big = from.file("Game/big.pak", 20_000_000);
	from.file("Game/data/same", 50_000);
	from.file("Game/data/small", 1000);
	from.file("Game/data/new", 2000);
	let old = to.saved().join("Game");
	std::fs::create_dir_all(old.join("data")).unwrap();
	let mut data = std::fs::read(big).unwrap();
	data[9_000_000] ^= 1;
	std::fs::write(old.join("big.pak"), data).unwrap();
	for f in ["data/same", "data/small"] {
		std::fs::copy(from.src().join("Game").join(f), old.join(f)).unwrap();
	}
	std::fs::write(old.join("data/small"), b"old").unwrap();
	std::fs::write(old.join("data/mine"), b"mine").unwrap();
}

/// The folder is up to date, and what was only there is there.
fn assert_updated(from: &Side, to: &Side) {
	let new = to.saved().join("Game");
	assert_eq!(std::fs::read(new.join("data/mine")).unwrap(), b"mine");
	std::fs::remove_file(new.join("data/mine")).unwrap();
	assert_same(&from.src(), &to.saved());
}

fn asked(s: &Side, id: &str) -> Option<Question> {
	s.status(id)?.question
}

async fn both_wait(r: &Rig, id: &str) {
	until("the question", SOON, || {
		asked(&r.h, id).is_some() && asked(&r.c, id).is_some()
	})
	.await;
}

fn game(s: &Side) -> Vec<Source> {
	vec![Source::path(s.src().join("Game"))]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sent_folder_waits_for_the_answer_and_is_updated() {
	let mut written = None;
	let r = rig_with("up-send", 900, |h, c| {
		asking(h, c);
		written = Some(count_writes(h));
	})
	.await;
	an_older_game(&r.c, &r.h);
	let before = tree(&r.h.saved());
	let id = r.up().send(game(&r.c), "");
	both_wait(&r, &id).await;
	let q = asked(&r.c, &id).unwrap();
	assert_eq!((q.folders, q.answer_here), (vec!["Game".to_string()], true));
	assert!(!asked(&r.h, &id).unwrap().answer_here);
	assert!(!r.down().answer(&id, Existing::Update), "not the host's");
	secs(1).await;
	assert!(tree(&r.h.saved()) == before);
	assert!(stored(&r.h.config.state_dir).is_empty());

	// Asked once more, and nothing else happens.
	r.up().resume(&id);
	secs(1).await;
	both_wait(&r, &id).await;
	assert!(tree(&r.h.saved()) == before);

	assert!(r.up().answer(&id, Existing::Update));
	assert!(!r.up().answer(&id, Existing::Update), "answered already");
	r.done(&id, LONG).await;
	assert_updated(&r.c, &r.h);
	let s = r.h.status(&id).unwrap();
	assert_eq!(s.saved_as(), Some(&*r.h.saved().join("Game")));
	assert_eq!((s.files, s.problem_count), (4, 0));
	assert_eq!(r.c.status(&id).unwrap().bytes, s.bytes);
	assert_eq!(
		written.unwrap().load(SeqCst),
		20_000_000 + 3000,
		"the unchanged small file is not written"
	);
	for s in [&r.c, &r.h] {
		assert!(stored(&s.config.state_dir).is_empty());
	}

	// Again, with another answer: beside it.
	let id = r.up().send(game(&r.c), "");
	both_wait(&r, &id).await;
	assert!(r.up().answer(&id, Existing::NewCopy));
	r.done(&id, LONG).await;
	assert_same(&r.c.src().join("Game"), &r.h.saved().join("Game (1)"));
}

/// Whoever fetches is asked too. The host needs no permission for updates then.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetched_folder_asks_here() {
	let r = rig_with("up-fetch", 910, |_, c| c.existing = Existing::Ask).await;
	an_older_game(&r.h, &r.c);
	let before = tree(&r.c.saved());
	let id = r.up().fetch("Game", true, r.c.saved());
	both_wait(&r, &id).await;
	assert!(asked(&r.c, &id).unwrap().answer_here);
	assert!(!asked(&r.h, &id).unwrap().answer_here);
	assert!(tree(&r.c.saved()) == before);
	assert!(r.up().answer(&id, Existing::Update));
	r.done(&id, LONG).await;
	assert_updated(&r.h, &r.c);

	let id = r
		.up()
		.fetch_with("Game", true, r.c.saved(), Existing::NewCopy);
	r.done(&id, LONG).await;
	assert_same(&r.h.src().join("Game"), &r.c.saved().join("Game (1)"));
}

/// The answer is given in advance; and a host that does not allow updates gets a new copy.
#[tokio::test(flavor = "multi_thread")]
async fn answers_in_advance() {
	let r = rig_with("up-adv", 920, |h, _| h.overwrite = everything()).await;
	an_older_game(&r.c, &r.h);
	let id = r.up().send_with(game(&r.c), "", Existing::Update);
	r.done(&id, LONG).await;
	assert_updated(&r.c, &r.h);
	// The default of an app that does not know the question.
	let id = r.up().send(game(&r.c), "");
	r.done(&id, LONG).await;
	assert!(r.h.saved().join("Game (1)").exists());

	drop(r); // One world at a time (see `World::with_limits`).
	let r = rig("up-adv2", 921).await;
	an_older_game(&r.c, &r.h);
	let before = tree(&r.h.saved().join("Game"));
	for how in [Existing::Update, Existing::Ask] {
		let id = r.up().send_with(game(&r.c), "", how);
		r.done(&id, LONG).await;
	}
	assert!(tree(&r.h.saved().join("Game")) == before);
	assert_same(&r.c.src().join("Game"), &r.h.saved().join("Game (2)"));
}

/// The question survives the session, and can be answered without one.
#[tokio::test(flavor = "multi_thread")]
async fn the_question_survives_a_reconnect_and_a_restart() {
	let mut r = rig_with("up-again", 930, asking).await;
	an_older_game(&r.c, &r.h);
	let before = tree(&r.h.saved());
	let id = r.up().send(game(&r.c), "");
	both_wait(&r, &id).await;
	for round in 0..2 {
		drop(r.client);
		until("the host's app is told", SOON, || {
			r.h.is(&id, State::Paused(Reason::Disconnected))
		})
		.await;
		let state = &r.c.config.state_dir;
		assert_eq!(
			transfer::question(state, &id).unwrap().folders,
			["Game"],
			"without a connection"
		);
		let left = stored(state);
		assert_eq!((left.len(), &left[0].id, left[0].paused), (1, &id, true));
		if round == 1 {
			assert!(transfer::answer(state, &id, Existing::Update));
			assert!(!transfer::answer(state, &id, Existing::Update));
		}
		r.client = connect(&r.pair, &r.c).await;
		if round == 0 {
			secs(1).await;
			assert!(asked(&r.c, &id).unwrap().answer_here, "told again");
			assert!(tree(&r.h.saved()) == before);
		}
	}
	r.done(&id, LONG).await;
	assert_updated(&r.c, &r.h);
}

/// Cancelled instead of answered, by either side.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_can_be_cancelled() {
	let r = rig_with("up-cancel", 940, asking).await;
	an_older_game(&r.c, &r.h);
	let before = tree(&r.h.saved());
	let over = State::Failed(Reason::Cancelled);
	for host in [false, true] {
		let id = r.up().send(game(&r.c), "");
		both_wait(&r, &id).await;
		if host {
			r.down().cancel(&id);
		} else {
			r.up().cancel(&id);
		}
		until("both know", SOON, || r.h.is(&id, over) && r.c.is(&id, over)).await;
		assert!(!r.up().answer(&id, Existing::Update));
		assert!(tree(&r.h.saved()) == before);
		for s in [&r.c, &r.h] {
			assert!(stored(&s.config.state_dir).is_empty());
		}
	}
}

/// An app may answer from the very callback that tells it.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_at_once_is_not_lost() {
	let files = Arc::new(std::sync::Mutex::new(None::<transfer::Transfers>));
	let f = files.clone();
	let r = rig_with("up-quick", 950, move |h, c| {
		asking(h, c);
		let tell = c.on_status.clone();
		c.on_status = Arc::new(move |s| {
			let q = s.question.clone();
			let id = s.id.clone();
			tell(s);
			if q.is_some() {
				let f = f.lock().unwrap().clone().unwrap();
				assert!(f.answer(&id, Existing::Update));
			}
		});
	})
	.await;
	*files.lock().unwrap() = Some(r.up().clone());
	an_older_game(&r.c, &r.h);
	let id = r.up().send(game(&r.c), "");
	r.done(&id, LONG).await;
	assert_updated(&r.c, &r.h);
	files.lock().unwrap().take();
}

/// Pause, lost control and a dead session in the middle of an update: whole files all the time.
#[tokio::test(flavor = "multi_thread")]
async fn an_update_is_interrupted_in_every_way() {
	let mut written = None;
	let mut r = rig_with("up-cut", 960, |h, c| {
		asking(h, c);
		written = Some(count_writes(h));
	})
	.await;
	let written = written.unwrap();
	let slow = Link::delay_ms(5).rate(30_000, 100);
	r.pair.impair(slow);
	an_older_game(&r.c, &r.h);
	// All of it is new.
	std::fs::write(r.h.saved().join("Game/big.pak"), vec![7; 20_000_000]).unwrap();
	let id = r.up().send(game(&r.c), "");
	both_wait(&r, &id).await;
	assert!(r.up().answer(&id, Existing::Update));
	let old = |r: &Rig| {
		let b = std::fs::read(r.h.saved().join("Game/big.pak")).unwrap();
		assert!(
			b == vec![7; 20_000_000],
			"the old file until the new one is whole"
		);
	};

	until("a part", SOON, || r.h.bytes(&id) > 5_000_000).await;
	r.up().pause(&id);
	let paused = State::Paused(Reason::Paused);
	until("paused", SOON, || {
		r.h.is(&id, paused) && r.c.is(&id, paused)
	})
	.await;
	old(&r);
	r.up().resume(&id);

	until("more", SOON, || r.h.bytes(&id) > 9_000_000).await;
	r.host.view_only.store(true, SeqCst);
	let why = State::Paused(Reason::NoControl);
	until("no control", SOON, || r.h.is(&id, why) && r.c.is(&id, why)).await;
	old(&r);
	r.host.view_only.store(false, SeqCst);
	secs(1).await;
	r.up().resume(&id);

	until("more", SOON, || r.h.bytes(&id) > 13_000_000).await;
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
	old(&r);
	r.pair.impair(Link::delay_ms(5));
	r.client = connect(&r.pair, &r.c).await;
	r.done(&id, LONG).await;
	assert_updated(&r.c, &r.h);
	let twice = written.load(SeqCst) - 20_003_000;
	assert!(
		twice <= 3 * (4 << 20),
		"the block it was in, each time: {twice}"
	);
}

/// Given up in the middle: what is done stays, what is not is the old file.
#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_update_leaves_whole_files() {
	let r = rig_with("up-stop", 970, |h, _| h.overwrite = everything()).await;
	r.pair.impair(Link::delay_ms(5).rate(30_000, 100));
	r.c.file("Game/a", 1000);
	r.c.file("Game/b.bin", 20_000_000);
	let old = r.h.saved().join("Game");
	std::fs::create_dir_all(&old).unwrap();
	std::fs::write(old.join("a"), b"old").unwrap();
	std::fs::write(old.join("b.bin"), b"old").unwrap();
	let id = r.up().send_with(game(&r.c), "", Existing::Update);
	until("a part", SOON, || r.h.bytes(&id) > 5_000_000).await;
	r.up().cancel(&id);
	until("cancelled", SOON, || {
		r.h.is(&id, State::Failed(Reason::Cancelled))
	})
	.await;
	let t = tree(&old);
	assert_eq!(t.len(), 2, "no partial file");
	assert_eq!(t["a"].as_ref().unwrap().len(), 1000);
	assert_eq!(t["b.bin"].as_ref().unwrap(), b"old");
}

/// The rules of the host's app hold for every file, and links lead nowhere.
#[tokio::test(flavor = "multi_thread")]
async fn a_guest_cannot_reach_private_files_with_an_update() {
	let r = rig_with("up-guest", 980, |h, _| {
		let private = h.state_dir.parent().unwrap().join("saved/Home/.pulsar");
		h.overwrite = Some(Arc::new(move |p: &Path| !p.starts_with(&private)));
	})
	.await;
	r.c.file("Home/.pulsar/key", 10);
	r.c.file("Home/out/key", 10);
	r.c.file("Home/ok", 10);
	let home = r.h.saved().join("Home");
	let out = r.h.dir.join("outside");
	for d in [&home.join(".pulsar"), &out] {
		std::fs::create_dir_all(d).unwrap();
		std::fs::write(d.join("key"), b"mine").unwrap();
	}
	std::os::unix::fs::symlink(&out, home.join("out")).unwrap();
	let home_src = vec![Source::path(r.c.src().join("Home"))];
	let id = r.up().send_with(home_src, "", Existing::Update);
	r.done(&id, LONG).await;
	for d in [home.join(".pulsar"), out] {
		assert_eq!(std::fs::read(d.join("key")).unwrap(), b"mine");
	}
	assert!(home.join("ok").exists());
	let s = r.c.status(&id).unwrap();
	let mut p: Vec<_> = s
		.problems
		.iter()
		.map(|p| (&p.path[..], p.reason, p.obstacle))
		.collect();
	p.sort_by_key(|p| p.0);
	let way = Some(Obstacle::InTheWay);
	assert_eq!(
		p,
		[
			("Home/.pulsar", Reason::Refused, None),
			("Home/.pulsar/key", Reason::Refused, None),
			("Home/out", Reason::DiskError, way),
			("Home/out/key", Reason::DiskError, way),
		]
	);
}

/// Thousands of files that are there already cost no round trip each and nothing on the link.
#[tokio::test(flavor = "multi_thread")]
async fn thousands_of_unchanged_files() {
	let r = rig_with("up-small", 990, |h, _| h.overwrite = everything()).await;
	r.pair.impair(Link::delay_ms(10));
	for i in 0..5000 {
		r.c.file(&format!("Game/{}/{}/f{i}", i % 7, i % 31), i % 900);
	}
	let id = r.up().send(game(&r.c), "");
	r.done(&id, LONG).await;
	// Every second one gets another time: compared by content.
	for i in (0..5000).step_by(2) {
		let p = r.c.src().join(format!("Game/{}/{}/f{i}", i % 7, i % 31));
		let f = std::fs::File::options().write(true).open(p).unwrap();
		f.set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
			.unwrap();
	}
	r.c.file("Game/0/new", 10);
	let before = r.pair.direct();
	let t = tokio::time::Instant::now();
	let id = r.up().send_with(game(&r.c), "", Existing::Update);
	r.done(&id, LONG).await;
	eprintln!(
		"5000 unchanged files in {:?}, {before:?} -> {:?}",
		t.elapsed(),
		r.pair.direct()
	);
	assert!(
		t.elapsed() < Duration::from_secs(40),
		"no round trip per file"
	);
	assert_same(&r.c.src(), &r.h.saved());
}

/// A finished transfer that had asked stays finished when the session ends, on both sides.
#[tokio::test(flavor = "multi_thread")]
async fn an_answered_question_is_over() {
	for fetch in [false, true] {
		let r = rig_with("up-over", 1000 + fetch as u64, asking).await;
		let (from, to) = if fetch { (&r.h, &r.c) } else { (&r.c, &r.h) };
		an_older_game(from, to);
		let id = if fetch {
			r.up().fetch("Game", true, r.c.saved())
		} else {
			r.up().send(game(&r.c), "")
		};
		both_wait(&r, &id).await;
		assert!(r.up().answer(&id, Existing::Update));
		r.done(&id, LONG).await;
		drop(r.client);
		secs(9).await;
		for s in [&r.h, &r.c] {
			assert!(s.is(&id, State::Done), "{:?}", s.status(&id));
		}
	}
}

/// The user answers when the connection is gone already, through the handle the app still has.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_after_the_session_is_not_lost() {
	let mut r = rig_with("up-late", 1010, asking).await;
	an_older_game(&r.c, &r.h);
	let no = r.up().send(
		vec![Source::path(r.c.src().join("Game/data")).named("Game")],
		"",
	);
	let yes = r.up().send(game(&r.c), "");
	both_wait(&r, &yes).await;
	both_wait(&r, &no).await;
	let files = r.up().clone();
	r.pair.impair(Link::cut());
	until("the client gave up", SOON, || {
		r.client.log.ended().is_some()
	})
	.await;
	secs(1).await;
	assert!(files.answer(&yes, Existing::Update));
	files.cancel(&no);
	until("told", SOON, || {
		r.c.is(&yes, State::Paused(Reason::Disconnected))
			&& r.c.is(&no, State::Failed(Reason::Cancelled))
	})
	.await;
	drop(files);
	r.pair.impair(Link::delay_ms(5));
	r.client = connect(&r.pair, &r.c).await;
	r.done(&yes, LONG).await;
	assert_updated(&r.c, &r.h);
	assert!(asked(&r.c, &no).is_none());
}

/// "Continue" on the side that is not asked changes nothing; it can still cancel.
#[tokio::test(flavor = "multi_thread")]
async fn the_other_side_cannot_continue_a_question_but_cancel_it() {
	let r = rig_with("up-other", 1020, asking).await;
	an_older_game(&r.c, &r.h);
	let id = r.up().send(game(&r.c), "");
	both_wait(&r, &id).await;
	r.down().resume(&id);
	secs(1).await;
	both_wait(&r, &id).await;
	r.down().cancel(&id);
	let over = State::Failed(Reason::Cancelled);
	until("both know", SOON, || r.h.is(&id, over) && r.c.is(&id, over)).await;
}

/// A guest cannot pile up questions on the host.
#[tokio::test(flavor = "multi_thread")]
async fn questions_are_limited() {
	let r = rig_with("up-flood", 1030, asking).await;
	r.c.file("Game/a", 10);
	std::fs::create_dir_all(r.h.saved().join("Game")).unwrap();
	let ids: Vec<_> = (0..100)
		.map(|i| r.up().send(game(&r.c), &format!("{i}")))
		.collect();
	let busy = State::Paused(Reason::Busy);
	until("all are answered", LONG, || {
		ids.iter()
			.all(|id| asked(&r.c, id).is_some() || r.c.is(id, busy))
	})
	.await;
	secs(1).await;
	let waiting = ids.iter().filter(|id| asked(&r.h, id).is_some()).count();
	assert_eq!(waiting, 64);
}

/// The side that serves a fetched update goes on with it: it is still the update that was asked
/// for here, although this app lets nobody else change its folders.
#[tokio::test(flavor = "multi_thread")]
async fn the_serving_side_goes_on_with_a_fetched_update() {
	let r = rig_with("up-serve", 1040, |_, c| c.existing = Existing::Update).await;
	r.pair.impair(Link::delay_ms(5).rate(30_000, 100));
	an_older_game(&r.h, &r.c);
	std::fs::write(r.c.saved().join("Game/big.pak"), vec![7; 20_000_000]).unwrap();
	let id = r.up().fetch("Game", true, r.c.saved());
	until("a part", SOON, || r.c.bytes(&id) > 5_000_000).await;
	r.up().pause(&id);
	let paused = State::Paused(Reason::Paused);
	until("paused", SOON, || {
		r.h.is(&id, paused) && r.c.is(&id, paused)
	})
	.await;
	r.down().resume(&id);
	r.done(&id, LONG).await;
	assert_updated(&r.h, &r.c);
	assert!(!r.c.saved().join("Game (1)").exists());
}
