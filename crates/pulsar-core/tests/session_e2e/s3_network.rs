//! Bad networks: loss, reordering, duplicates, stalls and a bottleneck. The bounds are wide on
//! purpose: they catch a repair or an adaptation that stopped working, not a slower one.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use pulsar_core::adapt::probe::{plan_rates, TRAIN_MS};
use pulsar_core::service::{authenticate, run_probe, AuthOutcome, InputEvent};
use pulsar_core::NetworkMode;
use pulsar_relay::Limits;

use crate::client::Play;
use crate::host::Policy;
use crate::world::{Link, World};
use crate::{secs, until, Pair, SOON};

/// Frames shown out of those sent since `from` (frame number, frames shown).
fn shown_since(log: &crate::client::ClientLog, from: (u32, u32)) -> f64 {
	(log.frames() - from.1) as f64 / (log.frame_no.load(Relaxed) - from.0).max(1) as f64
}

async fn random_loss(seed: u64, mode: NetworkMode) {
	let p = Pair::new(seed, mode).await;
	let (host, client) = p.play(Play::fixed(6_000)).await;
	until("video", SOON, || client.log.frames() > 30).await;
	p.impair(Link::delay_ms(15).loss(0.05));
	// Parity follows the first loss reports.
	secs(6).await;
	let from = (client.log.frame_no.load(Relaxed), client.log.frames());
	secs(10).await;
	let log = &client.log;
	assert_eq!(log.corrupt(), 0, "{}", log.summary());
	assert!(
		shown_since(log, from) > 0.7,
		"{} {}",
		shown_since(log, from),
		log.summary()
	);
	assert!(
		log.fec_rebuilt.load(Relaxed) > 0 && log.nack_ok.load(Relaxed) > 0,
		"{}",
		log.summary()
	);
	assert!(
		host.log.max_fec_milli.load(Relaxed) > 0,
		"the host turned parity on"
	);
	let (ok, lost) = (log.audio_ok.load(Relaxed), log.audio_lost.load(Relaxed));
	assert!(
		lost * 50 < ok,
		"audio parity repairs most of 5 %: {lost} of {ok} lost"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn random_loss_direct() {
	random_loss(30, NetworkMode::Auto).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn random_loss_relayed() {
	random_loss(31, NetworkMode::RelayOnly).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reordering_and_duplicates_are_harmless() {
	let p = Pair::new(32, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(6_000)).await;
	until("video", SOON, || client.log.frames() > 30).await;
	p.impair(Link::delay_ms(10).reorder(0.1, 8).duplicate(0.2));
	let from = (client.log.frame_no.load(Relaxed), client.log.frames());
	for i in 0..100u32 {
		client.input(InputEvent::PointerMotion {
			x: i as f64,
			y: 0.0,
		});
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
	secs(5).await;
	let log = &client.log;
	assert_eq!(log.corrupt(), 0, "{}", log.summary());
	assert!(shown_since(log, from) > 0.95, "{}", log.summary());
	let mut xs: Vec<i64> = host
		.injected()
		.iter()
		.map(|e| match e {
			InputEvent::PointerMotion { x, .. } => *x as i64,
			e => panic!("{e:?}"),
		})
		.collect();
	assert_eq!(xs.len(), 100, "a duplicated datagram is not injected twice");
	xs.sort();
	assert_eq!(xs, (0..100).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn picture_returns_after_a_stall() {
	let p = Pair::new(33, NetworkMode::RelayOnly).await;
	let (_host, client) = p.play(Play::fixed(6_000)).await;
	until("video", SOON, || client.log.frames() > 30).await;
	p.impair(Link::cut());
	tokio::time::sleep(Duration::from_millis(1500)).await;
	p.impair(Link::delay_ms(5));
	let before = client.log.frames();
	until("video again", Duration::from_secs(5), || {
		client.log.frames() > before + 60
	})
	.await;
	assert_eq!(client.log.ended(), None);
	assert_eq!(client.log.corrupt(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bitrate_follows_a_bottleneck_down_and_up() {
	let p = Pair::new(34, NetworkMode::Auto).await;
	let (_host, client) = p.play(Play::adaptive(15_000, 20_000)).await;
	let log = &client.log;
	secs(5).await;
	assert!(
		log.kbps() >= 10_000,
		"a clean path keeps the rate: {}",
		log.summary()
	);

	p.impair(Link::delay_ms(10).rate(6_000, 150));
	// Fits = a whole window with next to no loss. How fast is `known_issues::
	// a_capacity_drop_must_not_be_taken_for_a_stall`'s subject.
	let since = log.windows.lock().unwrap().len() + 1;
	until(
		"the rate fits the bottleneck",
		Duration::from_secs(40),
		|| {
			let w = log.windows.lock().unwrap();
			w.len() > since && w.last().is_some_and(|w| w.1 < 7_000 && w.3 < 50)
		},
	)
	.await;
	let from = (log.frame_no.load(Relaxed), log.frames());
	secs(6).await;
	assert!(
		shown_since(log, from) > 0.7,
		"watchable at the new rate: {}",
		log.summary()
	);
	assert!(log.kbps() > 1_000, "no collapse: {}", log.summary());

	p.impair(Link::delay_ms(10));
	until(
		"the rate climbs past the old bottleneck",
		Duration::from_secs(120),
		|| log.kbps() > 6_600,
	)
	.await;
	assert_eq!(log.corrupt(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn start_probe_measures_the_bottleneck() {
	let p = Pair::new(35, NetworkMode::Auto).await;
	let _host = p.host(Policy::unattended());
	let mut s = p.connect().await.unwrap();
	assert_eq!(
		authenticate(&mut s, "").await.unwrap(),
		AuthOutcome::Accepted
	);
	p.impair(Link::delay_ms(5).rate(8_000, 100));
	let got = run_probe(&mut s, plan_rates(50_000), TRAIN_MS, 20.0)
		.await
		.unwrap()
		.expect("an estimate");
	assert!((4_000..12_000).contains(&got.kbps), "{got:?}");
}

/// The relay tells a relayed client its per-session cap before the stream starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_cap_is_announced() {
	let limits = Limits {
		per_session_bps: Some(1_000_000),
		..Default::default()
	};
	let p = Pair::in_world(World::with_limits(36, limits).await, NetworkMode::RelayOnly).await;
	let _host = p.host(Policy::unattended());
	let s = p.connect().await.unwrap();
	assert!(
		(1..=8_000).contains(&s.rate_cap_kbps()),
		"{}",
		s.rate_cap_kbps()
	);
}

/// Connecting over a lossy link may need another try, but must neither hang nor end insecure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_over_a_lossy_link() {
	let p = Pair::new(37, NetworkMode::Auto).await;
	let _host = p.host(Policy::unattended());
	for n in [p.h, p.c] {
		p.world.set_all(n, Link::delay_ms(10).loss(0.1));
	}
	for _ in 0..8 {
		let Ok(r) = tokio::time::timeout(SOON, p.connect()).await else {
			panic!("connect hangs")
		};
		if let Ok(s) = r {
			assert!(s.is_pq().await && s.is_forward_secret().await);
			return;
		}
	}
	panic!("8 tries at 10 % loss, and no connection");
}
