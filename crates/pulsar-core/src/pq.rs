//! Post-quantum session upgrade: hybrid ML-KEM-1024 key exchange + ML-DSA-87 identity
//! signatures, run as the FIRST exchange inside an established (X25519) session.
//!
//! Why inside the session: the deployed relay caps handshake blobs at `MAX_DATAGRAM`, and
//! ML-KEM / ML-DSA material is ~10 KB. The classical handshake stays as it is; once its
//! session exists, the initiator (client) sends an ML-KEM-1024 encapsulation key, the
//! responder (host) encapsulates to it and signs the transcript with its ML-DSA-87 identity,
//! and both switch to a key derived from the classical key AND the ML-KEM secret
//! ([`crate::crypto::Session::upgrade_pq`]). An attacker must break both X25519 and
//! ML-KEM to read the session ("harvest now, decrypt later" no longer works). Nothing else
//! (password / PAKE / approval / media) is sent before the upgrade, so the PAKE transcript
//! and the channel binding it MACs over are protected by the hybrid key too.
//!
//! Wire: every message rides session payloads tagged [`TAG_PQ`] (never a JSON `{`, never a
//! media tag), split into chunks `TAG_PQ || kind || index || total || bytes` so each fits
//! one datagram without IP fragmentation. Senders repeat a message until the answer comes.
//!
//! 1. client → host `OFFER`: `ek` (ML-KEM-1024 encapsulation key, fresh per session).
//! 2. host → client `ANSWER`: `ct || u16 pk_len || host ML-DSA-87 pk || host sig`, sig over
//!    `T = H("pulsar-pq-transcript-v1" || classical binding || ek || ct || host pk)`.
//! 3. both derive the hybrid key; client → host `FINISH` (sealed with the NEW key):
//!    `u16 pk_len || client ML-DSA-87 pk || client sig` over `H(T || host sig)`.
//! 4. host → client `DONE` (new key). Only then does `connect` return.
//!
//! A device without an ML-DSA identity (an identity built from raw bytes) sends an empty pk
//! and signature: the session is still post-quantum confidential, just not post-quantum
//! authenticated ([`crate::connection::Session::peer_pq_key`] is `None`).

use std::path::Path;
use std::sync::Arc;

use libcrux_ml_dsa::ml_dsa_87 as dsa;
use libcrux_ml_kem::mlkem1024 as kem;
use rand::rand_core::UnwrapErr;
use rand::rngs::SysRng;
use rand::Rng;
use sha2::{Digest, Sha256};

/// Session-payload tag of the PQ upgrade messages (after the media tags 0x01..=0x07).
pub const TAG_PQ: u8 = 0x08;

pub const KIND_OFFER: u8 = 1;
pub const KIND_ANSWER: u8 = 2;
pub const KIND_FINISH: u8 = 3;
pub const KIND_DONE: u8 = 4;

/// Bytes of PQ data per chunk: with the 4-byte chunk header, the AEAD tag and the
/// `PeerMsg::Data` / relay framing a chunk stays under the 1280-byte path MTU floor.
pub const CHUNK: usize = 1000;

pub const EK_LEN: usize = 1568;
pub const CT_LEN: usize = 1568;
pub const DSA_PK_LEN: usize = 2592;
pub const DSA_SIG_LEN: usize = 4627;

const CTX_HOST: &[u8] = b"pulsar-pq-host-v1";
const CTX_CLIENT: &[u8] = b"pulsar-pq-client-v1";

fn random<const N: usize>() -> [u8; N] {
	let mut b = [0u8; N];
	UnwrapErr(SysRng).fill_bytes(&mut b);
	b
}

/// SHA-256 of an ML-DSA public key: what apps pin per peer (TOFU), like the X25519 key.
pub fn key_hash(pk: &[u8]) -> [u8; 32] {
	let mut h = Sha256::new();
	h.update(b"pulsar-mldsa87-pk-v1");
	h.update(pk);
	h.finalize().into()
}

/// A device's long-lived ML-DSA-87 signing identity, rebuilt from a 32-byte seed.
pub struct PqIdentity {
	seed: [u8; 32],
	kp: dsa::MLDSA87KeyPair,
}

impl PqIdentity {
	pub fn from_seed(seed: [u8; 32]) -> Self {
		Self { seed, kp: dsa::generate_key_pair(seed) }
	}

	pub fn generate() -> Self {
		Self::from_seed(random())
	}

	/// Load the seed from `path`, or create + save a new one (0600 on Unix).
	pub fn load_or_create(path: &Path) -> Self {
		crate::secret_file::tighten(path);
		if let Ok(b) = std::fs::read(path) {
			if let Ok(seed) = <[u8; 32]>::try_from(b.as_slice()) {
				return Self::from_seed(seed);
			}
		}
		let id = Self::generate();
		if let Some(parent) = path.parent() {
			let _ = std::fs::create_dir_all(parent);
		}
		let _ = crate::secret_file::write(path, &id.seed);
		id
	}

	pub fn seed(&self) -> [u8; 32] {
		self.seed
	}

	pub fn public(&self) -> &[u8] {
		self.kp.verification_key.as_slice()
	}

	fn sign(&self, msg: &[u8], ctx: &[u8]) -> Option<Vec<u8>> {
		dsa::sign(&self.kp.signing_key, msg, ctx, random()).ok().map(|s| s.as_slice().to_vec())
	}
}

fn verify(pk: &[u8], msg: &[u8], ctx: &[u8], sig: &[u8]) -> bool {
	let (Ok(pk), Ok(sig)) = (<[u8; DSA_PK_LEN]>::try_from(pk), <[u8; DSA_SIG_LEN]>::try_from(sig)) else {
		return false;
	};
	dsa::verify(&dsa::MLDSA87VerificationKey::new(pk), msg, ctx, &dsa::MLDSA87Signature::new(sig)).is_ok()
}

/// The transcript both sides sign / derive the hybrid key from.
pub fn transcript(binding: &[u8; 32], ek: &[u8], ct: &[u8], host_pk: &[u8]) -> [u8; 32] {
	let mut h = Sha256::new();
	h.update(b"pulsar-pq-transcript-v1");
	h.update(binding);
	h.update((ek.len() as u32).to_be_bytes());
	h.update(ek);
	h.update((ct.len() as u32).to_be_bytes());
	h.update(ct);
	h.update((host_pk.len() as u32).to_be_bytes());
	h.update(host_pk);
	h.finalize().into()
}

fn client_msg(t: &[u8; 32], host_sig: &[u8]) -> [u8; 32] {
	let mut h = Sha256::new();
	h.update(b"pulsar-pq-client-msg-v1");
	h.update(t);
	h.update(host_sig);
	h.finalize().into()
}

/// `u16 pk_len || pk || sig` (empty pk + sig = no ML-DSA identity).
fn signed_tail(id: Option<&PqIdentity>, msg: &[u8], ctx: &[u8]) -> Vec<u8> {
	let mut out = Vec::new();
	match id.and_then(|i| Some((i.public().to_vec(), i.sign(msg, ctx)?))) {
		Some((pk, sig)) => {
			out.extend_from_slice(&(pk.len() as u16).to_be_bytes());
			out.extend_from_slice(&pk);
			out.extend_from_slice(&sig);
		}
		None => out.extend_from_slice(&0u16.to_be_bytes()),
	}
	out
}

/// Split `u16 pk_len || pk || sig`; `None` = malformed.
fn split_tail(b: &[u8]) -> Option<(&[u8], &[u8])> {
	let n = u16::from_be_bytes([*b.first()?, *b.get(1)?]) as usize;
	let pk = b.get(2..2 + n)?;
	let sig = b.get(2 + n..)?;
	if n == 0 {
		return sig.is_empty().then_some((pk, sig));
	}
	(pk.len() == DSA_PK_LEN && sig.len() == DSA_SIG_LEN).then_some((pk, sig))
}

/// Why an upgrade failed (the connection is then refused, never silently downgraded).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PqError {
	Malformed,
	BadSignature,
}

/// Client side, step 1: a fresh ML-KEM-1024 key pair; `offer()` is the OFFER payload.
pub struct ClientPq {
	kp: kem::MlKem1024KeyPair,
}

impl ClientPq {
	pub fn new() -> Self {
		Self { kp: kem::generate_key_pair(random()) }
	}

	pub fn offer(&self) -> Vec<u8> {
		self.kp.public_key().as_slice().to_vec()
	}

	/// Step 3: read the host's ANSWER. Returns `(shared secret, transcript, host pk hash,
	/// FINISH payload)`; the caller derives the hybrid key from the first two.
	pub fn on_answer(
		&self,
		binding: &[u8; 32],
		answer: &[u8],
		me: Option<&PqIdentity>,
	) -> Result<([u8; 32], [u8; 32], Option<[u8; 32]>, Vec<u8>), PqError> {
		let ct: [u8; CT_LEN] = answer.get(..CT_LEN).and_then(|c| c.try_into().ok()).ok_or(PqError::Malformed)?;
		let (host_pk, host_sig) = split_tail(&answer[CT_LEN..]).ok_or(PqError::Malformed)?;
		let ek = self.offer();
		let t = transcript(binding, &ek, &ct, host_pk);
		let host = if host_pk.is_empty() {
			None
		} else if verify(host_pk, &t, CTX_HOST, host_sig) {
			Some(key_hash(host_pk))
		} else {
			return Err(PqError::BadSignature);
		};
		let ss = kem::decapsulate(self.kp.private_key(), &kem::MlKem1024Ciphertext::from(ct));
		let finish = signed_tail(me, &client_msg(&t, host_sig), CTX_CLIENT);
		Ok((ss, t, host, finish))
	}
}

impl Default for ClientPq {
	fn default() -> Self {
		Self::new()
	}
}

/// Host side state between ANSWER and FINISH.
pub struct HostPq {
	pub transcript: [u8; 32],
	host_sig: Vec<u8>,
	/// The ANSWER, kept to answer a repeated OFFER identically.
	pub answer: Arc<Vec<u8>>,
	/// The ML-KEM shared secret (the caller derives the hybrid key from it).
	pub shared: [u8; 32],
}

impl HostPq {
	/// Step 2: encapsulate to the client's OFFER and sign the transcript.
	pub fn on_offer(binding: &[u8; 32], offer: &[u8], me: Option<&PqIdentity>) -> Result<Self, PqError> {
		let ek: [u8; EK_LEN] = offer.try_into().map_err(|_| PqError::Malformed)?;
		let ek = kem::MlKem1024PublicKey::from(ek);
		if !kem::validate_public_key(&ek) {
			return Err(PqError::Malformed);
		}
		let (ct, shared) = kem::encapsulate(&ek, random());
		let host_pk = me.map(|i| i.public().to_vec()).unwrap_or_default();
		let t = transcript(binding, ek.as_slice(), ct.as_slice(), &host_pk);
		let tail = signed_tail(me, &t, CTX_HOST);
		let host_sig = split_tail(&tail).map(|(_, s)| s.to_vec()).unwrap_or_default();
		let mut answer = ct.as_slice().to_vec();
		answer.extend_from_slice(&tail);
		Ok(Self { transcript: t, host_sig, answer: Arc::new(answer), shared })
	}

	/// Step 4: check the client's FINISH. `Ok(hash of its ML-DSA key)` (`None` = it has no
	/// PQ identity).
	pub fn on_finish(&self, finish: &[u8]) -> Result<Option<[u8; 32]>, PqError> {
		let (pk, sig) = split_tail(finish).ok_or(PqError::Malformed)?;
		if pk.is_empty() {
			return Ok(None);
		}
		if verify(pk, &client_msg(&self.transcript, &self.host_sig), CTX_CLIENT, sig) {
			Ok(Some(key_hash(pk)))
		} else {
			Err(PqError::BadSignature)
		}
	}
}

/// Chunk one PQ message into session payloads.
pub fn chunks(kind: u8, data: &[u8]) -> Vec<Vec<u8>> {
	let parts: Vec<&[u8]> = if data.is_empty() { vec![&[][..]] } else { data.chunks(CHUNK).collect() };
	let total = parts.len() as u8;
	parts
		.iter()
		.enumerate()
		.map(|(i, p)| {
			let mut v = Vec::with_capacity(4 + p.len());
			v.extend_from_slice(&[TAG_PQ, kind, i as u8, total]);
			v.extend_from_slice(p);
			v
		})
		.collect()
}

/// Reassembles chunked PQ messages (one in flight per kind).
#[derive(Default)]
pub struct Reassembler {
	parts: std::collections::HashMap<u8, Vec<Option<Vec<u8>>>>,
}

/// Messages bigger than this many chunks are refused (an OFFER / ANSWER / FINISH is ≤ 9).
const MAX_CHUNKS: u8 = 16;

impl Reassembler {
	/// Feed one `TAG_PQ` payload; `Some((kind, message))` once a message is complete.
	pub fn push(&mut self, payload: &[u8]) -> Option<(u8, Vec<u8>)> {
		let [tag, kind, idx, total] = *payload.get(..4)? else { return None };
		if tag != TAG_PQ || total == 0 || total > MAX_CHUNKS || idx >= total {
			return None;
		}
		// These arrive before the peer has authenticated: buffer only what `chunks` can produce.
		if !(KIND_OFFER..=KIND_DONE).contains(&kind) || payload.len() > 4 + CHUNK {
			return None;
		}
		let slot = self.parts.entry(kind).or_default();
		if slot.len() != total as usize {
			*slot = vec![None; total as usize];
		}
		slot[idx as usize] = Some(payload[4..].to_vec());
		if slot.iter().all(Option::is_some) {
			let msg = self.parts.remove(&kind)?.into_iter().flatten().flatten().collect();
			return Some((kind, msg));
		}
		None
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn run(host_id: Option<&PqIdentity>, client_id: Option<&PqIdentity>) {
		let binding = [7u8; 32];
		let c = ClientPq::new();
		let h = HostPq::on_offer(&binding, &c.offer(), host_id).unwrap();
		let (ss, t, host_hash, finish) = c.on_answer(&binding, &h.answer, client_id).unwrap();
		assert_eq!(ss, h.shared);
		assert_eq!(t, h.transcript);
		assert_eq!(host_hash, host_id.map(|i| key_hash(i.public())));
		assert_eq!(h.on_finish(&finish).unwrap(), client_id.map(|i| key_hash(i.public())));
	}

	#[test]
	fn upgrade_round_trip_with_and_without_identities() {
		let a = PqIdentity::generate();
		let b = PqIdentity::generate();
		run(Some(&a), Some(&b));
		run(None, Some(&b));
		run(Some(&a), None);
		run(None, None);
	}

	#[test]
	fn a_different_binding_breaks_the_host_signature() {
		// A MITM holds two classical sessions with different bindings: the host's signature
		// over its leg's binding does not verify on the client's leg.
		let host = PqIdentity::generate();
		let c = ClientPq::new();
		let h = HostPq::on_offer(&[1u8; 32], &c.offer(), Some(&host)).unwrap();
		assert_eq!(c.on_answer(&[2u8; 32], &h.answer, None).err(), Some(PqError::BadSignature));
	}

	#[test]
	fn a_tampered_finish_is_refused() {
		let c = ClientPq::new();
		let me = PqIdentity::generate();
		let h = HostPq::on_offer(&[3u8; 32], &c.offer(), None).unwrap();
		let (_, _, _, mut finish) = c.on_answer(&[3u8; 32], &h.answer, Some(&me)).unwrap();
		let n = finish.len();
		finish[n - 1] ^= 1;
		assert_eq!(h.on_finish(&finish), Err(PqError::BadSignature));
	}

	#[test]
	fn malformed_messages_are_refused() {
		assert!(HostPq::on_offer(&[0; 32], &[0u8; 10], None).is_err());
		let c = ClientPq::new();
		assert_eq!(c.on_answer(&[0; 32], &[0u8; 100], None).err(), Some(PqError::Malformed));
	}

	#[test]
	fn chunks_reassemble_in_any_order() {
		let data: Vec<u8> = (0..9000u32).map(|i| i as u8).collect();
		let mut parts = chunks(KIND_ANSWER, &data);
		assert!(parts.iter().all(|p| p.len() <= CHUNK + 4));
		parts.reverse();
		let mut r = Reassembler::default();
		let mut out = None;
		for p in &parts {
			out = r.push(p).or(out);
		}
		assert_eq!(out, Some((KIND_ANSWER, data)));
		// An empty message (DONE) is one chunk.
		assert_eq!(r.push(&chunks(KIND_DONE, &[])[0]), Some((KIND_DONE, vec![])));
	}

	/// The upgrade runs before any password or approval, so what a peer can make us buffer is
	/// bounded: only the known kinds, only chunk-sized parts.
	#[test]
	fn reassembly_memory_is_bounded() {
		let mut r = Reassembler::default();
		for kind in 0..=u8::MAX {
			for idx in 0..MAX_CHUNKS - 1 {
				let mut p = vec![TAG_PQ, kind, idx, MAX_CHUNKS];
				p.resize(60_000, 0);
				if idx % 2 == 0 {
					p.truncate(4 + CHUNK);
				}
				r.push(&p);
			}
		}
		let held: usize = r.parts.values().flatten().flatten().map(Vec::len).sum();
		assert!(held <= 4 * MAX_CHUNKS as usize * CHUNK, "{held} bytes held");
	}

	#[test]
	fn identity_seed_round_trips_through_a_file() {
		let dir = std::env::temp_dir().join(format!("pulsar-pq-{}", std::process::id()));
		let p = dir.join("identity.mldsa");
		let a = PqIdentity::load_or_create(&p);
		let b = PqIdentity::load_or_create(&p);
		assert_eq!(a.public(), b.public());
		let _ = std::fs::remove_dir_all(dir);
	}
}
