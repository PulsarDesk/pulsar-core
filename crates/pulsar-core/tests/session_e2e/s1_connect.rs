//! Register, connect through the relay and directly, authenticate, upgrade to post-quantum.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use pulsar_core::service::{
	authenticate, recv_host_auth, request_stream, send_auth, send_input, AuthOutcome, HostAuth,
	InputEvent,
};
use pulsar_core::{ConnError, Identity, NetworkMode, Session, Transport};
use tokio::time::timeout;

use crate::client::stream_request;
use crate::host::{Policy, Popup};
use crate::{until, Pair, SOON};

const PASSWORD: &str = "uk66-379t";

async fn auth(s: &mut Session, pw: &str) -> AuthOutcome {
	timeout(SOON, authenticate(s, pw))
		.await
		.expect("the host answers")
		.expect("authenticate")
}

async fn assert_secure(s: &Session) {
	assert!(s.is_forward_secret().await, "forward secret");
	assert!(s.is_pq().await, "post-quantum upgrade");
	assert!(s.peer_pq_key().await.is_some(), "post-quantum identity");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_only_with_password() {
	let p = Pair::new(1, NetworkMode::RelayOnly).await;
	p.world.secret(PASSWORD);
	let host = p.host(Policy::password(PASSWORD));
	let mut s = p.connect().await.unwrap();
	assert_eq!(s.transport(), Transport::Relay);
	assert_secure(&s).await;
	assert_eq!(auth(&mut s, PASSWORD).await, AuthOutcome::Accepted);
	until("the host accepts", SOON, || host.accepted() == 1).await;
	assert_eq!(
		host.log.pq_sessions.load(Relaxed),
		1,
		"the host sees the upgrade too"
	);
	assert_eq!(
		p.direct().sent,
		0,
		"relay-only never touches the peer directly"
	);
	assert_eq!(
		p.world.leaks(),
		0,
		"the password never crosses the wire in the clear"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn punched_direct_with_password() {
	let p = Pair::new(2, NetworkMode::Auto).await;
	let host = p.host(Policy::password(PASSWORD));
	let mut s = p.connect().await.unwrap();
	assert_eq!(s.transport(), Transport::Direct);
	assert_secure(&s).await;
	let relayed = p.world.count(p.c, crate::End::Relay).bytes;
	assert_eq!(auth(&mut s, PASSWORD).await, AuthOutcome::Accepted);
	until("the host accepts", SOON, || host.accepted() == 1).await;
	assert!(p.direct().sent > 0);
	// Heartbeats and path probes may cross the relay; the session itself must not.
	assert!(p.world.count(p.c, crate::End::Relay).bytes - relayed < 2_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_address_without_a_relay() {
	let p = Pair::new(3, NetworkMode::Auto).await;
	let _host = p.host(Policy::password(PASSWORD));
	for n in [p.h, p.c] {
		p.world.set_both(n, crate::End::Relay, crate::Link::cut());
	}
	let mut s = p
		.client_node
		.connect_direct(p.world.external_addr(p.h), None)
		.await
		.unwrap();
	assert_eq!(s.transport(), Transport::Direct);
	assert_secure(&s).await;
	assert_eq!(auth(&mut s, PASSWORD).await, AuthOutcome::Accepted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_password_never_gets_in() {
	let p = Pair::new(4, NetworkMode::Auto).await;
	let host = p.host(Policy::password(PASSWORD));
	let mut s = p.connect().await.unwrap();
	for wrong in ["", "uk66-379x", "UK66"] {
		assert_eq!(
			auth(&mut s, wrong).await,
			AuthOutcome::NeedPassword,
			"{wrong:?}"
		);
	}
	assert_eq!(host.accepted(), 0);
	assert_eq!(
		auth(&mut s, PASSWORD).await,
		AuthOutcome::Accepted,
		"a retry with the right one works"
	);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_works_before_the_host_accepts() {
	let p = Pair::new(5, NetworkMode::Auto).await;
	let host = p.host(Policy::password(PASSWORD));
	let mut s = p.connect().await.unwrap();
	for _ in 0..5 {
		send_input(
			&mut s,
			&InputEvent::Key {
				code: 30,
				down: true,
			},
		)
		.await
		.unwrap();
		request_stream(&mut s, &stream_request(5000, 1280, 720, 60))
			.await
			.unwrap();
	}
	// Still at the door: the host answers the probe with "password", not with a stream.
	assert_eq!(auth(&mut s, "").await, AuthOutcome::NeedPassword);
	assert!(
		timeout(Duration::from_secs(1), s.recv()).await.is_err(),
		"no media without access"
	);
	assert!(host.injected().is_empty() && host.log.requests.lock().unwrap().is_empty());
}

/// The client asks without a password; the person at the host decides.
async fn popup(seed: u64, answer: Popup) -> (Pair, crate::Host, HostAuth) {
	let p = Pair::new(seed, NetworkMode::Auto).await;
	let host = p.host(Policy::popup(answer));
	let mut s = p.connect().await.unwrap();
	send_auth(&mut s, "").await.unwrap();
	let verdict = timeout(SOON, async {
		loop {
			match recv_host_auth(&mut s).await {
				HostAuth::NeedPassword | HostAuth::Other => {}
				v => return v,
			}
		}
	})
	.await
	.expect("a verdict");
	(p, host, verdict)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_popup_allow() {
	let (_p, host, v) = popup(6, Popup::Allow).await;
	assert!(matches!(v, HostAuth::Ok));
	assert!(!host.view_only.load(Relaxed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_popup_allow_view_only() {
	let (_p, host, v) = popup(7, Popup::AllowViewOnly).await;
	assert!(matches!(v, HostAuth::Ok));
	assert!(host.view_only.load(Relaxed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_popup_deny() {
	let (_p, host, v) = popup(8, Popup::Deny).await;
	assert!(matches!(v, HostAuth::Denied));
	until("the rejection is logged", SOON, || {
		host.log.rejected.load(Relaxed) == 1
	})
	.await;
	assert_eq!(host.accepted(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unattended_access() {
	let p = Pair::new(9, NetworkMode::Auto).await;
	let _host = p.host(Policy::unattended());
	let mut s = p.connect().await.unwrap();
	assert_eq!(auth(&mut s, "").await, AuthOutcome::Accepted);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pinned_identity_must_match() {
	let p = Pair::new(10, NetworkMode::Auto).await;
	let _host = p.host(Policy::unattended());
	let other = Identity::generate().public_bytes();
	let r = p.client_node.connect_pinned(p.id, Some(other)).await;
	assert!(
		matches!(r, Err(ConnError::IdentityChanged(id)) if id == p.id),
		"{:?}",
		r.err()
	);
	assert!(p
		.client_node
		.connect_pinned(p.id, Some(p.host_node.public_key()))
		.await
		.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn blocked_hole_punch_falls_back_or_fails_by_mode() {
	let p = Pair::new(11, NetworkMode::Auto).await;
	let _host = p.host(Policy::unattended());
	p.world.set_both(p.h, p.c, crate::Link::cut());
	let mut s = p.connect().await.unwrap();
	assert_eq!(s.transport(), Transport::Relay);
	assert_eq!(auth(&mut s, "").await, AuthOutcome::Accepted);

	let (strict, c) = p.world.node(NetworkMode::P2pOnly).await;
	p.world.set_both(p.h, c, crate::Link::cut());
	let r = strict.connect(p.id).await;
	assert!(matches!(r, Err(ConnError::P2pFailed)), "{:?}", r.err());
}
