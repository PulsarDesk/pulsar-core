//! The [`Node`] endpoint: register → P2P → relay-fallback orchestration, plus
//! the background receive and heartbeat loops.

use std::sync::Weak;

use super::resend::Backoff;
use super::*;

/// Mint a random session id constrained to 53 bits.
///
/// `SessionId` is a `u64`, but the desktop host exposes it to its SvelteKit
/// connections-window UI (the per-row "disconnect" button passes the sid back to
/// `disconnect_peer`). JSON numbers are IEEE-754 doubles, exact only up to 2^53, so
/// a full random `u64` is silently rounded on the JS round-trip — the returned sid
/// then never matches the `incoming` map key and the host can't tear the session
/// down (the disconnect button appears to do nothing). 53 bits keeps the value
/// JS-exact while leaving ample randomness to demux concurrent sessions.
fn new_session_id() -> SessionId {
	rand::random::<u64>() & ((1u64 << 53) - 1)
}

/// Bytes this process moved over its Pulsar sockets (every node): received, and sent on the
/// session data path + relay heartbeats — in all, and the part to / from the relay. The
/// app's "data used" counters.
static TRAFFIC_RX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static TRAFFIC_TX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RELAY_RX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static RELAY_TX: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Data used since the app started, bytes.
#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct Traffic {
	/// Everything Pulsar received / sent (direct and relayed).
	pub rx: u64,
	pub tx: u64,
	/// The part that went through the relay.
	pub relay_rx: u64,
	pub relay_tx: u64,
}

pub fn traffic() -> Traffic {
	use std::sync::atomic::Ordering::Relaxed;
	Traffic {
		rx: TRAFFIC_RX.load(Relaxed),
		tx: TRAFFIC_TX.load(Relaxed),
		relay_rx: RELAY_RX.load(Relaxed),
		relay_tx: RELAY_TX.load(Relaxed),
	}
}
pub(super) fn count_tx(n: usize, to_relay: bool) {
	use std::sync::atomic::Ordering::Relaxed;
	TRAFFIC_TX.fetch_add(n as u64, Relaxed);
	if to_relay {
		RELAY_TX.fetch_add(n as u64, Relaxed);
	}
}

/// Round trips to the relay, timed from each `Heartbeat` to its `HeartbeatAck` (acks carry no
/// id, and a relay answers in order, so the oldest unanswered send is the one acked; sends
/// unanswered after [`RELAY_ACK_TIMEOUT`] count as lost).
#[derive(Default)]
pub(super) struct RelayRtt {
	pending: std::collections::VecDeque<std::time::Instant>,
	samples: std::collections::VecDeque<f32>,
	sent: u64,
	acked: u64,
	last_ack: Option<std::time::Instant>,
	last_probe: Option<std::time::Instant>,
}
const RELAY_ACK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
/// Samples kept for the app's graph.
const RELAY_SAMPLES: usize = 60;

/// The relay link as the app shows it.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct RelayStats {
	/// Recent round trips, oldest first, milliseconds.
	pub rtt_ms: Vec<f32>,
	/// Heartbeats sent / answered since the node started.
	pub sent: u64,
	pub acked: u64,
	/// Milliseconds since the relay last answered (`None` = never).
	pub last_ack_ms: Option<u64>,
}

/// A Pulsar endpoint: one UDP socket, one identity, talking to one relay.
pub struct Node {
	pub(super) sock: Arc<UdpSocket>,
	pub(super) identity: Identity,
	pub(super) relay: SocketAddr,
	pub(super) mode: NetworkMode,
	pub(super) name: String,
	pub(super) registered: Notify,
	/// Signalled by the `Registered` handler when a RE-registration returns a
	/// DIFFERENT id than we already held — e.g. the relay restarted/lost its
	/// `by_pubkey` map and minted a fresh 9-digit id. Lets the app re-advertise
	/// the new id (UI + LAN beacon) instead of broadcasting the dead old one.
	/// `Arc` so a watcher can await it (`id_changed_handle`) without pinning the
	/// `Node` alive across the await (mirrors `shutdown`).
	pub(super) id_changed: Arc<Notify>,
	/// Signalled when the relay rejects a re-registration from an already-online
	/// node with `IncompatibleVersion` (relay was redeployed with a newer protocol
	/// version). The heartbeat will keep bouncing; the node is effectively stranded.
	/// Lets the app surface an "update required" error and go offline cleanly
	/// instead of silently advertising a dead id forever.
	pub(super) version_error: Arc<Notify>,
	pub(super) inner: Mutex<Inner>,
	pub(super) incoming_tx: mpsc::UnboundedSender<Session>,
	pub(super) incoming_rx: Mutex<mpsc::UnboundedReceiver<Session>>,
	/// Signalled by `Drop` so `recv_loop` exits immediately (see below).
	pub(super) shutdown: Arc<Notify>,
	/// Credentials for a relay with an auth policy (v4). Empty for the public/open relay.
	/// Consulted only when the relay answers a registration with `AuthRequired`; the raw
	/// password is turned into a nonce-bound proof (never sent as-is), and the TOTP code is
	/// one-shot (the app supplies a fresh one per `go_online`). Behind a `std::sync::Mutex`
	/// so the app can update it (e.g. after prompting for a password/2FA) and re-register on
	/// the SAME node without rebinding the socket.
	pub(super) relay_creds: std::sync::Mutex<RelayCreds>,
	/// Ask the local router for a port mapping (NAT-PMP / UPnP) on the first `register()`
	/// (see `portmap.rs`). On by default; the app turns it off from its settings.
	pub(super) port_mapping: std::sync::atomic::AtomicBool,
	pub(super) portmap_started: std::sync::atomic::AtomicBool,
	/// Signalled by `Drop`: the port-mapping keeper deletes the router mapping and exits.
	pub(super) portmap_stop: Arc<Notify>,
	/// Our answer to the relay's latest proof-of-possession challenge, sent with every
	/// `Register` (see [`Self::register_bytes`]); `None` until the relay asks.
	pub(super) pop: std::sync::Mutex<Option<pulsar_proto::PopProof>>,
	/// The auth proof the last `Register` carried, re-sent when a `PopChallenge` interrupts it.
	pub(super) last_auth: std::sync::Mutex<Option<pulsar_proto::AuthProof>>,
	/// `PopChallenge`s answered in the current 10 s window: (window start, count). Caps the
	/// answers so a misbehaving relay can't make us loop.
	pub(super) pop_answers: std::sync::Mutex<(std::time::Instant, u32)>,
	/// Heartbeat round trips to the relay (see [`RelayRtt`]).
	pub(super) relay_rtt: std::sync::Mutex<RelayRtt>,
}

/// Credentials a node offers to a relay that requires authentication (v4). Both optional;
/// a plain open relay uses [`RelayCreds::none`].
#[derive(Clone, Default)]
pub struct RelayCreds {
	/// A previously issued ACCESS KEY for this relay. Tried first on every registration,
	/// so a device that authenticated once is never prompted again. The app persists
	/// whatever `Node::issued_relay_key()` reports after a successful registration.
	pub key: Option<String>,
	/// The relay password, if the operator set one. Used to build the nonce-bound proof.
	/// Only needed for the FIRST registration from this device (or after the operator
	/// rotates the relay's credentials) — the app should NOT store it.
	pub password: Option<String>,
	/// A current TOTP (2FA) code, if the operator requires 2FA. One-shot: the app reads it
	/// from the user and passes a fresh code on each registration attempt.
	pub totp: Option<String>,
}

impl RelayCreds {
	/// No credentials — the default for the public/open relay.
	pub fn none() -> Self {
		Self::default()
	}
}

impl Drop for Node {
	/// Wake `recv_loop` so it exits: it holds a strong `Arc<UdpSocket>`, so an
	/// idle dropped node would otherwise keep its (well-known) port bound until
	/// the next stray datagram — and `go_online`'s re-bind to port 21118 would
	/// silently fall back to an ephemeral port.
	fn drop(&mut self) {
		// notify_one stores a permit, so the wakeup also lands if the loop is
		// mid-dispatch rather than parked in its select! right now.
		self.shutdown.notify_one();
		// Wake any id-rotation watcher (`id_changed_handle`) so it re-checks its
		// Weak<Node>, sees the node is gone, and exits instead of parking forever.
		self.id_changed.notify_one();
		// Wake any version-error watcher so it exits cleanly too.
		self.version_error.notify_one();
		// Release the router port mapping (if one was made).
		self.portmap_stop.notify_one();
	}
}

impl Node {
	/// Bind locally and start the receive loop. `relay` is the configurable
	/// rendezvous server; `local` may be `0.0.0.0:0` for an ephemeral port.
	pub async fn bind(
		local: SocketAddr,
		relay: SocketAddr,
		mode: NetworkMode,
	) -> std::io::Result<Arc<Self>> {
		Self::bind_named(local, relay, mode, "Pulsar".into()).await
	}

	pub async fn bind_named(
		local: SocketAddr,
		relay: SocketAddr,
		mode: NetworkMode,
		name: String,
	) -> std::io::Result<Arc<Self>> {
		Self::bind_with_identity(local, relay, mode, name, Identity::generate()).await
	}

	/// Like [`Self::bind_named`] but with a caller-provided [`Identity`]. The app
	/// passes a **persisted** identity here so the device's relay-assigned ID is
	/// stable across restarts (the relay maps pubkey → id).
	pub async fn bind_with_identity(
		local: SocketAddr,
		relay: SocketAddr,
		mode: NetworkMode,
		name: String,
		identity: Identity,
	) -> std::io::Result<Arc<Self>> {
		Self::bind_with_identity_creds(local, relay, mode, name, identity, RelayCreds::none()).await
	}

	/// Like [`Self::bind_with_identity`] but with credentials for a relay that requires
	/// authentication (v4). Pass [`RelayCreds::none`] for the public/open relay.
	pub async fn bind_with_identity_creds(
		local: SocketAddr,
		relay: SocketAddr,
		mode: NetworkMode,
		name: String,
		identity: Identity,
		creds: RelayCreds,
	) -> std::io::Result<Arc<Self>> {
		// Media-over-session rides THIS one socket: a 15-150 Mbit stream's IDR / FEC bursts
		// overflow a small rcvbuf (UdpRcvbufErrors → silent packet loss that reads as network
		// loss → NACKs, ABR cuts, broken reference chains). Ask for 4 MiB each way before
		// binding. Stock Linux clamps that SILENTLY to net.core.rmem_max = 208 KiB (only a
		// tuned box — the Pi image, a gaming distro — has more); Android clamps hard too.
		// `tune_udp_buffers` tries SO_RCVBUFFORCE when the clamp hit (works with CAP_NET_ADMIN
		// only); the deb/rpm ship /usr/lib/sysctl.d/60-pulsar.conf. A buffer still under
		// 1 MiB is a WARNING with the fix, not an info line nobody reads.
		let sock = {
			use socket2::{Domain, Protocol, Socket, Type};
			let domain = if local.is_ipv4() {
				Domain::IPV4
			} else {
				Domain::IPV6
			};
			let s = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
			let r = crate::netpath::tune_udp_buffers(&s, crate::netpath::UDP_BUF_WANT);
			if r.ok() {
				tracing::info!(requested = r.requested, recv = r.recv, send = r.send, forced = r.forced, "UDP socket buffers");
			} else {
				tracing::warn!(
					requested = r.requested,
					recv = r.recv,
					send = r.send,
					"UDP receive buffer is under 1 MiB: stream bursts will be dropped by the kernel — {}",
					crate::netpath::udp_buf_hint()
				);
			}
			s.set_nonblocking(true)?;
			s.bind(&local.into())?;
			UdpSocket::from_std(s.into())?
		};
		let sock = Arc::new(sock);
		let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
		let node = Arc::new(Self {
			sock,
			identity,
			relay,
			mode,
			name,
			registered: Notify::new(),
			id_changed: Arc::new(Notify::new()),
			version_error: Arc::new(Notify::new()),
			inner: Mutex::new(Inner::default()),
			incoming_tx,
			incoming_rx: Mutex::new(incoming_rx),
			shutdown: Arc::new(Notify::new()),
			relay_creds: std::sync::Mutex::new(creds),
			port_mapping: std::sync::atomic::AtomicBool::new(true),
			portmap_started: std::sync::atomic::AtomicBool::new(false),
			portmap_stop: Arc::new(Notify::new()),
			pop: std::sync::Mutex::new(None),
			last_auth: std::sync::Mutex::new(None),
			pop_answers: std::sync::Mutex::new((std::time::Instant::now(), 0)),
			relay_rtt: std::sync::Mutex::new(RelayRtt::default()),
		});
		let weak = Arc::downgrade(&node);
		// Mid-session direct/relay re-evaluation (path.rs); exits at once outside `Auto`.
		tokio::spawn(super::path::watch_loop(weak.clone()));
		tokio::spawn(recv_loop(weak));
		Ok(node)
	}

	/// A key-only [`AuthProof`] for the OPENING registration: a device that already holds
	/// an access key presents it up front, so an authenticated relay lets it in without
	/// ever issuing a challenge (no prompt). `None` when we hold no key.
	pub(super) fn key_only_proof(&self) -> Option<pulsar_proto::AuthProof> {
		let key = self.relay_creds.lock().unwrap().key.clone()?;
		Some(pulsar_proto::AuthProof {
			nonce: [0u8; 16],
			password: None,
			totp: None,
			key: Some(key),
		})
	}

	/// The access key the relay issued on the last successful registration, if it handed
	/// one out. The app persists this and passes it back in [`RelayCreds::key`] next time,
	/// which is what makes the password/2FA prompt a once-per-device event.
	pub async fn issued_relay_key(&self) -> Option<String> {
		self.inner.lock().await.issued_key.clone()
	}

	/// Replace the relay credentials (e.g. after the app prompted for a password / 2FA code
	/// following a [`ConnError::RelayAuthRequired`]). The next `register()` uses them.
	pub fn set_relay_creds(&self, creds: RelayCreds) {
		*self.relay_creds.lock().unwrap() = creds;
	}

	/// Allow or forbid the router port mapping (NAT-PMP / UPnP) this node asks for on its first
	/// `register()`. Default on; call before `register()` to turn it off.
	pub fn set_port_mapping(&self, enabled: bool) {
		self.port_mapping.store(enabled, std::sync::atomic::Ordering::Relaxed);
	}

	/// Map the node's UDP port on the local router, once per node, before the first relay
	/// registration (so the relay already sees the mapped flow). Skipped in relay-only mode
	/// (it never punches), when disabled, and for loopback-bound nodes (tests, same-PC relays):
	/// those must never touch the real router.
	async fn start_port_mapping(&self) {
		use std::sync::atomic::Ordering;
		if self.mode == NetworkMode::RelayOnly
			|| !self.port_mapping.load(Ordering::Relaxed)
			|| self.portmap_started.swap(true, Ordering::Relaxed)
		{
			return;
		}
		let Ok(local) = self.sock.local_addr() else { return };
		if local.ip().is_loopback() || self.relay.ip().is_loopback() {
			return;
		}
		let Some(SocketAddr::V4(lan)) = self.lan_candidate() else { return };
		super::portmap::start(local.port(), *lan.ip(), self.portmap_stop.clone()).await;
	}

	/// Whether the relay advertised end-to-end-encryption as required (learned at
	/// registration). Pulsar sessions are always E2E, so this is a policy/UI signal.
	pub async fn relay_e2e_required(&self) -> bool {
		self.inner.lock().await.e2e_required
	}

	pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
		self.sock.local_addr()
	}

	/// Our best same-LAN punch candidate: the OS-routed outbound v4 + the node's
	/// REAL bound port. Appended to the handshake blobs (`handshake_blob`) so
	/// a same-NAT peer can punch our private address instead of the lossy router
	/// hairpin. `None` when there's no usable v4 route (offline / v6-only).
	pub(super) fn lan_candidate(&self) -> Option<SocketAddr> {
		let port = self.sock.local_addr().ok()?.port();
		// Routing probe only — UDP connect() sends no packets.
		let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
		probe.connect("8.8.8.8:80").ok()?;
		match probe.local_addr().ok()?.ip() {
			std::net::IpAddr::V4(v4) if !v4.is_loopback() => Some(SocketAddr::new(v4.into(), port)),
			_ => None,
		}
	}

	/// Every same-LAN punch candidate we offer: the default-route address first (what
	/// [`Self::lan_candidate`] returns), then the private v4 address of every other up NIC
	/// (Ethernet + Wi-Fi at once; the real LAN address while a full-tunnel VPN owns the
	/// default route). Overlay VPN and virtual / container interfaces are left out: a
	/// ZeroTier or WireGuard address is not a LAN path (and would win the private-path
	/// preference over the native one), a Docker / Hyper-V bridge never leads to another
	/// machine.
	pub(super) fn lan_candidates(&self) -> Vec<SocketAddr> {
		let Ok(port) = self.sock.local_addr().map(|a| a.port()) else {
			return Vec::new();
		};
		let mut out: Vec<SocketAddr> = self.lan_candidate().into_iter().collect();
		if let Ok(ifs) = if_addrs::get_if_addrs() {
			for i in ifs {
				let std::net::IpAddr::V4(v4) = i.ip() else { continue };
				if !v4.is_private()
					|| crate::netpath::is_overlay_iface_name(&i.name)
					|| crate::netpath::is_virtual_iface_name(&i.name)
				{
					continue;
				}
				let a = SocketAddr::new(v4.into(), port);
				if !out.contains(&a) {
					out.push(a);
				}
			}
		}
		out
	}

	/// Our relay-path handshake blob for `hs` (see `handshake_blob`), carrying our LAN
	/// candidates (`parse_lan_candidates` is the counterpart). The REQUESTER side: it sends
	/// every candidate to the host it chose to connect to.
	pub(super) fn handshake_blob(&self, hs: &LocalHs) -> Vec<u8> {
		handshake_blob(self.identity.public_bytes(), hs, &self.lan_candidates())
	}

	/// The RESPONDER's handshake blob (the relay `Accept` answer). It goes to any requester
	/// that knows our id, before the session's password / approval, and the relay sees it in
	/// plaintext — so beyond the default-route candidate (always sent, as before) it carries
	/// only the NICs that share a subnet with one of the requester's own candidates
	/// (`peer_cands`): the only extras a same-LAN punch can use anyway. A second office or
	/// lab subnet is never told to a stranger.
	pub(super) fn answer_blob(&self, hs: &LocalHs, peer_cands: &[SocketAddr]) -> Vec<u8> {
		let lans = answer_lans(self.lan_candidates(), &local_lan_ifaces(), peer_cands);
		handshake_blob(self.identity.public_bytes(), hs, &lans)
	}

	pub fn public_key(&self) -> [u8; 32] {
		self.identity.public_bytes()
	}

	/// Our relay-assigned id, once registered.
	pub async fn self_id(&self) -> Option<DeviceId> {
		self.inner.lock().await.self_id
	}

	/// A handle to the id-rotation signal. Its `.notified()` resolves the next
	/// time our relay-assigned id ROTATES after the initial `register()` — i.e. a
	/// `NotRegistered` re-register got a brand-new id (a relay restart that lost
	/// `by_pubkey`). Await it in a loop and read [`self_id`] to re-advertise the
	/// fresh id to the UI / LAN beacon, otherwise both keep broadcasting the
	/// now-unreachable old id. Cloning the `Arc` lets a watcher await without
	/// pinning the `Node` alive across the await.
	pub fn id_changed_handle(&self) -> Arc<Notify> {
		self.id_changed.clone()
	}

	/// A handle to the post-registration version-error signal. Its `.notified()`
	/// resolves when the relay sends an `IncompatibleVersion` error to an already-
	/// registered node (relay redeployed with a newer protocol version). The node
	/// is stranded at this point — heartbeats will keep bouncing — so the app
	/// should surface an "update required" error and go offline. Cloning the `Arc`
	/// lets the watcher await without pinning the `Node` alive.
	pub fn version_error_handle(&self) -> Arc<Notify> {
		self.version_error.clone()
	}

	/// The registration message, optionally carrying an [`AuthProof`] answer to a relay's
	/// `AuthRequired` challenge (v4). `auth` is `None` on the first attempt and on open relays.
	pub(super) fn register_msg_with(&self, auth: Option<pulsar_proto::AuthProof>) -> ClientMsg {
		ClientMsg::Register {
			version: PROTOCOL_VERSION,
			pubkey: self.identity.public_bytes(),
			name: Some(self.name.clone()),
			auth,
		}
	}

	/// A `Register` datagram: the message plus a [`pulsar_proto::RegisterExt`] that tells the
	/// relay we can prove possession of our key (and carries the proof once it asked). A
	/// relay that predates the extension ignores the trailing bytes.
	pub(super) fn register_bytes(&self, auth: Option<pulsar_proto::AuthProof>) -> Vec<u8> {
		*self.last_auth.lock().unwrap() = auth.clone();
		let ext = pulsar_proto::RegisterExt {
			pop: self.pop.lock().unwrap().clone(),
		};
		pulsar_proto::encode_register(&self.register_msg_with(auth), &ext)
	}

	/// Answer a relay's `PopChallenge` (at most 4 per 10 s): store the proof and re-send the
	/// interrupted `Register` with it.
	pub(super) async fn answer_pop_challenge(&self, nonce: [u8; 16], relay_pk: [u8; 32]) {
		{
			let mut a = self.pop_answers.lock().unwrap();
			if a.0.elapsed() > Duration::from_secs(10) {
				*a = (std::time::Instant::now(), 0);
			}
			if a.1 >= 4 {
				tracing::warn!("relay keeps re-challenging our key proof — not answering");
				return;
			}
			a.1 += 1;
		}
		let Some(proof) = self.identity.pop_proof(nonce, relay_pk) else {
			tracing::warn!("relay sent an unusable key-proof challenge — ignored");
			return;
		};
		*self.pop.lock().unwrap() = Some(proof);
		let auth = self.last_auth.lock().unwrap().clone();
		let _ = self
			.sock
			.send_to(&self.register_bytes(auth), self.relay)
			.await;
	}

	/// Build the [`AuthProof`] for a challenge `nonce` from our stored credentials. Returns
	/// `None` for a factor we don't have — the caller then reports `RelayAuthRequired`.
	pub(super) fn build_auth_proof(&self, nonce: [u8; 16]) -> pulsar_proto::AuthProof {
		let creds = self.relay_creds.lock().unwrap();
		pulsar_proto::AuthProof {
			nonce,
			password: creds
				.password
				.as_deref()
				.map(|pw| pulsar_proto::password_proof(&nonce, pw)),
			totp: creds.totp.clone(),
			key: creds.key.clone(),
		}
	}

	/// Register with the relay and obtain a [`DeviceId`]. Errors if the relay is
	/// unreachable (e.g. taken down) — without it there is no ID.
	pub async fn register(self: &Arc<Self>) -> Result<DeviceId, ConnError> {
		// The first attempt carries no auth proof. On an OPEN relay the relay replies
		// `Registered` and we're done in one round trip. On a relay with an auth policy it
		// replies `AuthRequired` with a challenge nonce; we build a proof from our stored
		// credentials and send a second Register. The loop caps the rounds so a
		// misbehaving/looping relay can't spin us forever (one initial + a few re-tries
		// covers: challenge → proof, and a stale-nonce re-challenge).
		// Open with the stored access key when we have one: an authenticated relay accepts
		// it outright, so a returning device never sees a prompt. Without a key the first
		// Register carries no auth and the relay challenges as usual.
		self.start_port_mapping().await;
		// A refusal of an earlier attempt must not answer this one.
		self.inner.lock().await.register_error = None;
		let mut proof: Option<pulsar_proto::AuthProof> = self.key_only_proof();
		let mut attempts = 0;
		{
			// A late answer to an earlier call (a repeated `Register` gets one each) says
			// nothing about this one.
			let mut g = self.inner.lock().await;
			g.auth_required = None;
			g.register_error = None;
		}
		let id = loop {
			attempts += 1;
			self.sock
				.send_to(&self.register_bytes(proof.clone()), self.relay)
				.await?;
			// Wait for a DEFINITIVE registration outcome, tolerating spurious wakeups. The
			// relay's `Registered`/`Error` handlers double-notify (`notify_waiters` +
			// `notify_one`) so a signal is never lost, which can leave a stale permit that
			// wakes the next `notified()` early — before the reply to THIS Register has
			// arrived. Re-wait on any wake that finds no outcome set, bounded by the overall
			// deadline, so a stale permit can't be misread as a `RelayTimeout`.
			let deadline = tokio::time::Instant::now() + REGISTER_TIMEOUT;
			let mut again = Backoff::new(RELAY_RETRY, REGISTER_TIMEOUT);
			loop {
				let g = self.inner.lock().await;
				if g.self_id.is_some() || g.auth_required.is_some() || g.register_error.is_some() {
					break;
				}
				drop(g);
				let until = again.due().unwrap_or(deadline);
				if timeout_at(until, self.registered.notified()).await.is_err() {
					if again.due().is_none() {
						return Err(ConnError::RelayTimeout);
					}
					// No answer: the `Register` or the reply may be lost. A relay takes a second
					// one as a refresh (same ID, new token; the last `Registered` wins, and a
					// token gone stale is renewed by the first heartbeat).
					again.sent();
					let _ = self
						.sock
						.send_to(&self.register_bytes(proof.clone()), self.relay)
						.await;
				}
			}

			let mut g = self.inner.lock().await;
			if let Some(id) = g.self_id {
				break id;
			}
			// No id yet: either an auth challenge, an auth failure, or a fatal refusal.
			if let Some((need_pw, need_totp, nonce)) = g.auth_required.take() {
				// Do we hold every factor the relay asked for? If not, surface exactly the
				// MISSING factors so the app prompts for just those and retries.
				let creds = self.relay_creds.lock().unwrap();
				let have_pw = creds.password.is_some();
				let have_totp = creds.totp.is_some();
				drop(creds);
				let missing_pw = need_pw && !have_pw;
				let missing_totp = need_totp && !have_totp;
				if missing_pw || missing_totp {
					return Err(ConnError::RelayAuthRequired {
						password: missing_pw,
						totp: missing_totp,
					});
				}
				if attempts >= 4 {
					// We keep getting re-challenged despite supplying credentials (clock skew
					// on the nonce window, or a wrong-but-present credential the relay treats
					// as a stale nonce). Give up rather than loop.
					return Err(ConnError::RelayAuthFailed);
				}
				proof = Some(self.build_auth_proof(nonce));
				g.register_error = None;
				drop(g);
				continue;
			}
			// A recorded error refusal (no challenge). Map it to a specific ConnError.
			return Err(match g.register_error {
				Some(ErrCode::BadAuth) if g.register_throttled => ConnError::RelayAuthThrottled,
				Some(ErrCode::BadAuth) => ConnError::RelayAuthFailed,
				Some(ErrCode::RelayFull) => ConnError::RelayFull,
				// The relay sends `ErrCode::Protocol` (not `IncompatibleVersion`) for a
				// version mismatch so pre-`IncompatibleVersion` builds can decode it. Both
				// mean "update required" during initial registration.
				Some(ErrCode::IncompatibleVersion) | Some(ErrCode::Protocol) => {
					ConnError::IncompatibleVersion
				}
				_ => ConnError::RelayTimeout,
			});
		};
		// Keep the registration alive: the relay drops devices that go silent for
		// `DEVICE_TTL`, after which `connect()` would fail with `BadToken`.
		tokio::spawn(heartbeat_loop(Arc::downgrade(self)));
		Ok(id)
	}

	/// Connect to a peer by id, following the configured [`NetworkMode`].
	pub async fn connect(self: &Arc<Self>, target: DeviceId) -> Result<Session, ConnError> {
		self.connect_pinned(target, None).await
	}

	/// Like [`Self::connect`] but with an optional **expected peer public key** to
	/// pin the relay-path identity. The relay maps pubkey → id but never proves to
	/// the requester WHICH pubkey owns the target id — it only enforces `target ==
	/// id` before emitting `PeerFound`. So a malicious/compromised relay (the
	/// stated self-hostable, ciphertext-only threat model) or an attacker that won
	/// the pubkey→id registration race after a TTL eviction could answer in the
	/// target's place with its OWN key. When `expected` is `Some(pk)` (e.g. the
	/// caller pinned the key on a prior connect — TOFU), the `PeerFound` handler
	/// drops any answer carrying a different key, mirroring the direct-path
	/// `connect_direct(_, Some(pk))` pin. `None` keeps the original TOFU-first
	/// behavior. Read [`Session::peer_pubkey`] after connecting to record the pin.
	pub async fn connect_pinned(
		self: &Arc<Self>,
		target: DeviceId,
		expected: Option<PublicKey>,
	) -> Result<Session, ConnError> {
		let (id, token) = {
			let g = self.inner.lock().await;
			(
				g.self_id.ok_or(ConnError::NotRegistered)?,
				g.token.ok_or(ConnError::NotRegistered)?,
			)
		};
		let session: SessionId = new_session_id();

		// Register a waiter, then ask the relay to rendezvous.
		let pf = Arc::new(Notify::new());
		// When we have a pinned key, arm an identity-mismatch flag so we can
		// distinguish a legitimate-but-changed identity from a plain offline host.
		let im: Option<Arc<std::sync::atomic::AtomicBool>> =
			expected.map(|_| Arc::new(std::sync::atomic::AtomicBool::new(false)));
		// Mint our per-session salt and remember it: we send it now in `hello`, but
		// derive the key later (in the `PeerFound` handler) once we have the peer's.
		let our_hs = LocalHs::new();
		{
			let mut g = self.inner.lock().await;
			g.peer_found.insert(session, pf.clone());
			g.pending_salt.insert(session, our_hs.clone());
			// Pin the expected identity for this id (TOFU / known-host): the
			// `PeerFound` handler drops an answer carrying any other key so the relay
			// can't substitute a different peer behind the requested id. Absent ⇒
			// the original accept-any (TOFU-first) behavior.
			if let Some(pk) = expected {
				g.expected_pubkey.insert(session, pk);
			}
			if let Some(flag) = &im {
				g.identity_mismatch.insert(session, flag.clone());
			}
		}
		// Handshake blob: static pubkey(32) || fresh session salt(32) || optional
		// LAN candidate (same-NAT peers punch our PRIVATE addr too — see
		// `parse_lan_candidates`).
		let hello = self.handshake_blob(&our_hs);
		let request = |token| {
			encode(&ClientMsg::Connect {
				id,
				token,
				target,
				session,
				hello: hello.clone(),
			})
		};
		self.sock.send_to(&request(token), self.relay).await?;
		// Four datagrams make a rendezvous (`Connect`, `Incoming`, `Accept`, `PeerFound`) and any
		// of them can be lost, so ask again until the answer is in. The relay refreshes the
		// session record, and the target answers a known session with the same `Accept`.
		let deadline = tokio::time::Instant::now() + RENDEZVOUS_TIMEOUT;
		let mut again = Backoff::new(RELAY_RETRY, RENDEZVOUS_TIMEOUT);
		let mut sent = token;
		let rv = loop {
			let renewed = tokio::select! {
				biased;
				rv = timeout_at(again.due().unwrap_or(deadline), pf.notified()) => {
					if rv.is_ok() || again.due().is_none() {
						break rv;
					}
					again.sent();
					false
				}
				_ = self.registered.notified() => true,
			};
			// A late copy of our `Register` makes the relay renew the token, and it refuses the
			// one we sent until then: ask again as soon as the new one is here.
			let token = self.inner.lock().await.token.unwrap_or(sent);
			if renewed && token == sent {
				continue;
			}
			sent = token;
			let _ = self.sock.send_to(&request(token), self.relay).await;
		};
		// The waiter is only needed during rendezvous — remove it on every path so the
		// `peer_found` map doesn't grow one stale `Arc<Notify>` per connect, forever.
		{
			let mut g = self.inner.lock().await;
			g.peer_found.remove(&session);
			g.identity_mismatch.remove(&session);
			// On failure the key is never derived, so drop the stashed salt too —
			// and a PeerFound landing between the timeout and this cleanup may
			// already have inserted the session AND its rate cap (the handler
			// inserts both together); no Session is built to consume the cap, so
			// remove it here too or it leaks one u32 per racy failed connect.
			if rv.is_err() {
				g.pending_salt.remove(&session);
				g.expected_pubkey.remove(&session);
				g.pending_rate_cap.remove(&session);
				g.sessions.remove(&session);
			}
		}
		if rv.is_err() {
			// Was the timeout caused by a pinned-key mismatch? The handler sets the
			// `im` flag before dropping the answer, so if the flag is set the peer DID
			// answer but with a different key (legitimate identity rotation or re-mint)
			// — a recoverable `IdentityChanged`, not a plain "target offline".
			let mismatched = im
				.as_ref()
				.map(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
				.unwrap_or(false);
			return Err(if mismatched {
				ConnError::IdentityChanged(target)
			} else {
				ConnError::TargetUnreachable(target)
			});
		}

		// Decide the transport. On failure (P2pOnly punch miss) no `Session` is
		// ever built, so its Drop-based cleanup never runs — remove the state
		// here or one SessionState leaks per failed connect.
		let transport = match self.establish_transport(session).await {
			Ok(t) => t,
			Err(e) => {
				// Rendezvous succeeded here, so PeerFound deterministically stashed the
				// per-session rate cap alongside the session; the success-path consumer
				// below never runs on this error, so drop both or the cap leaks one u32
				// per failed connect (e.g. a P2pOnly punch miss).
				let mut g = self.inner.lock().await;
				g.sessions.remove(&session);
				g.pending_rate_cap.remove(&session);
				return Err(e);
			}
		};

		// `Auto`: a proven direct path isn't necessarily the faster one — compare it with
		// the relay and keep whichever answers clearly quicker (path.rs).
		let transport = if self.mode == NetworkMode::Auto {
			self.pick_faster_path(session).await
		} else {
			transport
		};

		// Wire up an inbound data channel for the caller.
		let (data_tx, data_rx) = mpsc::unbounded_channel();
		let (transport, rate_cap_kbps) = {
			let mut g = self.inner.lock().await;
			// The relay's per-session cap stashed by the PeerFound handler (0 if none/direct).
			let cap = g.pending_rate_cap.remove(&session).unwrap_or(0);
			let transport = match g.sessions.get_mut(&session) {
				Some(s) => {
					// The punch handlers may have proven the direct path while
					// our PunchAck waiter timed out — never downgrade such a
					// session to the relay (data would ride the relay while
					// `live_transport()` reports Direct).
					s.transport = if s.direct_ok && !s.relay_preferred {
						Transport::Direct
					} else {
						transport
					};
					s.data_tx = Some(data_tx);
					s.transport
				}
				None => transport,
			};
			(transport, cap)
		};
		let s = Session {
			id: session,
			peer: target,
			transport,
			node: self.clone(),
			data_rx,
			rate_cap_kbps,
			pake_client: None,
			resend: Default::default(),
		};
		// On failure the dropped `Session` cleans the state up.
		self.pq_client(session).await?;
		Ok(s)
	}

	/// Connect directly to a known peer address WITHOUT a relay (typed IP path).
	///
	/// `peer_pubkey` is `Some(pk)` when we already learned it from the LAN beacon,
	/// `None` learns it in-band. **Either way** we announce our key + fresh salt in a
	/// `Hello` and await the peer's `HelloAck` (which carries the peer's salt — both
	/// salts are needed to bind the per-session key), then derive as the initiator.
	/// Returns the same [`Session`] as [`connect`], so OTP auth + serve are identical.
	pub async fn connect_direct(
		self: &Arc<Self>,
		peer_addr: SocketAddr,
		peer_pubkey: Option<PublicKey>,
	) -> Result<Session, ConnError> {
		let session: SessionId = new_session_id();
		let (data_tx, data_rx) = mpsc::unbounded_channel();
		// Mint our salt and stash it; the `HelloAck` handler derives the key using it
		// plus the peer's salt from the ack.
		let our_hs = LocalHs::new();
		// `Hello2` carries the ephemeral key (forward secrecy) + caps; the legacy
		// `Hello` is for old responders, which can't decode `Hello2`.
		let hello2 = encode(&PeerMsg::Hello2 {
			session,
			pubkey: self.identity.public_bytes(),
			salt: our_hs.salt,
			eph: our_hs.eph_public(),
			caps: OUR_CAPS,
		});
		let hello = encode(&PeerMsg::Hello {
			session,
			pubkey: self.identity.public_bytes(),
			salt: our_hs.salt,
		});

		// Announce ours, await the peer's HelloAck (carrying their pubkey + salt).
		let hp = Arc::new(Notify::new());
		// When we have a pinned key, arm an identity-mismatch flag so we can
		// distinguish a legitimate-but-changed identity from a plain P2P failure
		// (mirrors the same plumbing in connect_pinned for the relay path).
		let im: Option<Arc<std::sync::atomic::AtomicBool>> =
			peer_pubkey.map(|_| Arc::new(std::sync::atomic::AtomicBool::new(false)));
		{
			let mut g = self.inner.lock().await;
			g.hello_done.insert(session, hp.clone());
			g.pending_salt.insert(session, our_hs.clone());
			// When the caller already knows the peer's key, pin it: the `HelloAck`
			// handler drops an ack carrying any other key, so an attacker that answers
			// the Hello in the peer's place can't terminate the E2E with its own key
			// (silent MITM of the direct path). Absent ⇒ in-band/TOFU as before.
			if let Some(pk) = peer_pubkey {
				g.expected_pubkey.insert(session, pk);
			}
			if let Some(flag) = &im {
				g.identity_mismatch.insert(session, flag.clone());
			}
		}
		// The caller may race this whole future against its own (shorter) timeout
		// — the LAN fast path uses 1.5 s vs our 3 s — so if we're DROPPED at an
		// await point below, this guard sweeps the entries just inserted (plus
		// any half-built session) instead of leaking them per cancelled attempt.
		let mut guard = DirectGuard {
			node: self.clone(),
			session,
			armed: true,
		};
		for i in 0..PUNCH_ATTEMPTS {
			let _ = self.sock.send_to(&hello2, peer_addr).await;
			// Hold the legacy Hello back a couple of rounds so a new responder normally
			// sees `Hello2` first (whichever arrives first fixes the session's key).
			if i >= 2 {
				let _ = self.sock.send_to(&hello, peer_addr).await;
			}
			tokio::time::sleep(Duration::from_millis(40)).await;
		}
		let hr = timeout(RENDEZVOUS_TIMEOUT, hp.notified()).await;
		if hr.is_err() {
			// Remove the waiter + stashed salt on the timeout path too so neither
			// map leaks one stale entry per failed direct connect — and a session
			// a late HelloAck may have inserted; nothing will ever use it.
			let mut g = self.inner.lock().await;
			g.hello_done.remove(&session);
			g.pending_salt.remove(&session);
			g.expected_pubkey.remove(&session);
			g.identity_mismatch.remove(&session);
			g.sessions.remove(&session);
			guard.armed = false;
			// Was the timeout caused by a pinned-key mismatch? The HelloAck handler
			// sets the `im` flag before dropping the ack, so if the flag is set the
			// peer DID answer but with a different key (legitimate identity rotation)
			// — return `IdentityChanged` so the caller can surface the actionable
			// "identity changed — forget and retry?" prompt instead of the generic
			// `P2pFailed`. Mirrors the same check in `connect_pinned`.
			let mismatched = im
				.as_ref()
				.map(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
				.unwrap_or(false);
			return Err(if mismatched {
				ConnError::IdentityChanged(DeviceId(0))
			} else {
				ConnError::P2pFailed
			});
		}
		{
			let mut g = self.inner.lock().await;
			g.hello_done.remove(&session);
			// The handshake succeeded — the mismatch flag is no longer needed.
			g.identity_mismatch.remove(&session);
			match g.sessions.get_mut(&session) {
				Some(s) => s.data_tx = Some(data_tx),
				None => return Err(ConnError::P2pFailed), // guard sweeps the salt
			}
		}

		// Hole-punch the direct path; no relay fallback (there is no relay here).
		self.establish_transport_direct(session, peer_addr).await;
		// From here the returned `Session`'s Drop owns the state cleanup.
		guard.armed = false;
		let s = Session {
			id: session,
			peer: DeviceId(0), // no relay id on a direct connect; UI shows the addr
			transport: Transport::Direct,
			node: self.clone(),
			data_rx,
			rate_cap_kbps: 0, // direct/typed-IP path: no relay, no cap
			pake_client: None,
			resend: Default::default(),
		};
		self.pq_client(session).await?;
		Ok(s)
	}

	/// The client side of the post-quantum upgrade (`crate::pq`), run before `connect*`
	/// returns, so nothing (password, PAKE, media) is ever sent under the classical key
	/// alone. Skipped for a peer that doesn't advertise [`CAP_PQ`] (an older Pulsar: the
	/// apps warn about it, see `Session::is_pq`). Each step is repeated until answered:
	/// session payloads are plain datagrams.
	async fn pq_client(self: &Arc<Self>, session: SessionId) -> Result<(), ConnError> {
		use crate::pq::{chunks, ClientPq, KIND_ANSWER, KIND_DONE, KIND_FINISH, KIND_OFFER};
		const STEP: Duration = Duration::from_millis(400);
		const LIMIT: Duration = Duration::from_secs(8);
		let (tx, mut rx) = mpsc::unbounded_channel();
		let binding = {
			let mut g = self.inner.lock().await;
			let s = g.sessions.get_mut(&session).ok_or(ConnError::P2pFailed)?;
			if s.peer_caps & CAP_PQ == 0 {
				return Ok(());
			}
			s.pq.client_tx = Some(tx);
			s.crypto.binding()
		};
		// Send `msg` until `want` arrives (or the limit passes).
		async fn exchange(
			node: &Arc<Node>,
			session: SessionId,
			msg: &[Vec<u8>],
			want: u8,
			rx: &mut mpsc::UnboundedReceiver<(u8, Vec<u8>)>,
		) -> Result<Vec<u8>, ConnError> {
			let deadline = tokio::time::Instant::now() + LIMIT;
			while tokio::time::Instant::now() < deadline {
				for c in msg {
					super::session::send_payload(node, session, c).await?;
				}
				let until = (tokio::time::Instant::now() + STEP).min(deadline);
				while let Ok(Some((kind, m))) = tokio::time::timeout_at(until, rx.recv()).await {
					if kind == want {
						return Ok(m);
					}
				}
			}
			Err(ConnError::PqFailed)
		}
		let c = ClientPq::new();
		let answer = exchange(self, session, &chunks(KIND_OFFER, &c.offer()), KIND_ANSWER, &mut rx).await?;
		let (shared, transcript, host_key, finish) =
			c.on_answer(&binding, &answer, self.identity.pq()).map_err(|e| {
				tracing::warn!(?e, "pq: host answer refused");
				ConnError::PqFailed
			})?;
		{
			// Switch to the hybrid key; FINISH below is the first thing sealed with it.
			let mut g = self.inner.lock().await;
			let s = g.sessions.get_mut(&session).ok_or(ConnError::P2pFailed)?;
			s.crypto = s.crypto.upgrade_pq(&shared, &transcript);
			s.pq.peer_key = host_key;
		}
		exchange(self, session, &chunks(KIND_FINISH, &finish), KIND_DONE, &mut rx).await?;
		let mut g = self.inner.lock().await;
		let s = g.sessions.get_mut(&session).ok_or(ConnError::P2pFailed)?;
		s.pq.done = true;
		s.pq.client_tx = None;
		tracing::info!(host_signed = host_key.is_some(), "pq: session upgraded (ML-KEM-1024 + ML-DSA-87)");
		Ok(())
	}

	/// Await the next inbound (accepted) connection.
	pub async fn next_incoming(&self) -> Option<Session> {
		self.incoming_rx.lock().await.recv().await
	}
}

/// Cancel-safety guard for [`Node::connect_direct`]: when the future is dropped
/// mid-flight (caller-side timeout), remove the session's waiter/salt entries —
/// and any half-built `SessionState` — that the in-line cleanup never reached.
/// Disarmed on every path that already cleaned up (or handed ownership to the
/// returned `Session`'s Drop).
struct DirectGuard {
	node: Arc<Node>,
	session: SessionId,
	armed: bool,
}

impl Drop for DirectGuard {
	fn drop(&mut self) {
		if !self.armed {
			return;
		}
		let node = self.node.clone();
		let session = self.session;
		// Same pattern as Session::drop — Drop can't await the inner lock.
		if let Ok(handle) = tokio::runtime::Handle::try_current() {
			handle.spawn(async move {
				let mut g = node.inner.lock().await;
				g.hello_done.remove(&session);
				g.pending_salt.remove(&session);
				g.expected_pubkey.remove(&session);
				g.identity_mismatch.remove(&session);
				g.punched.remove(&session);
				// Exhaustive sweep for symmetry with the relay-path cleanup (the direct
				// path never inserts a rate cap, so this is a defensive no-op today).
				g.pending_rate_cap.remove(&session);
				g.sessions.remove(&session);
			});
		}
	}
}

pub(super) async fn recv_loop(weak: Weak<Node>) {
	let (sock, shutdown) = match weak.upgrade() {
		Some(n) => (n.sock.clone(), n.shutdown.clone()),
		None => return,
	};
	let mut buf = vec![0u8; 65_536];
	loop {
		let recvd = tokio::select! {
			r = sock.recv_from(&mut buf) => r,
			// `Node::drop` signals here so this task releases its socket Arc
			// (and the bound port) immediately, not at the next stray datagram.
			_ = shutdown.notified() => return,
		};
		let (n, from) = match recvd {
			Ok(x) => x,
			// Windows: a prior send_to that drew an ICMP port-unreachable makes the
			// next recv_from return WSAECONNRESET (10054). It is spurious for a
			// connectionless UDP socket — the socket is still fine, so keep looping.
			Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
			// Other ICMP-mapped transients seen on some stacks.
			Err(e)
				if matches!(
					e.kind(),
					std::io::ErrorKind::ConnectionRefused
						| std::io::ErrorKind::HostUnreachable
						| std::io::ErrorKind::NetworkUnreachable
				) =>
			{
				continue
			}
			// Truly unexpected: yield briefly so a hypothetical persistent error
			// can't spin the loop at 100% CPU, then keep going.
			Err(e) => {
				tracing::warn!(?e, "recv_loop: unexpected socket error");
				tokio::time::sleep(std::time::Duration::from_millis(50)).await;
				continue;
			}
		};
		TRAFFIC_RX.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
		let Some(node) = weak.upgrade() else { break };
		if from == node.relay {
			RELAY_RX.fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
		}
		node.handle_datagram(&buf[..n], from).await;
	}
}

/// Periodically ping the relay so our registration isn't evicted. Exits when the
/// [`Node`] is dropped.
pub(super) async fn heartbeat_loop(weak: Weak<Node>) {
	let mut tick = tokio::time::interval(HEARTBEAT_INTERVAL);
	loop {
		tick.tick().await;
		let Some(node) = weak.upgrade() else { return };
		let creds = {
			let g = node.inner.lock().await;
			g.self_id.zip(g.token)
		};
		if let Some((id, token)) = creds {
			node.send_heartbeat(id, token).await;
		}
	}
}

impl Node {
	/// One heartbeat, timed for [`Node::relay_stats`].
	pub(super) async fn send_heartbeat(&self, id: pulsar_proto::DeviceId, token: pulsar_proto::Token) {
		let msg = encode(&ClientMsg::Heartbeat { id, token });
		if self.sock.send_to(&msg, self.relay).await.is_ok() {
			count_tx(msg.len(), true);
			let mut r = self.relay_rtt.lock().unwrap_or_else(|e| e.into_inner());
			let now = std::time::Instant::now();
			r.sent += 1;
			r.pending.push_back(now);
			while r.pending.len() > 16 {
				r.pending.pop_front();
			}
		}
	}

	/// A `HeartbeatAck` arrived: time the oldest heartbeat still in time.
	pub(super) fn on_heartbeat_ack(&self) {
		let mut r = self.relay_rtt.lock().unwrap_or_else(|e| e.into_inner());
		let now = std::time::Instant::now();
		while r.pending.front().is_some_and(|t| now.duration_since(*t) > RELAY_ACK_TIMEOUT) {
			r.pending.pop_front();
		}
		let Some(sent) = r.pending.pop_front() else { return };
		r.acked += 1;
		r.last_ack = Some(now);
		r.samples.push_back(now.duration_since(sent).as_secs_f32() * 1000.0);
		while r.samples.len() > RELAY_SAMPLES {
			r.samples.pop_front();
		}
	}

	/// Measure the relay now (an extra heartbeat; at most one a second) — for the app's live
	/// graph while it is on screen. No-op before registration.
	pub async fn probe_relay(&self) {
		{
			let mut r = self.relay_rtt.lock().unwrap_or_else(|e| e.into_inner());
			let now = std::time::Instant::now();
			if r.last_probe.is_some_and(|t| now.duration_since(t) < std::time::Duration::from_millis(900)) {
				return;
			}
			r.last_probe = Some(now);
		}
		let creds = {
			let g = self.inner.lock().await;
			g.self_id.zip(g.token)
		};
		if let Some((id, token)) = creds {
			self.send_heartbeat(id, token).await;
		}
	}

	/// The relay link's recent round trips and answer rate.
	pub fn relay_stats(&self) -> RelayStats {
		let r = self.relay_rtt.lock().unwrap_or_else(|e| e.into_inner());
		RelayStats {
			rtt_ms: r.samples.iter().copied().collect(),
			sent: r.sent,
			acked: r.acked,
			last_ack_ms: r.last_ack.map(|t| t.elapsed().as_millis() as u64),
		}
	}
}

/// The peer's LAN candidates worth punching: its primary (LAN-slot) candidate as before, plus
/// each EXTRA one that lies on a subnet of one of our own LAN interfaces (`local`: address +
/// netmask) — a private address off our subnets is not reachable directly, and punching it
/// could only hit an unrelated machine. Never one of our own addresses (a same-machine
/// bridge address both ends share).
pub(super) fn usable_peer_lans(cands: Vec<SocketAddr>, local: &[(std::net::Ipv4Addr, std::net::Ipv4Addr)]) -> Vec<SocketAddr> {
	let mut it = cands.into_iter();
	let mut out: Vec<SocketAddr> = it.next().into_iter().collect();
	for c in it {
		let SocketAddr::V4(c4) = c else { continue };
		let ip = u32::from(*c4.ip());
		let own = local.iter().any(|(a, _)| a == c4.ip());
		let on_subnet = local.iter().any(|(a, m)| {
			let m = u32::from(*m);
			m != 0 && (u32::from(*a) & m) == (ip & m)
		});
		if on_subnet && !own && !out.contains(&c) {
			out.push(c);
		}
	}
	out
}

/// The LAN candidates a responder offers (see [`Node::answer_blob`]): the first (default-route)
/// one always, each other one only when its own NIC's subnet (`local`: address, netmask) holds
/// one of the requester's candidates.
pub(super) fn answer_lans(
	ours: Vec<SocketAddr>,
	local: &[(std::net::Ipv4Addr, std::net::Ipv4Addr)],
	peer_cands: &[SocketAddr],
) -> Vec<SocketAddr> {
	let mut it = ours.into_iter();
	let mut out: Vec<SocketAddr> = it.next().into_iter().collect();
	for c in it {
		let SocketAddr::V4(c4) = c else { continue };
		let shared = local.iter().filter(|(a, _)| a == c4.ip()).any(|(a, m)| {
			let m = u32::from(*m);
			m != 0
				&& peer_cands.iter().any(|p| match p {
					SocketAddr::V4(p4) => (u32::from(*p4.ip()) & m) == (u32::from(*a) & m),
					SocketAddr::V6(_) => false,
				})
		});
		if shared {
			out.push(c);
		}
	}
	out
}

/// Our own LAN interfaces (address, netmask) for [`usable_peer_lans`]: private v4, not an
/// overlay VPN or virtual bridge.
pub(super) fn local_lan_ifaces() -> Vec<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
	if_addrs::get_if_addrs()
		.map(|ifs| {
			ifs.into_iter()
				.filter_map(|i| match i.addr {
					if_addrs::IfAddr::V4(a)
						if a.ip.is_private()
							&& !crate::netpath::is_overlay_iface_name(&i.name)
							&& !crate::netpath::is_virtual_iface_name(&i.name) =>
					{
						Some((a.ip, a.netmask))
					}
					_ => None,
				})
				.collect()
		})
		.unwrap_or_default()
}
