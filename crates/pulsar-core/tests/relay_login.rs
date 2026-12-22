//! What a node does when a relay refuses its login: during the first registration, and when a
//! heartbeat finds the registration gone after the operator changed the password.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use pulsar_core::proto::{self, ClientMsg, DeviceId, ErrCode, RelayMsg, Token};
use pulsar_core::{ConnError, Identity, NetworkMode, Node, RelayCreds};
use pulsar_relay::{Relay, RelayAuth};
use tokio::net::UdpSocket;
use tokio::time::timeout;

const THROTTLED: &str = "too many attempts, try again later";

fn password(p: &str) -> RelayCreds {
	RelayCreds { password: Some(p.into()), ..RelayCreds::none() }
}

async fn node(relay: SocketAddr, creds: RelayCreds) -> Arc<Node> {
	Node::bind_with_identity_creds(
		"127.0.0.1:0".parse().unwrap(),
		relay,
		NetworkMode::RelayOnly,
		"n".into(),
		Identity::generate(),
		creds,
	)
	.await
	.unwrap()
}

/// A relay played by the test.
struct Script(UdpSocket, Option<SocketAddr>);

impl Script {
	async fn new() -> Self {
		Self(UdpSocket::bind("127.0.0.1:0").await.unwrap(), None)
	}

	async fn send(&self, m: RelayMsg) {
		self.0.send_to(&proto::encode(&m), self.1.unwrap()).await.unwrap();
	}

	async fn refuse(&self, code: ErrCode, message: &str) {
		self.send(RelayMsg::Error { code, message: message.into() }).await;
	}

	async fn challenge(&self) {
		self.send(RelayMsg::AuthRequired { password: true, totp: false, nonce: [3; 16] }).await;
	}

	/// The auth proof of the next `Register`; `Err` when none comes.
	async fn register(&mut self) -> Result<Option<proto::AuthProof>, ()> {
		let mut buf = [0u8; 2048];
		loop {
			let got = timeout(Duration::from_millis(700), self.0.recv_from(&mut buf)).await;
			let (n, from) = got.map_err(|_| ())?.unwrap();
			self.1 = Some(from);
			if let Ok(ClientMsg::Register { auth, .. }) = proto::decode(&buf[..n]) {
				return Ok(auth);
			}
		}
	}

	async fn registered(&self, auth_key: Option<&str>) {
		self.send(RelayMsg::Registered {
			id: DeviceId(123_456_789),
			token: Token([1; 16]),
			e2e_required: false,
			auth_key: auth_key.map(Into::into),
		})
		.await;
	}

	/// The registration is gone; the node presents its password (or not) when challenged.
	async fn dropped(&mut self) -> Option<bool> {
		self.refuse(ErrCode::NotRegistered, "unknown id/token").await;
		let first = self.register().await.expect("registers again");
		assert!(first.is_none_or(|p| p.password.is_none()));
		self.challenge().await;
		self.register().await.ok().map(|p| p.unwrap().password.is_some())
	}
}

#[tokio::test]
async fn a_refused_password_is_not_sent_again() {
	let mut relay = Script::new().await;
	let n = node(relay.0.local_addr().unwrap(), password("old")).await;
	let reg = tokio::spawn({
		let n = n.clone();
		async move { n.register().await }
	});
	relay.register().await.unwrap();
	relay.registered(None).await;
	reg.await.unwrap().unwrap();

	assert_eq!(relay.dropped().await, Some(true), "the password answers the challenge");
	// Not checked says nothing about the password: keep it.
	relay.refuse(ErrCode::BadAuth, THROTTLED).await;
	assert_eq!(relay.dropped().await, Some(true));
	// Wrong: forget it.
	relay.refuse(ErrCode::BadAuth, "relay authentication failed").await;
	assert_eq!(relay.dropped().await, None);
	assert_eq!(relay.dropped().await, None);
	// A new one from the app is used.
	n.set_relay_creds(password("new"));
	assert_eq!(relay.dropped().await, Some(true));
}

#[tokio::test]
async fn an_issued_key_replaces_the_stored_one() {
	let mut relay = Script::new().await;
	let creds = RelayCreds { key: Some("old-key".into()), ..password("pw") };
	let n = node(relay.0.local_addr().unwrap(), creds).await;
	let reg = tokio::spawn({
		let n = n.clone();
		async move { n.register().await }
	});
	assert_eq!(relay.register().await.unwrap().unwrap().key.as_deref(), Some("old-key"));
	relay.challenge().await;
	relay.register().await.unwrap();
	relay.registered(Some("new-key")).await;
	reg.await.unwrap().unwrap();
	relay.refuse(ErrCode::NotRegistered, "unknown id/token").await;
	assert_eq!(relay.register().await.unwrap().unwrap().key.as_deref(), Some("new-key"));
}

#[tokio::test]
async fn login_errors_are_specific_and_do_not_stick() {
	let relay = Relay::bind("127.0.0.1:0".parse().unwrap()).await.unwrap().with_auth(RelayAuth {
		password: Some("right".into()),
		totp_secret: None,
		require_e2e: false,
	});
	let addr = relay.local_addr().unwrap();
	tokio::spawn(relay.run());
	// The same node, right after a wrong password: the right one works.
	let n = node(addr, password("wrong")).await;
	assert!(matches!(n.register().await, Err(ConnError::RelayAuthFailed)));
	n.set_relay_creds(password("right"));
	n.register().await.expect("the second attempt is judged on its own");
	// Over the limit: a different error for right and wrong passwords alike.
	for i in 0..4 {
		let r = node(addr, password(&format!("x{i}"))).await.register().await;
		assert!(matches!(r, Err(ConnError::RelayAuthFailed)), "{r:?}");
	}
	for p in ["right", "x9"] {
		let r = node(addr, password(p)).await.register().await;
		assert!(matches!(r, Err(ConnError::RelayAuthThrottled)), "{r:?}");
	}
}

#[tokio::test]
async fn a_full_relay_is_reported() {
	let relay = Relay::bind("127.0.0.1:0".parse().unwrap()).await.unwrap().with_max_devices_per_source(1);
	let addr = relay.local_addr().unwrap();
	tokio::spawn(relay.run());
	let a = node(addr, RelayCreds::none()).await;
	a.register().await.unwrap();
	let b = node(addr, RelayCreds::none()).await;
	assert!(matches!(b.register().await, Err(ConnError::RelayFull)));
}
