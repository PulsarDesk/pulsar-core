//! The path changes under a live session: direct dies, NATs rebind, an end vanishes.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use pulsar_core::service::InputEvent;
use pulsar_core::{Identity, NetworkMode};

use crate::client::{Client, Play};
use crate::host::{Host, Policy};
use crate::world::{End, Link};
use crate::{secs, start, until, Pair, SOON};

/// Both directions work now: new frames reach the client, a new key press the host.
async fn alive(what: &str, host: &Host, client: &Client) {
	let (frames, keys) = (client.log.frames(), host.injected().len());
	let mut n = 0u32;
	until(what, SOON, || {
		// Keep pressing: a single event sent while the path is moving may be lost.
		n += 1;
		client.input(InputEvent::PointerMotion {
			x: n as f64,
			y: 0.0,
		});
		client.log.frames() > frames + 30 && host.injected().len() > keys
	})
	.await;
	assert_eq!(client.log.ended(), None, "{what}");
	assert_eq!(client.log.corrupt(), 0, "{what}");
}

async fn direct_dies(seed: u64, both_ways: bool) {
	let p = Pair::new(seed, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(5_000)).await;
	alive("direct", &host, &client).await;
	assert!(!client.log.on_relay());

	p.world.set(p.h, p.c, Link::cut());
	if both_ways {
		p.world.set(p.c, p.h, Link::cut());
	}
	until("the relay takes over", SOON, || client.log.on_relay()).await;
	alive("relayed", &host, &client).await;
	assert_eq!(
		(host.accepted(), host.ended()),
		(1, 0),
		"the same session goes on"
	);
	assert!(
		client.log.longest_gap_ms.load(Relaxed) < 8_000,
		"{}",
		client.log.summary()
	);

	p.world.set_both(p.h, p.c, Link::default());
	until("direct again", Duration::from_secs(60), || {
		!client.log.on_relay()
	})
	.await;
	alive("back on direct", &host, &client).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_path_dies_and_heals() {
	direct_dies(40, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_path_dies_one_way() {
	direct_dies(41, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_session_survives_losing_the_relay() {
	let p = Pair::new(42, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(5_000)).await;
	alive("direct", &host, &client).await;
	for n in [p.h, p.c] {
		p.world.set_both(n, End::Relay, Link::cut());
	}
	secs(8).await;
	alive("without the relay", &host, &client).await;
	assert!(
		client.log.longest_gap_ms.load(Relaxed) < 2_000,
		"{}",
		client.log.summary()
	);
}

async fn rebind(seed: u64, mode: NetworkMode, host_side: bool) {
	let p = Pair::new(seed, mode).await;
	let (host, client) = p.play(Play::fixed(5_000)).await;
	alive("before", &host, &client).await;
	let end = if host_side { p.h } else { p.c };
	let old = p.world.external_addr(end);
	p.world.rebind(end).await;
	assert_ne!(p.world.external_addr(end), old);
	alive("after the rebind", &host, &client).await;
	assert_eq!(
		(host.accepted(), host.ended()),
		(1, 0),
		"the same session goes on"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_nat_rebind_direct() {
	rebind(43, NetworkMode::Auto, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_nat_rebind_direct() {
	rebind(44, NetworkMode::Auto, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn client_nat_rebind_relayed() {
	rebind(45, NetworkMode::RelayOnly, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_nat_rebind_relayed() {
	rebind(46, NetworkMode::RelayOnly, true).await;
}

/// The client vanishes without a goodbye; the host lets go, and the same device gets back in.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_client_death_then_reconnect() {
	let p = Pair::new(47, NetworkMode::Auto).await;
	let host = p.host(Policy::unattended());
	let me = Identity::from_secret_bytes(Identity::generate().secret_bytes());
	let secret = me.secret_bytes();
	let (node, end) = p.world.unregistered(NetworkMode::Auto, me).await;
	let id = node.register().await.unwrap();
	let client = start(node.connect(p.id).await.unwrap(), Play::fixed(5_000)).await;
	alive("first session", &host, &client).await;

	p.world.set_all(end, Link::cut());
	until("the host notices", SOON, || host.ended() == 1).await;
	until("the client notices", SOON, || {
		client.log.ended() == Some("host silent")
	})
	.await;
	drop((client, node));

	let (node, _) = p
		.world
		.unregistered(NetworkMode::Auto, Identity::from_secret_bytes(secret))
		.await;
	assert_eq!(
		node.register().await.unwrap(),
		id,
		"the device keeps its id"
	);
	let client = start(node.connect(p.id).await.unwrap(), Play::fixed(5_000)).await;
	alive("second session", &host, &client).await;
	assert_eq!(host.accepted(), 2);
}

/// A goodbye ends the session at once, not after the silence timeout; the node is reusable.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goodbye_then_reconnect_with_the_same_node() {
	let p = Pair::new(48, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(5_000)).await;
	alive("first session", &host, &client).await;
	client.bye();
	until("the host ends it", Duration::from_secs(4), || {
		host.ended() == 1
	})
	.await;
	drop(client);
	let client = start(p.connect().await.unwrap(), Play::fixed(5_000)).await;
	alive("second session", &host, &client).await;
}
