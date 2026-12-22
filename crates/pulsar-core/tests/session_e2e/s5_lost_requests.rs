//! Requests that are one datagram: whichever one of the exchange is lost, the client gets its
//! answer, and the copies it sends never act twice on the host.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use pulsar_core::service::{authenticate, request_launch, request_stream, AuthOutcome};
use pulsar_core::NetworkMode;
use tokio::time::{timeout, Instant};

use crate::client::{stream_request, Play};
use crate::host::Policy;
use crate::world::{End, Link};
use crate::{secs, until, Pair, SOON};

/// The n-th datagram of one direction is lost.
fn nth(n: usize) -> Vec<bool> {
	(0..=n).map(|i| i == n).collect()
}

/// Client: offer, confirmation. Host: reply, verdict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_lost_password_message_is_made_up_for() {
	let p = Pair::new(70, NetworkMode::RelayOnly).await;
	for (from, n) in [(p.c, 0), (p.c, 1), (p.h, 0), (p.h, 1)] {
		let host = p.host(Policy::password("sezam"));
		for (password, want, wrong) in [
			("yanlis", AuthOutcome::NeedPassword, 1),
			("sezam", AuthOutcome::Accepted, 0),
		] {
			let mut s = p.connect().await.unwrap();
			let before = host.log.wrong_guesses.load(Relaxed);
			p.world.script(from, End::Relay, nth(n));
			let t0 = Instant::now();
			let r = timeout(SOON, authenticate(&mut s, password)).await;
			let what = format!("{password}: message {n} from {from:?} lost");
			assert_eq!(r.expect(&what).expect(&what), want, "{what}");
			assert!(t0.elapsed() < Duration::from_secs(4), "{what}");
			// A straggling copy must not count as another guess, nor block the next attempt.
			secs(1).await;
			if want == AuthOutcome::NeedPassword {
				let r = timeout(SOON, authenticate(&mut s, "sezam")).await;
				assert_eq!(
					r.expect(&what).expect(&what),
					AuthOutcome::Accepted,
					"{what}"
				);
			}
			let guesses = host.log.wrong_guesses.load(Relaxed) - before;
			assert_eq!(guesses, wrong, "wrong guesses; {what}");
		}
	}
}

/// The answers take longer than the first gap, so copies are on their way although nothing is
/// lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_on_a_slow_link_are_not_extra_guesses() {
	let p = Pair::new(71, NetworkMode::RelayOnly).await;
	let host = p.host(Policy::password("sezam"));
	let mut s = p.connect().await.unwrap();
	p.impair(Link::delay_ms(600));
	for (password, want) in [
		("yanlis", AuthOutcome::NeedPassword),
		("yanlis2", AuthOutcome::NeedPassword),
		("sezam", AuthOutcome::Accepted),
	] {
		let r = timeout(SOON, authenticate(&mut s, password)).await;
		assert_eq!(r.expect("a verdict").unwrap(), want);
	}
	secs(3).await;
	assert_eq!(host.log.wrong_guesses.load(Relaxed), 2);
	assert_eq!(host.accepted(), 1);
}

/// A copy of the offer that is overtaken by the confirmation reaches a host that has decided.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_overtaken_offer_is_not_another_guess() {
	let p = Pair::new(75, NetworkMode::RelayOnly).await;
	let host = p.host(Policy::password("sezam"));
	let mut s = p.connect().await.unwrap();
	// The offer arrives at once and its reply after 1 s; the copy leaves at 0.8 s, on a slow link.
	p.world.set(p.h, End::Relay, Link::delay_ms(1000));
	let slow_copy = async {
		tokio::time::sleep(Duration::from_millis(400)).await;
		p.world.set(p.c, End::Relay, Link::delay_ms(700));
		tokio::time::sleep(Duration::from_millis(500)).await;
		p.world.set(p.c, End::Relay, Link::default());
	};
	let (r, ()) = tokio::join!(timeout(SOON, authenticate(&mut s, "yanlis")), slow_copy);
	assert_eq!(r.expect("a verdict").unwrap(), AuthOutcome::NeedPassword);
	p.impair(Link::default());
	let r = timeout(Duration::from_secs(4), authenticate(&mut s, "sezam")).await;
	assert_eq!(r.expect("a verdict").unwrap(), AuthOutcome::Accepted);
	assert_eq!(host.log.wrong_guesses.load(Relaxed), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_request_acts_once() {
	let p = Pair::new(72, NetworkMode::RelayOnly).await;
	let host = p.host(Policy::unattended());
	// In game mode the `Ok` to the launch comes first and must not pass for the stream's.
	for (launch, lost) in [(false, false), (false, true), (true, false), (true, true)] {
		let mut s = p.connect().await.unwrap();
		assert_eq!(
			authenticate(&mut s, "").await.unwrap(),
			AuthOutcome::Accepted
		);
		let before = host.log.requests.lock().unwrap().len();
		if launch {
			request_launch(&mut s, "game").await.unwrap();
		}
		if lost {
			p.world.script(p.c, End::Relay, [true]);
		}
		request_stream(&mut s, &stream_request(5_000, 1280, 720, 60))
			.await
			.unwrap();
		let _ = timeout(Duration::from_secs(4), async {
			while s.recv().await.is_some() {}
		})
		.await;
		let got = host.log.requests.lock().unwrap().len() - before;
		assert_eq!(got, 1, "launch {launch}, lost {lost}");
	}
}

/// `Connect`, `Incoming`, `Accept`, `PeerFound`: one lost datagram on any hop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn any_lost_rendezvous_message_is_made_up_for() {
	let p = Pair::new(73, NetworkMode::RelayOnly).await;
	let host = p.host(Policy::unattended());
	secs(1).await;
	let hops = [
		(p.c, End::Relay),
		(End::Relay, p.h),
		(p.h, End::Relay),
		(End::Relay, p.c),
	];
	for (i, (from, to)) in hops.into_iter().enumerate() {
		p.world.script(from, to, [true]);
		let mut s = p.connect().await.expect("connect");
		assert_eq!(
			authenticate(&mut s, "").await.unwrap(),
			AuthOutcome::Accepted
		);
		assert_eq!(host.accepted(), i as u32 + 1);
	}
}

/// The copies stay few: a normal session start sends each request once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clean_link_sees_no_copies() {
	let p = Pair::new(74, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(5_000)).await;
	until("video", SOON, || client.log.frames() > 30).await;
	secs(2).await;
	assert_eq!(host.log.requests.lock().unwrap().len(), 1);
}
