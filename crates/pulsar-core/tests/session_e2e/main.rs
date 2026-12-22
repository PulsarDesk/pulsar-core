//! End-to-end session tests: a real relay, a real host and a real client in one process, joined
//! by a userspace network that can be impaired (`world.rs`). Synthetic media replaces capture,
//! and recording sinks replace the display, the speakers and the input injector, so a run opens
//! no window, plays nothing, injects nothing and needs neither root nor a GPU.
//!
//! `cargo test -p pulsar-core --test session_e2e` runs the suite; `-- --ignored` runs the
//! reproductions of known problems (`known_issues.rs`), which fail until those are fixed.
//!
//! Not covered: the code in the apps around `pulsar-core` (`host.rs` and `client.rs` here copy
//! the parts of `pulsar-desktop` they need), encoders, decoders, capture, rendering, audio
//! devices, OS input injection, NAT types and port mapping.
#![cfg(target_os = "linux")]

mod client;
mod host;
mod known_issues;
mod s1_connect;
mod s2_session;
mod s3_network;
mod s4_paths;
mod s5_lost_requests;
mod s6_files;
mod s7_update;
mod s8_transfer;
mod synth;
mod world;

use std::sync::Arc;
use std::time::Duration;

use pulsar_core::proto::DeviceId;
use pulsar_core::service::{authenticate, AuthOutcome};
use pulsar_core::{ConnError, NetworkMode, Node, Session};

use crate::client::{Client, Play};
use crate::host::{Host, Policy};
use crate::world::{End, Link, World};

/// Upper bound for anything that must happen but whose timing is not the point.
const SOON: Duration = Duration::from_secs(20);

/// Wait until `done` holds; panic with `what` after `limit`.
async fn until(what: &str, limit: Duration, mut done: impl FnMut() -> bool) {
	let end = tokio::time::Instant::now() + limit;
	while !done() {
		assert!(
			tokio::time::Instant::now() < end,
			"timed out after {limit:?}: {what}"
		);
		tokio::time::sleep(Duration::from_millis(20)).await;
	}
}

async fn secs(s: u64) {
	tokio::time::sleep(Duration::from_secs(s)).await;
}

/// A host and a client behind their own NATs, registered with one relay.
struct Pair {
	world: World,
	host_node: Arc<Node>,
	client_node: Arc<Node>,
	h: End,
	c: End,
	id: DeviceId,
}

impl Pair {
	/// The relay path is 5 ms per hop slower than the direct one, so `Auto` picks direct
	/// whatever the machine's load.
	async fn new(seed: u64, mode: NetworkMode) -> Self {
		Self::in_world(World::new(seed).await, mode).await
	}

	async fn in_world(world: World, mode: NetworkMode) -> Self {
		let (host_node, h) = world.node(mode).await;
		let (client_node, c) = world.node(mode).await;
		for n in [h, c] {
			world.set_both(n, End::Relay, Link::delay_ms(5));
		}
		let id = host_node.self_id().await.expect("the host has an id");
		Self {
			world,
			host_node,
			client_node,
			h,
			c,
			id,
		}
	}

	fn host(&self, policy: Policy) -> Host {
		Host::start(self.host_node.clone(), policy)
	}

	async fn connect(&self) -> Result<Session, ConnError> {
		self.client_node.connect(self.id).await
	}

	/// Connect to an unattended host and start streaming.
	async fn play(&self, play: Play) -> (Host, Client) {
		let host = self.host(Policy::unattended());
		let session = self.connect().await.expect("connect");
		(host, start(session, play).await)
	}

	/// What crossed the direct path so far.
	fn direct(&self) -> world::Count {
		self.world.count_both(self.h, self.c)
	}

	/// Impair the media path of a session, whichever way it runs.
	fn impair(&self, link: Link) {
		self.world.set_both(self.h, self.c, link);
		self.world.set_both(self.h, End::Relay, link);
	}
}

/// Get into an unattended host and start the stream.
async fn start(mut session: Session, play: Play) -> Client {
	let r = authenticate(&mut session, "").await.expect("authenticate");
	assert_eq!(r, AuthOutcome::Accepted);
	Client::play(session, play).await
}
