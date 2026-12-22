//! An established, end-to-end-encrypted [`Session`] with a peer.

use super::*;

/// An established (encrypted) session with a peer.
pub struct Session {
	pub(super) id: SessionId,
	pub(super) peer: DeviceId,
	pub(super) transport: Transport,
	pub(super) node: Arc<Node>,
	pub(super) data_rx: mpsc::UnboundedReceiver<Vec<u8>>,
	/// The relay's per-session forwarding rate cap (kbit/s; `0` = uncapped). Set from the
	/// `PeerFound` on the relay-fallback rendezvous path, `0` on direct/host-accept paths.
	/// Meaningful only when [`transport`](Self::transport) is `Relay` (then the media rides
	/// the relay and its cap applies) — the caller clamps its stream bitrate accordingly.
	pub(super) rate_cap_kbps: u32,
	/// Client-side PAKE state between sending `AuthPake` and the host's reply (see
	/// `service::pake`). `None` outside a password attempt.
	pub(crate) pake_client: Option<crate::service::pake::ClientPending>,
	/// The request that is repeated until it is answered (see `resend`).
	pub(crate) resend: super::resend::Resend,
}

impl Drop for Session {
	/// Remove this session's state from the node so its inbound-data sender is
	/// dropped — otherwise a host accepting many connections leaks one
	/// `SessionState` (with its channel) per session, forever.
	fn drop(&mut self) {
		let node = self.node.clone();
		let id = self.id;
		if let Ok(handle) = tokio::runtime::Handle::try_current() {
			handle.spawn(async move {
				node.inner.lock().await.sessions.remove(&id);
			});
		}
	}
}

impl Session {
	pub fn id(&self) -> SessionId {
		self.id
	}
	pub fn peer(&self) -> DeviceId {
		self.peer
	}
	pub fn transport(&self) -> Transport {
		self.transport
	}
	/// The relay's per-session forwarding rate cap in kbit/s (`0` = uncapped). Apply it as a
	/// stream-bitrate ceiling only when [`transport`](Self::transport) is `Relay`.
	pub fn rate_cap_kbps(&self) -> u32 {
		self.rate_cap_kbps
	}

	/// Encrypt and send a payload over whichever transport this session uses.
	pub async fn send(&self, payload: &[u8]) -> Result<(), ConnError> {
		send_payload(&self.node, self.id, payload).await
	}

	/// A cloneable send-only handle to this session, so other tasks (the media
	/// forwarder) can transmit concurrently while the owner keeps `recv()`.
	pub fn sender(&self) -> SessionSender {
		SessionSender {
			node: self.node.clone(),
			id: self.id,
		}
	}

	/// Receive the next decrypted inbound payload. While a request is unanswered this also
	/// repeats it (see `resend`). Cancel-safe.
	pub async fn recv(&mut self) -> Option<Vec<u8>> {
		loop {
			let got = match self.resend.due() {
				None => self.data_rx.recv().await,
				Some(due) => match tokio::time::timeout_at(due, self.data_rx.recv()).await {
					Ok(got) => got,
					Err(_) => {
						for m in self.resend.take_due() {
							let _ = self.send(&m).await;
						}
						continue;
					}
				},
			};
			if let Some(b) = &got {
				self.resend.on_inbound(b);
			}
			return got;
		}
	}

	/// Non-blocking receive of an already-queued inbound payload, or `None` if the
	/// queue is momentarily empty. Lets a reader drain a burst backlog (and drop
	/// stale frames) instead of decoding a FIFO queue at real-time speed forever.
	pub fn try_recv(&mut self) -> Option<Vec<u8>> {
		self.data_rx.try_recv().ok().inspect(|b| self.resend.on_inbound(b))
	}

	/// The `Auto` path comparison's best round-trip per path in ms — `(direct, relay)`,
	/// `None` for a path that never answered — once it has run for this session.
	pub async fn path_latency(&self) -> Option<(Option<f32>, Option<f32>)> {
		self.node.inner.lock().await.sessions.get(&self.id).and_then(|s| s.path_ms)
	}

	/// Refresh the transport from the live session state (it may upgrade to
	/// `Direct` once a late hole-punch succeeds).
	pub async fn live_transport(&self) -> Transport {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.map(|s| {
				if s.direct_ok && !s.relay_preferred {
					Transport::Direct
				} else {
					s.transport
				}
			})
			.unwrap_or(self.transport)
	}

	/// The peer's observed UDP address (for directing a media stream at it).
	pub async fn peer_addr(&self) -> Option<std::net::SocketAddr> {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.map(|s| s.peer_addr)
	}

	/// The peer's static X25519 public key that this session's E2E key was derived
	/// against. The caller can pin it to the requested id on first connect (TOFU)
	/// and pass it back as `connect_pinned`'s `expected` on later connects so a
	/// malicious relay can't silently substitute a different peer behind a known
	/// id. `None` only if the session state was already torn down.
	pub async fn peer_pubkey(&self) -> Option<PublicKey> {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.map(|s| s.peer_pubkey)
	}

	/// Whether this session's key is forward secret (both ends sent an ephemeral key).
	pub async fn is_forward_secret(&self) -> bool {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.is_some_and(|s| s.crypto.is_forward_secret())
	}

	/// Whether this session completed the post-quantum upgrade (hybrid X25519 + ML-KEM-1024
	/// key, see `crate::pq`). `false` with a peer running an older Pulsar: warn the user.
	pub async fn is_pq(&self) -> bool {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.is_some_and(|s| s.pq.done && s.crypto.is_pq())
	}

	/// Hash of the peer's verified ML-DSA-87 identity key (`crate::pq::key_hash`), for the
	/// app to pin next to the X25519 key. `None` before / without the upgrade, or when the
	/// peer has no post-quantum identity.
	pub async fn peer_pq_key(&self) -> Option<[u8; 32]> {
		self.node.inner.lock().await.sessions.get(&self.id).and_then(|s| s.pq.peer_key)
	}

	/// Whether the peer advertised the PAKE session-auth handshake (`CAP_PAKE`).
	pub async fn peer_supports_pake(&self) -> bool {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.is_some_and(|s| s.peer_caps & pulsar_proto::CAP_PAKE != 0)
	}

	/// Whether the peer can answer a host's two-factor (TOTP) challenge (`CAP_TOTP`).
	pub async fn peer_supports_totp(&self) -> bool {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.is_some_and(|s| s.peer_caps & pulsar_proto::CAP_TOTP != 0)
	}

	/// The secret channel-binding value of this session's key (see
	/// [`crate::crypto::Session::binding`]). `None` once the session is gone.
	pub(crate) async fn channel_binding(&self) -> Option<[u8; 32]> {
		self.node
			.inner
			.lock()
			.await
			.sessions
			.get(&self.id)
			.map(|s| s.crypto.binding())
	}
}

/// A cloneable, send-only handle to an established session (see [`Session::sender`]).
/// Sends the same sealed frames over the same transport; safe to use concurrently
/// with the owning `Session` (the per-session crypto seq is serialized internally).
#[derive(Clone)]
pub struct SessionSender {
	node: Arc<Node>,
	id: SessionId,
}

impl SessionSender {
	pub async fn send(&self, payload: &[u8]) -> Result<(), ConnError> {
		send_payload(&self.node, self.id, payload).await
	}

	/// The state of the session's link, for `crate::transfer`. `None`: the session is over.
	pub(crate) async fn link(&self) -> Option<Link> {
		let g = self.node.inner.lock().await;
		let s = g.sessions.get(&self.id)?;
		Some(Link {
			heard: s.stamps.direct().max(s.stamps.relay()),
			media: s.stamps.media.load(std::sync::atomic::Ordering::Relaxed),
			relayed: s.transport == Transport::Relay,
			relay_total: s.relay_total,
			relay_sent: s.stamps.relay_sent.load(std::sync::atomic::Ordering::Relaxed),
			relay_received: s.stamps.relay_received.load(std::sync::atomic::Ordering::Relaxed),
		})
	}
}

/// See [`SessionSender::link`].
pub(crate) struct Link {
	/// When the last authenticated packet of the peer came in.
	pub heard: Option<std::time::Instant>,
	/// Bytes of video and audio that crossed so far, both directions.
	pub media: u64,
	pub relayed: bool,
	/// The relay drops everything of the session after so many bytes; 0 = it did not say.
	pub relay_total: u64,
	/// ... and counts these: what this side sent through it, and what came in.
	pub relay_sent: u64,
	pub relay_received: u64,
}

/// Shared seal+route body for [`Session::send`] / [`SessionSender::send`].
pub(super) async fn send_payload(node: &Arc<Node>, id: SessionId, payload: &[u8]) -> Result<(), ConnError> {
	// Hold node.inner ONLY to snapshot what we need: clone the (Arc-backed) crypto
	// handle, read+bump the send seq, and grab the route. The ChaCha20-Poly1305 seal
	// then runs AFTER the lock is released so a concurrent recv_loop isn't blocked
	// behind a full encrypt — the lock hold shrinks to ~one Arc clone + a HashMap
	// lookup. `send_seq` stays a plain counter bumped under this brief lock.
	let (crypto, seq, transport, peer_addr, relay_creds, stamps) = {
		let mut g = node.inner.lock().await;
		// Copy the relay creds out before the mutable session borrow (only the relay
		// path needs them; the direct path leaves them unused, as before).
		let self_id = g.self_id;
		let token = g.token;
		let s = g.sessions.get_mut(&id).ok_or(ConnError::P2pFailed)?;
		let seq = s.send_seq;
		s.send_seq += 1;
		s.stamps.note(payload);
		let crypto = s.crypto.clone();
		let transport = s.transport;
		let peer_addr = s.peer_addr;
		let relay_creds = match transport {
			Transport::Direct => None,
			Transport::Relay => Some((
				self_id.ok_or(ConnError::NotRegistered)?,
				token.ok_or(ConnError::NotRegistered)?,
			)),
		};
		(crypto, seq, transport, peer_addr, relay_creds, s.stamps.clone())
	};
	// Seal off-lock, then frame for the chosen transport.
	let inner = PeerMsg::Data {
		session: id,
		seq,
		payload: crypto.seal(seq, payload),
	};
	let (frame, dest) = match transport {
		Transport::Direct => (encode(&inner), peer_addr),
		Transport::Relay => {
			let (self_id, token) = relay_creds.expect("relay_creds set on the relay path");
			let payload = encode(&inner);
			let bytes = payload.len() as u64;
			stamps.relay_sent.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
			(
				encode(&ClientMsg::RelayData {
					id: self_id,
					token,
					session: id,
					payload,
				}),
				node.relay,
			)
		}
	};
	node.sock.send_to(&frame, dest).await?;
	super::node::count_tx(frame.len(), dest == node.relay);
	Ok(())
}
