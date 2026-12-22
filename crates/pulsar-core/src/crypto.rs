//! End-to-end encryption for Pulsar sessions.
//!
//! Each device has a long-lived X25519 identity. To talk to a peer, both sides
//! perform an X25519 Diffie–Hellman and derive a shared ChaCha20-Poly1305 key
//! (the two public keys are sorted so both ends derive the *same* key). The
//! relay only ever forwards ciphertext, so it can't read traffic — the
//! "zero-knowledge" property from the design.
//!
//! **Per-session key binding.** The static X25519 DH alone is identical for every
//! session between the same two devices, so deriving the data key from it *only*
//! would make every session (reconnect / 2nd stream / connect-twice) reuse the
//! same key. Combined with `seq` restarting at 0 each session, that is catastrophic
//! ChaCha20 keystream reuse. To prevent it, each side mints a fresh random 32-byte
//! **session salt** at handshake time and exchanges it alongside its public key;
//! both salts plus the random per-connect `session_id` are folded into the key
//! derivation, so two sessions between the same identities derive *different* keys.
//!
//! **Forward secrecy (key v3).** When both peers advertise a fresh per-session
//! **ephemeral** X25519 key ([`LocalHs`] / [`PeerHs`]), the data key also folds in the
//! ephemeral–ephemeral DH. The ephemeral secrets live only in memory for the session,
//! so a later theft of a device's long-lived identity key can no longer decrypt
//! recorded traffic. The static DH stays in the mix, so the peer is still authenticated
//! by its identity key (TOFU pin). An old peer sends no ephemeral key → the v2 key.
//!
//! **Channel binding.** [`Session::binding`] is a secret value derived from the data
//! key: both ends of a genuine session get the same value, but a man-in-the-middle that
//! terminated the key exchange with each side holds two *different* sessions, so the
//! values differ. The PAKE session auth (`service::pake`) MACs over it, so a relayed
//! password exchange through a MITM fails.
//!
//! Nonces embed a direction byte so the two halves of a session never collide
//! even though both peers count their own sequence numbers from zero.

use std::sync::{Arc, Mutex};

use chacha20poly1305::aead::{Aead, AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use rand::rand_core::UnwrapErr;
use rand::rngs::SysRng;
use rand::Rng;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

/// A fresh, random per-session salt mixed into the data key so the same device
/// pair derives a different key every session. Generate one per handshake and
/// send it alongside the static public key.
pub fn random_salt() -> [u8; 32] {
	let mut salt = [0u8; 32];
	// The OS CSPRNG, panicking on failure (as rand 0.8's `OsRng` did).
	UnwrapErr(SysRng).fill_bytes(&mut salt);
	salt
}

/// Our side of a handshake: the fresh per-session salt plus a fresh ephemeral X25519
/// key (forward secrecy). Mint one per connect/accept and keep it until the key is
/// derived — a retransmitted hello/ack must re-send the SAME values.
#[derive(Clone)]
pub struct LocalHs {
	pub salt: [u8; 32],
	eph: StaticSecret,
	eph_public: [u8; 32],
}

impl LocalHs {
	pub fn new() -> Self {
		let eph = StaticSecret::random_from_rng(&mut UnwrapErr(SysRng));
		let eph_public = PublicKey::from(&eph).to_bytes();
		Self {
			salt: random_salt(),
			eph,
			eph_public,
		}
	}

	pub fn eph_public(&self) -> [u8; 32] {
		self.eph_public
	}
}

impl Default for LocalHs {
	fn default() -> Self {
		Self::new()
	}
}

/// The peer's side of a handshake: its salt and, for a forward-secret peer, its
/// ephemeral public key (`None` = old peer → v2 key without forward secrecy).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerHs {
	pub salt: [u8; 32],
	pub eph: Option<[u8; 32]>,
}

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
	#[error("decryption failed (bad key, nonce, or tampered ciphertext)")]
	Decrypt,
	#[error("replayed or out-of-window sequence number")]
	Replay,
}

/// Which side of the handshake we are. Determines the nonce direction so the two
/// data streams (initiator→responder and responder→initiator) never share a
/// (key, nonce) pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
	Initiator,
	Responder,
}

/// A device's long-lived X25519 identity.
#[derive(Clone)]
pub struct Identity {
	secret: StaticSecret,
	public: PublicKey,
	/// The ML-DSA-87 signing identity of the post-quantum upgrade ([`crate::pq`]); `None`
	/// for an identity rebuilt from raw bytes (no file to keep it in): its sessions are
	/// still post-quantum confidential, just not post-quantum authenticated.
	pq: Option<Arc<crate::pq::PqIdentity>>,
}

impl Identity {
	/// Generate a fresh random identity.
	pub fn generate() -> Self {
		let secret = StaticSecret::random_from_rng(&mut UnwrapErr(SysRng));
		let public = PublicKey::from(&secret);
		Self { secret, public, pq: Some(Arc::new(crate::pq::PqIdentity::generate())) }
	}

	/// The post-quantum signing identity, if this identity has one.
	pub fn pq(&self) -> Option<&crate::pq::PqIdentity> {
		self.pq.as_deref()
	}

	/// Attach a post-quantum signing identity (e.g. one kept in the app's own secret store).
	pub fn with_pq(mut self, pq: crate::pq::PqIdentity) -> Self {
		self.pq = Some(Arc::new(pq));
		self
	}

	/// Answer a relay's proof-of-possession challenge: `X25519(secret, relay_pk)` folded into
	/// [`pulsar_proto::pop_proof`]. `None` for a low-order `relay_pk` (an all-zero shared
	/// secret proves nothing, so a relay offering one is not answered).
	pub fn pop_proof(&self, nonce: [u8; 16], relay_pk: [u8; 32]) -> Option<pulsar_proto::PopProof> {
		let shared = self.secret.diffie_hellman(&PublicKey::from(relay_pk));
		if !shared.was_contributory() {
			return None;
		}
		Some(pulsar_proto::PopProof {
			nonce,
			mac: pulsar_proto::pop_proof(
				shared.as_bytes(),
				&nonce,
				&self.public.to_bytes(),
				&relay_pk,
			),
		})
	}

	/// Reconstruct from persisted secret bytes.
	pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
		let secret = StaticSecret::from(bytes);
		let public = PublicKey::from(&secret);
		Self { secret, public, pq: None }
	}

	/// Where [`load_or_create`](Self::load_or_create) keeps the ML-DSA seed: next to the
	/// X25519 secret (`identity.key` → `identity.key.mldsa`).
	pub fn pq_path(path: &std::path::Path) -> std::path::PathBuf {
		let mut p = path.as_os_str().to_owned();
		p.push(".mldsa");
		p.into()
	}

	/// Load a persisted identity from `path` (32 raw secret bytes), or generate +
	/// save a new one. This is what makes the device's relay-assigned ID **stable
	/// across restarts**: the same identity → the relay hands back the same id. The
	/// file lives in the per-user app dir, so different OS users (e.g. ASTER seats)
	/// keep separate, independent identities.
	pub fn load_or_create(path: impl AsRef<std::path::Path>) -> Self {
		let path = path.as_ref();
		let pq = crate::pq::PqIdentity::load_or_create(&Self::pq_path(path));
		crate::secret_file::tighten(path);
		if let Ok(bytes) = std::fs::read(path) {
			if let Ok(b) = <[u8; 32]>::try_from(bytes.as_slice()) {
				return Self::from_secret_bytes(b).with_pq(pq);
			}
		}
		let id = Self::from_secret_bytes(Self::generate().secret_bytes()).with_pq(pq);
		if let Some(parent) = path.parent() {
			let _ = std::fs::create_dir_all(parent);
		}
		// Best-effort persist, readable by the owner only (it's a secret key).
		let _ = crate::secret_file::write(path, &id.secret_bytes());
		id
	}

	pub fn secret_bytes(&self) -> [u8; 32] {
		self.secret.to_bytes()
	}

	pub fn public_bytes(&self) -> [u8; 32] {
		self.public.to_bytes()
	}

	/// Derive a symmetric [`Session`] with `peer_public`, bound to this specific
	/// connection by the per-connect `session_id` and the two fresh handshake salts
	/// (ours + the peer's). Both ends pass the same `session_id` and the same pair of
	/// salts (in either order — they're sorted internally), so they derive an
	/// identical key while two *different* sessions between the same identities get
	/// *different* keys.
	pub fn session(
		&self,
		peer_public: [u8; 32],
		role: Role,
		session_id: u64,
		our_salt: [u8; 32],
		peer_salt: [u8; 32],
	) -> Session {
		let peer = PublicKey::from(peer_public);
		let shared = self.secret.diffie_hellman(&peer);
		let key = derive_key(
			self.public.to_bytes(),
			peer_public,
			shared.as_bytes(),
			session_id,
			our_salt,
			peer_salt,
		);
		Session::from_key(key, role, false)
	}

	/// Like [`session`](Self::session) but from full handshake state: when the peer
	/// sent an ephemeral key the data key is the forward-secret v3 key (static DH +
	/// ephemeral DH); otherwise it is exactly the v2 key an old peer derives.
	pub fn session_hs(
		&self,
		peer_public: [u8; 32],
		role: Role,
		session_id: u64,
		ours: &LocalHs,
		peer: &PeerHs,
	) -> Session {
		let Some(peer_eph) = peer.eph else {
			return self.session(peer_public, role, session_id, ours.salt, peer.salt);
		};
		let shared = self.secret.diffie_hellman(&PublicKey::from(peer_public));
		let eph_shared = ours.eph.diffie_hellman(&PublicKey::from(peer_eph));
		let key = derive_key_v3(
			(self.public.to_bytes(), peer_public),
			shared.as_bytes(),
			(ours.eph_public, peer_eph),
			eph_shared.as_bytes(),
			session_id,
			(ours.salt, peer.salt),
		);
		Session::from_key(key, role, true)
	}
}

fn sorted(a: [u8; 32], b: [u8; 32]) -> ([u8; 32], [u8; 32]) {
	if a <= b {
		(a, b)
	} else {
		(b, a)
	}
}

/// v3 (forward-secret) data key. Every pair is sorted role-independently so both
/// ends derive the same key.
fn derive_key_v3(
	statics: ([u8; 32], [u8; 32]),
	static_shared: &[u8; 32],
	ephs: ([u8; 32], [u8; 32]),
	eph_shared: &[u8; 32],
	session_id: u64,
	salts: ([u8; 32], [u8; 32]),
) -> Key {
	let (lo, hi) = sorted(statics.0, statics.1);
	let (elo, ehi) = sorted(ephs.0, ephs.1);
	let (slo, shi) = sorted(salts.0, salts.1);
	let mut h = Sha256::new();
	h.update(b"pulsar-session-key-v3");
	h.update(lo);
	h.update(hi);
	h.update(static_shared);
	h.update(elo);
	h.update(ehi);
	h.update(eph_shared);
	h.update(slo);
	h.update(shi);
	h.update(session_id.to_be_bytes());
	let digest = h.finalize();
	Key::try_from(digest.as_slice()).expect("SHA-256 digest is 32 bytes")
}

fn derive_key(
	a: [u8; 32],
	b: [u8; 32],
	shared: &[u8; 32],
	session_id: u64,
	salt_a: [u8; 32],
	salt_b: [u8; 32],
) -> Key {
	// Order the two public keys so both peers derive an identical key.
	let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
	// Sort the salts the same role-independent way, so both ends agree on the key
	// without having to know who is initiator vs responder.
	let (lo_salt, hi_salt) = if salt_a <= salt_b {
		(salt_a, salt_b)
	} else {
		(salt_b, salt_a)
	};
	let mut h = Sha256::new();
	h.update(b"pulsar-session-key-v2");
	h.update(lo);
	h.update(hi);
	h.update(shared);
	h.update(lo_salt);
	h.update(hi_salt);
	h.update(session_id.to_be_bytes());
	let digest = h.finalize();
	Key::try_from(digest.as_slice()).expect("SHA-256 digest is 32 bytes")
}

/// RFC 6479-style sliding-window anti-replay over the per-direction receive
/// sequence numbers. UDP datagrams legitimately arrive out of order, so a strict
/// "reject seq <= last" check would wrongly drop reordered packets; instead we
/// track the highest accepted seq and a bitmap of the most recent [`WINDOW`] seqs.
struct ReplayWindow {
	/// Highest seq accepted so far (the right edge of the window). `None` until the
	/// first datagram is accepted.
	high: Option<u64>,
	/// Bitmap of seen seqs in `[high - (WINDOW-1) ..= high]`; offset 0 == `high`.
	/// Spread across [`WORDS`] u64 words (offset `o` → word `o / 64`, bit `o % 64`)
	/// so the window can exceed 64 bits.
	bitmap: [u64; WORDS],
}

/// Anti-replay window depth, in sequence numbers. Widened 64 → 1024 for the upcoming
/// jitter buffer: with deeper reordering/jitter a 64-deep window would reject
/// legitimately-late datagrams as "older than the window". 1024 → 8192 with file transfers
/// (`crate::transfer`): the media shares the sequence numbers of a copy that may send 40 000
/// packets a second, and a video packet 30 ms late must still be taken.
const WINDOW: u64 = 8192;
/// Number of u64 words backing the [`WINDOW`]-bit replay bitmap.
const WORDS: usize = (WINDOW / 64) as usize;

impl Default for ReplayWindow {
	fn default() -> Self {
		Self {
			high: None,
			bitmap: [0; WORDS],
		}
	}
}

impl ReplayWindow {
	/// Read the replay bit at `offset` (`offset == high - seq`).
	fn get_bit(&self, offset: u64) -> bool {
		let word = (offset / 64) as usize;
		let bit = offset % 64;
		self.bitmap[word] & (1u64 << bit) != 0
	}

	/// Set the replay bit at `offset`.
	fn set_bit(&mut self, offset: u64) {
		let word = (offset / 64) as usize;
		let bit = offset % 64;
		self.bitmap[word] |= 1u64 << bit;
	}

	/// Slide the window right by `shift` seqs: every recorded offset grows by `shift`
	/// (a multi-word left shift of the bignum bitmap). Bits pushed past the window
	/// edge are forgotten. Needed now that the bitmap spans more than one u64 word.
	fn shift(&mut self, shift: u64) {
		if shift >= WINDOW {
			self.bitmap = [0; WORDS];
			return;
		}
		let word_shift = (shift / 64) as usize;
		let bit_shift = shift % 64;
		if bit_shift == 0 {
			// Whole-word shift only — the carry path below does `>> (64 - bit_shift)`,
			// which would be a UB `>> 64` when bit_shift == 0, so handle it separately.
			for i in (0..WORDS).rev() {
				self.bitmap[i] = if i >= word_shift {
					self.bitmap[i - word_shift]
				} else {
					0
				};
			}
		} else {
			for i in (0..WORDS).rev() {
				let mut v = 0u64;
				if i >= word_shift {
					v = self.bitmap[i - word_shift] << bit_shift;
					if i > word_shift {
						v |= self.bitmap[i - word_shift - 1] >> (64 - bit_shift);
					}
				}
				self.bitmap[i] = v;
			}
		}
	}

	/// Check whether `seq` is acceptable, and if so record it. Returns `false` for a
	/// duplicate (already seen) or a seq older than the window (so the caller drops
	/// the datagram); returns `true` for a fresh seq (in-order, reordered-within-
	/// window, or ahead of the window), having recorded it.
	fn accept(&mut self, seq: u64) -> bool {
		match self.high {
			None => {
				// First datagram of this direction; it becomes the window's right edge.
				self.high = Some(seq);
				self.bitmap = [0; WORDS];
				self.set_bit(0); // offset 0 == high == seq
				true
			}
			Some(high) if seq > high => {
				// Ahead of the window: slide right by the gap, then mark the new edge.
				self.shift(seq - high);
				self.high = Some(seq);
				self.set_bit(0); // offset 0 == new high == seq
				true
			}
			Some(high) => {
				// seq <= high: within or behind the window.
				let offset = high - seq;
				if offset >= WINDOW {
					return false; // too old — outside the window
				}
				if self.get_bit(offset) {
					return false; // duplicate — already seen
				}
				self.set_bit(offset);
				true
			}
		}
	}
}

/// The cipher + replay-window state of a session, held behind one [`Arc`] (see
/// [`Session`]). The cipher is immutable — `seal`/`open` only need `&self` — so the
/// only interior mutability is the receive replay window, kept behind a small
/// `Mutex`. This lets the connection layer clone a cheap [`Session`] handle out from
/// under the node lock and run the per-packet AEAD AFTER releasing it, rather than
/// holding the global lock across a full encrypt/decrypt.
struct SessionCrypto {
	cipher: ChaCha20Poly1305,
	role: Role,
	/// Channel-binding value (see [`Session::binding`]).
	binding: [u8; 32],
	/// Derived with the ephemeral DH (v3 key)?
	forward_secret: bool,
	/// The data key itself, kept only to derive the post-quantum key from it
	/// ([`Session::upgrade_pq`]).
	key: [u8; 32],
	/// Upgraded with ML-KEM-1024 ([`crate::pq`])?
	pq: bool,
	/// Anti-replay state for the *receive* direction.
	recv_window: Mutex<ReplayWindow>,
}

/// A symmetric, authenticated session between two peers. Cheap to [`Clone`] — it is
/// an `Arc` handle to the shared [`SessionCrypto`] — so the send and receive paths
/// can each hold a clone and seal/open OFF the node lock.
#[derive(Clone)]
pub struct Session(Arc<SessionCrypto>);

impl Session {
	fn from_key(key: Key, role: Role, forward_secret: bool) -> Self {
		Self::from_key_pq(key, role, forward_secret, false)
	}

	fn from_key_pq(key: Key, role: Role, forward_secret: bool, pq: bool) -> Self {
		let mut h = Sha256::new();
		h.update(b"pulsar-channel-binding-v1");
		h.update(key.as_slice());
		let binding: [u8; 32] = h.finalize().into();
		// Wrap the cipher + replay window in one Arc so the connection layer can clone
		// a cheap `Session` handle out from under the node lock and run the per-packet
		// AEAD off-lock (the cipher is immutable; only the replay window needs a Mutex).
		Session(Arc::new(SessionCrypto {
			cipher: ChaCha20Poly1305::new(&key),
			role,
			binding,
			forward_secret,
			key: key.into(),
			pq,
			recv_window: Mutex::new(ReplayWindow::default()),
		}))
	}

	/// Secret channel-binding value: equal on both ends of a genuine session, different
	/// on the two legs of a man-in-the-middle. Never send it in the clear.
	pub fn binding(&self) -> [u8; 32] {
		self.0.binding
	}

	/// Whether the key includes the ephemeral DH (forward secrecy).
	pub fn is_forward_secret(&self) -> bool {
		self.0.forward_secret
	}

	/// Whether the key was upgraded with ML-KEM-1024 (post-quantum).
	pub fn is_pq(&self) -> bool {
		self.0.pq
	}

	/// The hybrid post-quantum session: a key derived from this (classical) key, the
	/// ML-KEM shared secret and the upgrade transcript. Same role, fresh replay window.
	pub fn upgrade_pq(&self, shared: &[u8; 32], transcript: &[u8; 32]) -> Session {
		let mut h = Sha256::new();
		h.update(b"pulsar-session-key-pq-v1");
		h.update(self.0.key);
		h.update(shared);
		h.update(transcript);
		let key: [u8; 32] = h.finalize().into();
		Session::from_key_pq(Key::from(key), self.0.role, self.0.forward_secret, true)
	}

	fn nonce(dir: u8, seq: u64) -> Nonce {
		let mut n = [0u8; 12];
		n[0] = dir;
		n[4..12].copy_from_slice(&seq.to_be_bytes());
		Nonce::from(n)
	}

	fn send_dir(&self) -> u8 {
		match self.0.role {
			Role::Initiator => 0,
			Role::Responder => 1,
		}
	}

	fn recv_dir(&self) -> u8 {
		1 - self.send_dir()
	}

	/// Encrypt + authenticate a payload for the given (per-direction) sequence number.
	pub fn seal(&self, seq: u64, plaintext: &[u8]) -> Vec<u8> {
		self.0
			.cipher
			.encrypt(&Self::nonce(self.send_dir(), seq), plaintext)
			.expect("ChaCha20-Poly1305 encryption never fails for valid inputs")
	}

	/// Decrypt + verify a payload received from the peer, enforcing sliding-window
	/// anti-replay on `seq`.
	///
	/// The transport is UDP and datagrams legitimately arrive **out of order**, so a
	/// strict monotonic check is wrong. We accept any seq that is fresh within an
	/// RFC 6479-style sliding window (in-order, reordered-within-window, or ahead of
	/// the window) and reject a duplicate or a seq older than the window with
	/// [`CryptoError::Replay`]. The window is advanced **only after** the ciphertext
	/// authenticates, so a forged/garbage seq can never poison it.
	///
	/// Takes `&self` (not `&mut self`): the cipher is immutable and the replay window
	/// is behind a `Mutex`, so a cheaply-cloned handle can `open` off the node lock.
	pub fn open(&self, seq: u64, ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
		let plain = self
			.0
			.cipher
			.decrypt(&Self::nonce(self.recv_dir(), seq), ciphertext)
			.map_err(|_| CryptoError::Decrypt)?;
		// Only the tiny window update is serialized — never the decrypt above.
		if !self.0.recv_window.lock().unwrap().accept(seq) {
			return Err(CryptoError::Replay);
		}
		Ok(plain)
	}

	/// Like [`open`](Self::open) but decrypts the ciphertext **in place** to avoid a
	/// second allocation on the hot receive path: `buf` arrives as `ciphertext||tag`
	/// and is truncated to the recovered plaintext on success. Same authenticate-then-
	/// advance-replay ordering (and same `&self` rationale) as [`open`](Self::open).
	pub fn open_in_place(&self, seq: u64, buf: &mut Vec<u8>) -> Result<(), CryptoError> {
		self.0
			.cipher
			.decrypt_in_place(&Self::nonce(self.recv_dir(), seq), b"", buf)
			.map_err(|_| CryptoError::Decrypt)?;
		if !self.0.recv_window.lock().unwrap().accept(seq) {
			return Err(CryptoError::Replay);
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A connected pair sharing one `session_id` + both salts, the way the real
	/// handshake wires them up (each side mints its own salt, exchanges it, then both
	/// fold the pair in — order-independent).
	fn pair() -> (Session, Session) {
		let a = Identity::generate();
		let b = Identity::generate();
		let session_id = 0x1234_5678_9abc_def0;
		let salt_a = random_salt();
		let salt_b = random_salt();
		let a_sess = a.session(
			b.public_bytes(),
			Role::Initiator,
			session_id,
			salt_a,
			salt_b,
		);
		let b_sess = b.session(
			a.public_bytes(),
			Role::Responder,
			session_id,
			salt_b,
			salt_a,
		);
		(a_sess, b_sess)
	}

	#[test]
	fn both_directions_round_trip() {
		let (a, b) = pair();
		// initiator -> responder
		let ct = a.seal(0, b"merhaba dunya");
		assert_eq!(b.open(0, &ct).unwrap(), b"merhaba dunya");
		// responder -> initiator
		let ct2 = b.seal(0, b"selam");
		assert_eq!(a.open(0, &ct2).unwrap(), b"selam");
	}

	#[test]
	fn sequence_numbers_are_independent_per_direction() {
		let (a, b) = pair();
		for seq in 0..32u64 {
			let msg = format!("frame {seq}");
			let ct = a.seal(seq, msg.as_bytes());
			assert_eq!(b.open(seq, &ct).unwrap(), msg.as_bytes());
		}
	}

	#[test]
	fn tampered_ciphertext_is_rejected() {
		let (a, b) = pair();
		let mut ct = a.seal(1, b"secret");
		ct[0] ^= 0xFF;
		assert!(b.open(1, &ct).is_err());
	}

	#[test]
	fn wrong_peer_cannot_decrypt() {
		let a = Identity::generate();
		let b = Identity::generate();
		let eve = Identity::generate();
		let session_id = 99;
		let salt_a = random_salt();
		let salt_eve = random_salt();
		let a_to_b = a.session(
			b.public_bytes(),
			Role::Initiator,
			session_id,
			salt_a,
			salt_eve,
		);
		let eve_as_b = eve.session(
			a.public_bytes(),
			Role::Responder,
			session_id,
			salt_eve,
			salt_a,
		);
		let ct = a_to_b.seal(0, b"top secret");
		assert!(eve_as_b.open(0, &ct).is_err());
	}

	#[test]
	fn two_sessions_same_pair_derive_different_keys() {
		// The confirmed bug: two sessions between the SAME identity pair must NOT
		// share a key, or reconnect/2nd-stream reuse the same (key, nonce) stream.
		let a = Identity::generate();
		let b = Identity::generate();

		// Session A: its own session_id + salts.
		let sid_a = 0xAAAA_AAAA_AAAA_AAAA;
		let (sa1, sa2) = (random_salt(), random_salt());
		let a_in_sa = a.session(b.public_bytes(), Role::Initiator, sid_a, sa1, sa2);

		// Session B: a different session_id + different salts (as a fresh handshake
		// would produce), responder side.
		let sid_b = 0xBBBB_BBBB_BBBB_BBBB;
		let (sb1, sb2) = (random_salt(), random_salt());
		let b_in_sb = b.session(a.public_bytes(), Role::Responder, sid_b, sb2, sb1);

		// A ciphertext sealed under session A must NOT open under session B.
		let ct = a_in_sa.seal(0, b"frame from session A");
		assert!(
			b_in_sb.open(0, &ct).is_err(),
			"distinct sessions reused the same key — keystream reuse bug is back"
		);

		// Sanity: differing only in session_id (same salts) still differs.
		let (s1, s2) = (random_salt(), random_salt());
		let a_x = a.session(b.public_bytes(), Role::Initiator, 1, s1, s2);
		let b_y = b.session(a.public_bytes(), Role::Responder, 2, s2, s1);
		let ct2 = a_x.seal(0, b"same salts, different session_id");
		assert!(b_y.open(0, &ct2).is_err());
	}

	#[test]
	fn anti_replay_rejects_dup_but_tolerates_reordering() {
		let (a, b) = pair();
		// Pre-seal a run of frames so we can feed them in any order.
		let ct: Vec<Vec<u8>> = (0..10u64)
			.map(|seq| a.seal(seq, format!("frame {seq}").as_bytes()))
			.collect();

		// Deliver out of order (reordered, NOT duplicated): 0, 3, 1, 2, 5, 4.
		// Every one of these must be ACCEPTED — dropping reordered UDP would break
		// the data path.
		for &seq in &[0u64, 3, 1, 2, 5, 4] {
			assert_eq!(
				b.open(seq, &ct[seq as usize]).unwrap(),
				format!("frame {seq}").as_bytes(),
				"reordered (non-duplicate) seq {seq} was wrongly dropped"
			);
		}

		// Replaying an already-delivered seq must be REJECTED.
		assert!(
			matches!(b.open(2, &ct[2]), Err(CryptoError::Replay)),
			"a duplicate seq must be rejected as a replay"
		);
		assert!(matches!(b.open(0, &ct[0]), Err(CryptoError::Replay)));

		// A brand-new higher seq still goes through.
		assert_eq!(
			b.open(9, &ct[9]).unwrap(),
			b"frame 9",
			"a fresh ahead-of-window seq must be accepted"
		);
		// …and replaying it is then rejected.
		assert!(matches!(b.open(9, &ct[9]), Err(CryptoError::Replay)));
	}

	#[test]
	fn anti_replay_drops_seq_older_than_window() {
		let (a, b) = pair();
		// Accept a high seq to advance the window far forward (past the whole window).
		let hi_seq = 2 * WINDOW;
		let hi = a.seal(hi_seq, b"far ahead");
		assert_eq!(b.open(hi_seq, &hi).unwrap(), b"far ahead");
		// A seq more than WINDOW behind the high-water mark is outside the window and
		// must be dropped (can't prove it isn't a replay).
		let old = a.seal(10, b"ancient");
		assert!(matches!(b.open(10, &old), Err(CryptoError::Replay)));
		// But a seq just inside the window is still accepted.
		let edge_seq = hi_seq - (WINDOW - 1);
		let edge = a.seal(edge_seq, b"window edge");
		assert_eq!(b.open(edge_seq, &edge).unwrap(), b"window edge");
	}

	#[test]
	fn open_in_place_round_trips_and_enforces_replay() {
		// `open_in_place` (B7 hot-path decrypt) must match `open`: decrypt the
		// ciphertext in place, then reject a replay of the same seq.
		let (a, b) = pair();
		let ct = a.seal(7, b"in-place payload");
		let mut buf = ct.clone();
		assert!(b.open_in_place(7, &mut buf).is_ok());
		assert_eq!(buf, b"in-place payload");
		// Replaying the same seq is rejected just like `open`.
		let mut again = ct;
		assert!(matches!(
			b.open_in_place(7, &mut again),
			Err(CryptoError::Replay)
		));
	}

	#[test]
	fn identity_is_recoverable_from_secret_bytes() {
		let id = Identity::generate();
		let restored = Identity::from_secret_bytes(id.secret_bytes());
		assert_eq!(id.public_bytes(), restored.public_bytes());
	}

	#[test]
	fn load_or_create_persists_then_reloads_same_identity() {
		let dir = std::env::temp_dir().join(format!("pulsar-id-test-{}", std::process::id()));
		let path = dir.join("identity.key");
		let _ = std::fs::remove_file(&path);
		// First call creates + saves; second call reloads the SAME identity (stable id).
		let first = Identity::load_or_create(&path);
		let second = Identity::load_or_create(&path);
		assert_eq!(first.public_bytes(), second.public_bytes());
		// A bad/short file falls back to a fresh identity rather than panicking.
		std::fs::write(&path, b"too short").unwrap();
		let _ = Identity::load_or_create(&path); // must not panic
		let _ = std::fs::remove_dir_all(&dir);
	}

	// ── Known-answer tests ────────────────────────────────────────────────────────
	// Pin the exact bytes of the X25519 / KDF / AEAD / identity-file path so a
	// dependency bump (x25519-dalek, chacha20poly1305, sha2, rand) can never silently
	// change the wire crypto: an upgraded peer must still interoperate with an old one
	// and an existing `identity.key` must load to the same identity. The expected
	// values were computed with x25519-dalek 2 / chacha20poly1305 0.10 / sha2 0.10 and
	// cross-checked against an independent implementation (Python `cryptography`).

	fn hex(bytes: &[u8]) -> String {
		bytes.iter().map(|b| format!("{b:02x}")).collect()
	}

	const KAT_SECRET_A: [u8; 32] = [0x11; 32];
	const KAT_SECRET_B: [u8; 32] = [0x22; 32];
	const KAT_SALT_A: [u8; 32] = [0xA5; 32];
	const KAT_SALT_B: [u8; 32] = [0x5A; 32];
	const KAT_SESSION_ID: u64 = 0x0123_4567_89ab_cdef;
	const KAT_PUB_A: &str = "7b4e909bbe7ffe44c465a220037d608ee35897d31ef972f07f74892cb0f73f13";
	const KAT_PUB_B: &str = "0faa684ed28867b97f4a6a2dee5df8ce974e76b7018e3f22a1c4cf2678570f20";
	const KAT_SHARED: &str = "9e004098efc091d4ec2663b4e9f5cfd4d7064571690b4bea97ab146ab9f35056";
	const KAT_KEY: &str = "5ddb0a32c36cc8f88b323eca098eb941ed2b10cdc16e6de26499be6d28e39b51";
	// `seal` of the fixed plaintext at the fixed seq, per direction (ciphertext || 16-byte tag).
	const KAT_CT_INIT: &str =
		"5fd20575a641b12ea8c640c3f665bc227a472267bdf9f48f07511119e74d66f39c1fe7239960341861cee0104f";
	const KAT_CT_RESP: &str =
		"a8d8625134c87361d4e1fbb73e28d00a6846c763cec28e3af999a949a5ce5af08b0baa1b247296951aaa04d568";

	#[test]
	fn kat_x25519_public_key() {
		let a = Identity::from_secret_bytes(KAT_SECRET_A);
		let b = Identity::from_secret_bytes(KAT_SECRET_B);
		assert_eq!(hex(&a.public_bytes()), KAT_PUB_A);
		assert_eq!(hex(&b.public_bytes()), KAT_PUB_B);
		// RFC 7748 §6.1 vector, independent of our fixed secrets.
		let alice = Identity::from_secret_bytes([
			0x77, 0x07, 0x6d, 0x0a, 0x73, 0x18, 0xa5, 0x7d, 0x3c, 0x16, 0xc1, 0x72, 0x51, 0xb2,
			0x66, 0x45, 0xdf, 0x4c, 0x2f, 0x87, 0xeb, 0xc0, 0x99, 0x2a, 0xb1, 0x77, 0xfb, 0xa5,
			0x1d, 0xb9, 0x2c, 0x2a,
		]);
		assert_eq!(
			hex(&alice.public_bytes()),
			"8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
		);
	}

	#[test]
	fn kat_x25519_shared_secret() {
		let a = Identity::from_secret_bytes(KAT_SECRET_A);
		let b = Identity::from_secret_bytes(KAT_SECRET_B);
		let ab = a.secret.diffie_hellman(&PublicKey::from(b.public_bytes()));
		let ba = b.secret.diffie_hellman(&PublicKey::from(a.public_bytes()));
		assert_eq!(ab.as_bytes(), ba.as_bytes());
		assert_eq!(hex(ab.as_bytes()), KAT_SHARED);
	}

	#[test]
	fn kat_session_key_derivation() {
		let a = Identity::from_secret_bytes(KAT_SECRET_A);
		let b = Identity::from_secret_bytes(KAT_SECRET_B);
		let shared = a.secret.diffie_hellman(&PublicKey::from(b.public_bytes()));
		let key = derive_key(
			a.public_bytes(),
			b.public_bytes(),
			shared.as_bytes(),
			KAT_SESSION_ID,
			KAT_SALT_A,
			KAT_SALT_B,
		);
		assert_eq!(hex(key.as_slice()), KAT_KEY);
		// Role-independent: the peer's view (args swapped) derives the same key.
		let key_b = derive_key(
			b.public_bytes(),
			a.public_bytes(),
			shared.as_bytes(),
			KAT_SESSION_ID,
			KAT_SALT_B,
			KAT_SALT_A,
		);
		assert_eq!(key, key_b);
	}

	#[test]
	fn kat_sha256() {
		// FIPS 180-2 "abc" vector — guards the sha2 bump independently of our KDF.
		assert_eq!(
			hex(Sha256::digest(b"abc").as_slice()),
			"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
		);
	}

	#[test]
	fn kat_seal_ciphertext() {
		let a = Identity::from_secret_bytes(KAT_SECRET_A);
		let b = Identity::from_secret_bytes(KAT_SECRET_B);
		let init = a.session(
			b.public_bytes(),
			Role::Initiator,
			KAT_SESSION_ID,
			KAT_SALT_A,
			KAT_SALT_B,
		);
		let resp = b.session(
			a.public_bytes(),
			Role::Responder,
			KAT_SESSION_ID,
			KAT_SALT_B,
			KAT_SALT_A,
		);
		// Nonce layout: [dir, 0, 0, 0, seq_be(8)].
		assert_eq!(
			hex(Session::nonce(1, 0x0102_0304_0506_0708).as_slice()),
			"010000000102030405060708"
		);
		let seq = 0x0000_0001_0000_002a;
		// Initiator → responder (direction byte 0).
		let ct_i = init.seal(seq, b"pulsar known-answer plaintext");
		assert_eq!(hex(&ct_i), KAT_CT_INIT);
		// Responder → initiator (direction byte 1): same key + seq, different nonce.
		let ct_r = resp.seal(seq, b"pulsar known-answer plaintext");
		assert_eq!(hex(&ct_r), KAT_CT_RESP);
		assert_eq!(
			resp.open(seq, &ct_i).unwrap(),
			b"pulsar known-answer plaintext"
		);
		assert_eq!(
			init.open(seq, &ct_r).unwrap(),
			b"pulsar known-answer plaintext"
		);
	}

	#[test]
	fn kat_identity_file_round_trip() {
		let dir = std::env::temp_dir().join(format!("pulsar-id-kat-{}", std::process::id()));
		let path = dir.join("identity.key");
		std::fs::create_dir_all(&dir).unwrap();
		// A pre-existing identity file (as an older build wrote it: 32 raw secret bytes).
		std::fs::write(&path, KAT_SECRET_A).unwrap();
		let id = Identity::load_or_create(&path);
		assert_eq!(id.secret_bytes(), KAT_SECRET_A);
		assert_eq!(hex(&id.public_bytes()), KAT_PUB_A);
		// Loading must not rewrite the file.
		assert_eq!(std::fs::read(&path).unwrap(), KAT_SECRET_A);
		// A freshly created file holds exactly the identity's secret bytes and reloads to it.
		std::fs::remove_file(&path).unwrap();
		let fresh = Identity::load_or_create(&path);
		assert_eq!(std::fs::read(&path).unwrap(), fresh.secret_bytes());
		assert_eq!(
			Identity::load_or_create(&path).public_bytes(),
			fresh.public_bytes()
		);
		let _ = std::fs::remove_dir_all(&dir);
	}

	fn fs_pair(sid: u64) -> (Identity, Identity, Session, Session, Session, Session) {
		let a = Identity::generate();
		let b = Identity::generate();
		let (ha, hb) = (LocalHs::new(), LocalHs::new());
		let pa = PeerHs {
			salt: ha.salt,
			eph: Some(ha.eph_public()),
		};
		let pb = PeerHs {
			salt: hb.salt,
			eph: Some(hb.eph_public()),
		};
		let a_s = a.session_hs(b.public_bytes(), Role::Initiator, sid, &ha, &pb);
		let b_s = b.session_hs(a.public_bytes(), Role::Responder, sid, &hb, &pa);
		// The same handshake without ephemerals (old peer) for comparison.
		let a_old = a.session(b.public_bytes(), Role::Initiator, sid, ha.salt, hb.salt);
		let b_old = b.session(a.public_bytes(), Role::Responder, sid, hb.salt, ha.salt);
		(a, b, a_s, b_s, a_old, b_old)
	}

	#[test]
	fn forward_secret_session_round_trips_and_binds() {
		let (_, _, a_s, b_s, _, _) = fs_pair(7);
		assert!(a_s.is_forward_secret() && b_s.is_forward_secret());
		let ct = a_s.seal(0, b"fs");
		assert_eq!(b_s.open(0, &ct).unwrap(), b"fs");
		assert_eq!(a_s.binding(), b_s.binding());
	}

	#[test]
	fn forward_secret_key_differs_from_static_only_key() {
		let (_, _, a_s, _, _, b_old) = fs_pair(7);
		let ct = a_s.seal(0, b"x");
		assert!(
			b_old.open(0, &ct).is_err(),
			"v3 key must not equal the v2 key"
		);
		assert_ne!(a_s.binding(), b_old.binding());
	}

	#[test]
	fn peer_without_ephemeral_gets_the_v2_key() {
		// A new node talking to an OLD peer (no eph) must derive exactly what the old
		// peer derives with `session`.
		let a = Identity::generate();
		let b = Identity::generate();
		let ha = LocalHs::new();
		let b_salt = random_salt();
		let a_s = a.session_hs(
			b.public_bytes(),
			Role::Initiator,
			3,
			&ha,
			&PeerHs {
				salt: b_salt,
				eph: None,
			},
		);
		let b_old = b.session(a.public_bytes(), Role::Responder, 3, b_salt, ha.salt);
		assert!(!a_s.is_forward_secret());
		let ct = a_s.seal(0, b"old");
		assert_eq!(b_old.open(0, &ct).unwrap(), b"old");
	}

	#[test]
	fn mitm_legs_have_different_bindings() {
		// A <-> M and M <-> B: M holds both keys, but each leg's binding differs, so a
		// password exchange relayed by M can't confirm on both legs.
		let a = Identity::generate();
		let b = Identity::generate();
		let m = Identity::generate();
		let (ha, hm1, hm2, hb) = (
			LocalHs::new(),
			LocalHs::new(),
			LocalHs::new(),
			LocalHs::new(),
		);
		let ph = |h: &LocalHs| PeerHs {
			salt: h.salt,
			eph: Some(h.eph_public()),
		};
		let a_leg = a.session_hs(m.public_bytes(), Role::Initiator, 9, &ha, &ph(&hm1));
		let b_leg = b.session_hs(m.public_bytes(), Role::Responder, 9, &hb, &ph(&hm2));
		assert_ne!(a_leg.binding(), b_leg.binding());
	}
}
