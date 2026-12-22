//! Shared per-session and per-node state used across the connection submodules.

use super::*;

pub(super) struct SessionState {
	pub(super) peer_addr: SocketAddr,
	/// The peer's same-LAN candidates from its handshake blob (see
	/// `parse_lan_candidates` / `usable_peer_lans`): punched ALONGSIDE the relay-observed
	/// public addr, so same-NAT peers converge on the true LAN path instead of the lossy
	/// router hairpin. Empty for old peers without a candidate / direct-IP sessions.
	pub(super) peer_lan: Vec<SocketAddr>,
	pub(super) crypto: Crypto,
	/// The peer's static X25519 public key that this session's key was derived
	/// against. Exposed via `Session::peer_pubkey` so the layer above can pin it
	/// to the requested id (TOFU) and detect a later key change for a known id —
	/// the relay-path identity assurance the relay itself can't provide.
	pub(super) peer_pubkey: PublicKey,
	pub(super) transport: Transport,
	pub(super) send_seq: u64,
	pub(super) direct_ok: bool,
	pub(super) data_tx: Option<mpsc::UnboundedSender<Vec<u8>>>,
	/// Our per-session handshake state (salt + ephemeral key). Kept so a
	/// `Hello`/`HelloAck` retransmit re-sends the *same* values (otherwise the peer
	/// would derive a mismatched key).
	pub(super) our_hs: LocalHs,
	/// The peer's advertised handshake capabilities (`pulsar_proto::CAP_*`); `0` for
	/// an old peer.
	pub(super) peer_caps: u8,
	/// `Auto` path choice ran for this session (see `path.rs`) — once per session.
	pub(super) path_checked: bool,
	/// The path choice found the relay clearly faster: keep sending through it even
	/// though the direct path works (punch retransmits must not flip it back).
	pub(super) relay_preferred: bool,
	/// The accepting (host) side of a relay rendezvous: it runs its own path choice as
	/// soon as the direct path is proven (the requester runs it inside `connect`).
	pub(super) measure_on_direct: bool,
	/// The path choice's best RTTs `(direct, relay)` in ms (see `Session::path_latency`).
	pub(super) path_ms: Option<(Option<f32>, Option<f32>)>,
	/// A relay rendezvous set this session up, so the relay can carry it when the direct path
	/// dies mid-session (path.rs watchdog). `false` for direct-IP sessions (no relay).
	pub(super) has_relay: bool,
	/// The relay drops everything of the session after so many bytes; 0 = it did not say.
	pub(super) relay_total: u64,
	/// Last receive per path (direct / relay), written lock-free by `deliver` (see path.rs).
	pub(super) stamps: Arc<super::path::LinkStamps>,
	/// The mid-session path watchdog's state (see path.rs).
	pub(super) watch: super::path::PathWatch,
	/// The post-quantum upgrade of this session (see `crate::pq`).
	pub(super) pq: PqState,
}

/// Per-session state of the post-quantum upgrade (`crate::pq`).
#[derive(Default)]
pub(super) struct PqState {
	/// The other key `deliver` tries when the current one fails: the host's pending hybrid
	/// key until the client's FINISH arrives under it (`promote_alt`).
	pub(super) alt: Option<Crypto>,
	/// `alt` is the pending hybrid key: the first packet it opens makes it current.
	pub(super) promote_alt: bool,
	pub(super) reasm: crate::pq::Reassembler,
	/// Host side: the answered offer (a repeated OFFER gets the same ANSWER).
	pub(super) host: Option<crate::pq::HostPq>,
	/// Client side: where `deliver` hands the host's ANSWER / DONE to `Node::pq_client`.
	pub(super) client_tx: Option<mpsc::UnboundedSender<(u8, Vec<u8>)>>,
	/// Hash of the peer's ML-DSA-87 key, once its signature verified (`crate::pq::key_hash`).
	pub(super) peer_key: Option<[u8; 32]>,
	/// The upgrade completed (client got DONE / host verified FINISH).
	pub(super) done: bool,
}

#[derive(Default)]
pub(super) struct Inner {
	pub(super) self_id: Option<DeviceId>,
	pub(super) token: Option<Token>,
	/// A relay [`RelayMsg::Error`] that arrived while we were still unregistered
	/// (no `self_id` yet) — e.g. `IncompatibleVersion`. `register()` wakes on the
	/// `registered` notify and reads this to fail with a specific [`ConnError`]
	/// instead of a generic `RelayTimeout`. Cleared on a successful `Registered`.
	pub(super) register_error: Option<ErrCode>,
	/// `register_error` is a `BadAuth` with [`TOO_MANY_ATTEMPTS`](super::handlers::TOO_MANY_ATTEMPTS).
	pub(super) register_throttled: bool,
	pub(super) sessions: HashMap<SessionId, SessionState>,
	/// In-flight direct-vs-relay latency probes (see `path.rs`).
	pub(super) probes: HashMap<SessionId, super::path::PathProbe>,
	pub(super) peer_found: HashMap<SessionId, Arc<Notify>>,
	pub(super) punched: HashMap<SessionId, Arc<Notify>>,
	/// Direct-IP connects waiting for the peer's `HelloAck` (in-band key exchange).
	pub(super) hello_done: HashMap<SessionId, Arc<Notify>>,
	/// Our outgoing handshake salt for sessions where we send our `hello`/`Hello`
	/// *before* we receive the peer's reply (and thus derive the key later): the
	/// relay-path requester (`connect` → `PeerFound`) and the direct-IP initiator
	/// (`connect_direct` → `HelloAck`). Removed once the key is derived.
	pub(super) pending_salt: HashMap<SessionId, LocalHs>,
	/// The relay's per-session forwarding rate cap (kbit/s, 0 = uncapped) parsed from a
	/// `PeerFound`, held until `connect` builds the [`Session`] and copies it in. Only set on
	/// the relay-fallback rendezvous path; consumed when the session is returned.
	pub(super) pending_rate_cap: HashMap<SessionId, u32>,
	/// The peer's EXPECTED X25519 public key for direct-IP connects where the caller
	/// already knows it (`connect_direct(_, Some(pk))`). The `HelloAck` handler rejects
	/// (drops) an ack whose `pubkey` doesn't match this, so a MITM that terminates the
	/// in-band key exchange with its own key can't silently substitute itself. Absent
	/// for the typed-IP-with-no-known-key path (in-band/TOFU). Removed once consumed.
	pub(super) expected_pubkey: HashMap<SessionId, PublicKey>,
	/// Set by the `PeerFound` / `HelloAck` handlers when the answering key differs from
	/// the pin stored in `expected_pubkey` (TOFU mismatch). `connect_pinned` reads this
	/// after its rendezvous timeout so it can return `IdentityChanged` instead of the
	/// generic `TargetUnreachable` when the peer DID answer but with a rotated key.
	pub(super) identity_mismatch: HashMap<SessionId, Arc<std::sync::atomic::AtomicBool>>,
	/// Set by the `AuthRequired` handler when the relay challenges our registration (v4):
	/// `(password_needed, totp_needed, challenge_nonce)`. `register()` reads it to build the
	/// proof (or to fail with `RelayAuthRequired` when we lack the credential), then clears it.
	pub(super) auth_required: Option<(bool, bool, [u8; 16])>,
	/// The relay's advertised E2E policy, learned from `Registered` (v4). Pulsar always
	/// encrypts, so this is a policy/UI signal, surfaced via `Node::relay_e2e_required`.
	pub(super) e2e_required: bool,
	/// An access key the relay issued on a successful registration (v5), for the app to
	/// persist. Surfaced via `Node::issued_relay_key`.
	pub(super) issued_key: Option<String>,
}
