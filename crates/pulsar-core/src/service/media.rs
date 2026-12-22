//! Media-over-session framing: RTP datagrams (video + audio) carried INSIDE the
//! encrypted session instead of as separate plain UDP flows to extra ports.
//!
//! Why: one external UDP socket per device — the session's hole-punched/relayed
//! path is the ONLY hole anyone needs (symmetric NAT then works via the relay,
//! and self-hosters open exactly one port). The media also becomes end-to-end
//! encrypted for free (it rides the session's ChaCha20-Poly1305 seal).
//!
//! Framing: one session payload per RTP datagram, `[tag][rtp…]`. The service's
//! control messages are JSON (first byte `{` = 0x7B), so a 0x01/0x02 tag byte can
//! never collide with them. Loss/reorder semantics are unchanged — the session
//! transport is still plain UDP underneath, RTP's own seq/jitter handling stays
//! in charge (plus the optional NACK retransmit, see `DataMsg::MediaNack`).

/// Tag byte: a video RTP datagram follows.
pub const TAG_VIDEO: u8 = 0x01;
/// Tag byte: an audio (Opus) RTP datagram follows.
pub const TAG_AUDIO: u8 = 0x02;
// (`TAG_FEC` = 0x03, the XOR parity datagram, is defined with the FEC code below; the audio
// parity `TAG_AUDIO_FEC` = 0x07 next to `AudioFecEncoder`.)

/// Feature ids a host advertises in `StreamCaps::features`:
/// `mos` = media-over-session supported; `nack` = it honors `MediaNack` retransmits.
pub const FEAT_MOS: &str = "mos";
pub const FEAT_NACK: &str = "nack";

/// Media-over-session is the ONLY encrypted media path: without it the host would send the
/// RTP as plain UDP to the client's ports. A client must refuse to stream (and a host must
/// refuse to send) instead of falling back to that — an on-path attacker who drops the caps
/// exchange for two seconds must not get a plaintext stream. Every Pulsar host since the
/// single-socket transport advertises [`FEAT_MOS`]; the pure-RTP legacy flows remain only as
/// the encoders' loopback intake.
pub fn encrypted_media(features: &[String]) -> bool {
	features.iter().any(|f| f == FEAT_MOS)
}

/// Largest video RTP packet (RTP header + payload) any host packetizer may emit.
///
/// Sized so the WORST datagram it becomes — a Reed-Solomon parity packet for it (1 tag +
/// 7 header + 2 length + packet), sealed (+16 Poly1305), framed as `PeerMsg::Data` (+28) and
/// wrapped in the sender-side `ClientMsg::RelayData` (+40), in UDP over IPv6 (+48) — still
/// fits a 1280-byte MTU: the IPv6 minimum, Tailscale's tunnel MTU, a WireGuard/ZeroTier
/// overlay at its tightest. 1200 (the old value) produced 1282-byte direct and ~1320-byte
/// relayed packets, which such tunnels fragment (one lost fragment loses the packet, and the
/// FEC loses a whole shard). The cost on a 1500-byte LAN is ~5 % more packets. Pinned by the
/// `rtp_packets_fit_a_1280_mtu` test against the real encoders.
pub const RTP_MAX_PACKET: usize = 1136;

/// Build one media session-payload: `[tag][rtp…]`.
pub fn frame(tag: u8, rtp: &[u8]) -> Vec<u8> {
	let mut v = Vec::with_capacity(1 + rtp.len());
	v.push(tag);
	v.extend_from_slice(rtp);
	v
}

/// DualSense passthrough datagrams (`input::ds5::wire::Ds5Media`), sent only to clients of a
/// host advertising `FEAT_DS5`.
pub use crate::input::ds5::wire::TAG_DS5;

/// Parse a session payload as a media frame; `None` for anything else (JSON
/// control messages, junk). Empty RTP is rejected.
pub fn parse(payload: &[u8]) -> Option<(u8, &[u8])> {
	match payload.split_first() {
		Some((&tag @ (TAG_VIDEO | TAG_AUDIO | TAG_FEC | TAG_FEC_RS | TAG_PROBE | TAG_DS5 | TAG_AUDIO_FEC), rest)) if !rest.is_empty() => Some((tag, rest)),
		_ => None,
	}
}

/// The RTP sequence number of a datagram (bytes 2..4, big-endian), used for the
/// client's gap detection (NACK + loss accounting). `None` if too short.
pub fn rtp_seq(rtp: &[u8]) -> Option<u16> {
	if rtp.len() < 4 {
		return None;
	}
	Some(u16::from_be_bytes([rtp[2], rtp[3]]))
}

/// The payload type, sequence number and payload of an RTP audio datagram (header, CSRCs,
/// extension and padding skipped): 97 = Opus, 98 = uncompressed L16
/// (`crate::audio::{OPUS,L16}_PAYLOAD_TYPE`). `None` for anything that is not RTP v2 or
/// carries no payload. A padding count of 0 is taken as no padding (see [`rtp_audio_strict`]).
pub fn rtp_audio(pkt: &[u8]) -> Option<(u8, u16, &[u8])> {
	rtp_audio_with(pkt, false)
}

/// [`rtp_audio`], but a set padding bit with a count of 0 is malformed (RFC 3550: the count
/// includes itself) and rejected. For a decoder that fails hard on a bad packet (Android's
/// `c2.android.opus.decoder`: OPUS_INVALID_PACKET is a fatal codec error).
pub fn rtp_audio_strict(pkt: &[u8]) -> Option<(u8, u16, &[u8])> {
	rtp_audio_with(pkt, true)
}

fn rtp_audio_with(pkt: &[u8], strict: bool) -> Option<(u8, u16, &[u8])> {
	if pkt.len() < 12 || pkt[0] >> 6 != 2 {
		return None;
	}
	let pt = pkt[1] & 0x7f;
	let seq = u16::from_be_bytes([pkt[2], pkt[3]]);
	let mut off = 12 + (pkt[0] & 0x0f) as usize * 4;
	if pkt[0] & 0x10 != 0 {
		let ext = pkt.get(off + 2..off + 4)?;
		off += 4 + u16::from_be_bytes([ext[0], ext[1]]) as usize * 4;
	}
	let mut end = pkt.len();
	if pkt[0] & 0x20 != 0 {
		// Padding: the last byte counts the padding bytes.
		let pad = *pkt.last()?;
		if strict && pad == 0 {
			return None;
		}
		end = end.checked_sub(pad as usize)?;
	}
	let payload = pkt.get(off..end)?;
	(!payload.is_empty()).then_some((pt, seq, payload))
}

/// Forward-distance from `a` to `b` in u16 sequence space (wrap-aware): how many
/// steps forward `b` is from `a`. Values ≥ 0x8000 mean `b` is actually BEHIND `a`
/// (an old/reordered packet).
pub fn seq_forward(a: u16, b: u16) -> u16 {
	b.wrapping_sub(a)
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The largest datagram a [`RTP_MAX_PACKET`] video packet turns into on the wire — its
	/// RS or XOR parity, sealed, as `PeerMsg::Data`, wrapped in the client-side relay frame
	/// (the bigger of the two relay frames), in UDP over IPv6 — fits a 1280-byte MTU.
	#[test]
	fn rtp_packets_fit_a_1280_mtu() {
		use pulsar_proto::{encode, ClientMsg, DeviceId, PeerMsg, Token};
		let pkt = vec![0x80u8; RTP_MAX_PACKET];
		let video = frame(TAG_VIDEO, &pkt);
		let rs = rs_parity_frames_m(0, &[&pkt[..], &pkt[..]], 1).remove(0);
		let xor = parity_frame(0, &[&pkt[..], &pkt[..]]).unwrap();
		let biggest = [video.len(), rs.len(), xor.len()].into_iter().max().unwrap();
		let sealed = vec![0u8; biggest + 16]; // ChaCha20-Poly1305 tag
		let data = encode(&PeerMsg::Data { session: u64::MAX, seq: u64::MAX, payload: sealed });
		let relayed = encode(&ClientMsg::RelayData {
			id: DeviceId(999_999_999),
			token: Token([0; 16]),
			session: u64::MAX,
			payload: data.clone(),
		});
		const UDP_IPV6: usize = 8 + 40;
		assert!(relayed.len() + UDP_IPV6 <= 1280, "relayed {} B + {UDP_IPV6}", relayed.len());
		assert!(data.len() + UDP_IPV6 <= 1280, "direct {} B + {UDP_IPV6}", data.len());
	}

	#[test]
	fn frame_parse_roundtrip() {
		let rtp = [0x80u8, 96, 0x12, 0x34, 0, 0, 0, 0];
		let f = frame(TAG_VIDEO, &rtp);
		let (tag, body) = parse(&f).expect("parses");
		assert_eq!(tag, TAG_VIDEO);
		assert_eq!(body, &rtp);
	}

	#[test]
	fn parse_rejects_control_and_junk() {
		assert!(parse(b"{\"Ping\":null}").is_none(), "JSON is not media");
		assert!(parse(&[]).is_none());
		assert!(parse(&[TAG_VIDEO]).is_none(), "empty RTP rejected");
		assert!(parse(&[0x08, 1, 2, 3]).is_none(), "unknown tag rejected");
	}

	fn audio_rtp(seq: u16, payload: &[u8]) -> Vec<u8> {
		let mut p = vec![0x80, 97, (seq >> 8) as u8, seq as u8, 0, 0, 0, 0, 0, 0, 0, 1];
		p.extend_from_slice(payload);
		p
	}

	#[test]
	fn the_audio_payload_skips_the_rtp_header_csrcs_extension_and_padding() {
		assert_eq!(rtp_audio(&audio_rtp(7, &[1, 2, 3])), Some((97, 7, &[1u8, 2, 3][..])));
		// 1 CSRC + a 1-word extension + 2 padding bytes.
		let mut p = vec![0xB1, 97, 0, 9, 0, 0, 0, 0, 0, 0, 0, 1];
		p.extend_from_slice(&[0, 0, 0, 2]); // CSRC
		p.extend_from_slice(&[0xBE, 0xDE, 0, 1, 1, 2, 3, 4]); // extension header + 1 word
		p.extend_from_slice(&[5, 6]); // payload
		p.extend_from_slice(&[0, 2]); // padding (count = 2)
		assert_eq!(rtp_audio(&p), Some((97, 9, &[5u8, 6][..])));
		assert_eq!(rtp_audio_strict(&p), Some((97, 9, &[5u8, 6][..])));
	}

	#[test]
	fn non_rtp_and_empty_audio_payloads_are_ignored() {
		assert_eq!(rtp_audio(&[0x80, 97, 0]), None);
		assert_eq!(rtp_audio(&audio_rtp(1, &[])), None);
		let mut v1 = audio_rtp(1, &[1]);
		v1[0] = 0x40; // RTP version 1
		assert_eq!(rtp_audio(&v1), None);
		assert_eq!(rtp_audio_strict(&v1), None);
		// Pad count larger than the payload → malformed.
		let mut big = audio_rtp(1, &[0xAA]);
		big[0] |= 0x20;
		big.push(200);
		assert_eq!(rtp_audio(&big), None);
		assert_eq!(rtp_audio_strict(&big), None);
	}

	#[test]
	fn a_zero_padding_count_is_rejected_only_when_strict() {
		let mut z = audio_rtp(1, &[0xAA]);
		z[0] |= 0x20;
		z.push(0);
		assert_eq!(rtp_audio(&z), Some((97, 1, &[0xAAu8, 0][..])));
		assert_eq!(rtp_audio_strict(&z), None);
	}

	#[test]
	fn rtp_seq_and_wraparound() {
		let rtp = [0x80u8, 96, 0xFF, 0xFE, 0, 0, 0, 0];
		assert_eq!(rtp_seq(&rtp), Some(0xFFFE));
		assert_eq!(rtp_seq(&[1, 2, 3]), None);
		assert_eq!(seq_forward(0xFFFE, 0x0001), 3, "wraps forward");
		assert!(seq_forward(5, 2) >= 0x8000, "behind reads as huge forward");
	}
}

// ── Forward error correction: XOR parity over the media-over-session video flow ───────
//
// Adaptive streaming Phase 2.1. On a path where RTT makes NACK too slow, the only repair
// that works is one that needs **zero round-trips**: every `n` consecutive video datagrams
// the host also sends one parity datagram — the XOR of the `n` packets (each padded to the
// longest) plus the XOR of their lengths. A client that has all but ONE of the group's
// packets rebuilds the missing one from the parity, exactly, and feeds it to the renderer as
// if it had arrived (late, so it lands in the reorder buffer). Cost: 1/n extra bandwidth,
// sized by `adapt::fec_policy` from the loss the client reports; off on a clean path.
//
// Framing: `[TAG_FEC][base_seq u16 BE][n u8][len_xor u16 BE][parity bytes…]` — a session
// payload like the other media tags. An old client's `parse` rejects the tag → ignored.

/// Tag byte: an XOR parity datagram over the preceding video packets follows.
pub const TAG_FEC: u8 = 0x03;
/// Feature id: the host can send FEC parity (the client still has to ask, `StreamReq::fec`).
pub const FEAT_FEC: &str = "fec";

/// Largest RTP datagram a parity group covers (packets are padded to the longest).
pub const FEC_MAX_PACKET: usize = 1500;

/// A parsed parity datagram (borrowed from the session payload).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Parity<'a> {
	/// First sequence number of the group; the group is `base..base+n` (wrap-aware).
	pub base_seq: u16,
	pub n: u8,
	/// XOR of the group's packet lengths.
	pub len_xor: u16,
	/// XOR of the group's packets, each zero-padded to the longest.
	pub xor: &'a [u8],
}

/// Build one parity session-payload over `pkts` (consecutive video datagrams starting at
/// `base_seq`). `None` for an empty group or one with an oversized packet.
pub fn parity_frame(base_seq: u16, pkts: &[&[u8]]) -> Option<Vec<u8>> {
	if pkts.is_empty() || pkts.len() > u8::MAX as usize {
		return None;
	}
	let max = pkts.iter().map(|p| p.len()).max()?;
	if max == 0 || max > FEC_MAX_PACKET {
		return None;
	}
	let mut out = Vec::with_capacity(6 + max);
	out.push(TAG_FEC);
	out.extend_from_slice(&base_seq.to_be_bytes());
	out.push(pkts.len() as u8);
	let len_xor = pkts.iter().fold(0u16, |acc, p| acc ^ p.len() as u16);
	out.extend_from_slice(&len_xor.to_be_bytes());
	let start = out.len();
	out.resize(start + max, 0);
	for p in pkts {
		for (dst, src) in out[start..].iter_mut().zip(p.iter()) {
			*dst ^= *src;
		}
	}
	Some(out)
}

/// Parse a parity datagram's body (the bytes after `TAG_FEC`, as `parse` returns them).
pub fn parse_parity(body: &[u8]) -> Option<Parity<'_>> {
	if body.len() < 6 {
		return None;
	}
	let base_seq = u16::from_be_bytes([body[0], body[1]]);
	let n = body[2];
	let len_xor = u16::from_be_bytes([body[3], body[4]]);
	if n == 0 {
		return None;
	}
	Some(Parity { base_seq, n, len_xor, xor: &body[5..] })
}

/// Rebuild the one missing packet of `parity`'s group. `present` yields the group's
/// packets we do have, keyed by sequence number (order irrelevant; extras ignored).
/// Returns `(seq, packet)` when exactly one packet of the group is absent, `None` when
/// the group is complete or more than one is missing (XOR can't repair that).
pub fn recover<'a>(parity: &Parity<'_>, present: impl Iterator<Item = (u16, &'a [u8])>) -> Option<(u16, Vec<u8>)> {
	let n = parity.n as usize;
	let mut have = vec![false; n];
	let mut buf = parity.xor.to_vec();
	let mut len = parity.len_xor;
	for (seq, pkt) in present {
		let idx = seq.wrapping_sub(parity.base_seq) as usize;
		if idx >= n || have[idx] {
			continue;
		}
		have[idx] = true;
		len ^= pkt.len() as u16;
		for (dst, src) in buf.iter_mut().zip(pkt.iter()) {
			*dst ^= *src;
		}
	}
	let missing: Vec<usize> = (0..n).filter(|&i| !have[i]).collect();
	if missing.len() != 1 {
		return None;
	}
	let len = len as usize;
	if len == 0 || len > buf.len() {
		return None;
	}
	buf.truncate(len);
	Some((parity.base_seq.wrapping_add(missing[0] as u16), buf))
}

/// Host side: groups outgoing video datagrams and emits a parity frame every `n`.
/// `n == 0` disables FEC (the group is dropped). A sequence gap at the intake (the encoder
/// restarted) restarts the group.
#[derive(Debug, Default)]
pub struct FecEncoder {
	n: u8,
	group: Vec<Vec<u8>>,
	base: u16,
	next: Option<u16>,
}

impl FecEncoder {
	pub fn new(n: u8) -> Self {
		Self { n, ..Default::default() }
	}

	pub fn n(&self) -> u8 {
		self.n
	}

	/// Change the group size live (takes effect at the next group boundary).
	pub fn set_n(&mut self, n: u8) {
		if n != self.n {
			self.n = n;
			self.group.clear();
			self.next = None;
		}
	}

	/// One outgoing video datagram (after it was sent). Returns the parity session-payload
	/// to send when this packet completes a group.
	pub fn push(&mut self, seq: u16, rtp: &[u8]) -> Option<Vec<u8>> {
		if self.n == 0 || rtp.is_empty() || rtp.len() > FEC_MAX_PACKET {
			return None;
		}
		if self.next != Some(seq) {
			// First packet, or a gap (encoder restart / a packet the intake never saw).
			self.group.clear();
			self.base = seq;
		}
		if self.group.is_empty() {
			self.base = seq;
		}
		self.next = Some(seq.wrapping_add(1));
		self.group.push(rtp.to_vec());
		if self.group.len() >= self.n as usize {
			let refs: Vec<&[u8]> = self.group.iter().map(|v| v.as_slice()).collect();
			let out = parity_frame(self.base, &refs);
			self.group.clear();
			return out;
		}
		None
	}
}

/// Client side: keeps the recent video datagrams by sequence and repairs from parity.
#[derive(Debug)]
pub struct FecDecoder {
	ring: std::collections::VecDeque<(u16, Vec<u8>)>,
	cap: usize,
	/// Group size seen in the latest parity (0 = none yet) — the controller deducts the
	/// parity share from the encoder rate.
	last_n: u8,
}

impl Default for FecDecoder {
	fn default() -> Self {
		Self::new(512)
	}
}

impl FecDecoder {
	pub fn new(cap: usize) -> Self {
		Self { ring: std::collections::VecDeque::with_capacity(cap.min(4096)), cap: cap.max(8), last_n: 0 }
	}

	pub fn last_n(&self) -> u8 {
		self.last_n
	}

	/// Remember a received (or already repaired) video datagram.
	pub fn on_packet(&mut self, seq: u16, rtp: &[u8]) {
		// No encoder protects a longer one, so it can't be part of a repair.
		if rtp.len() > FEC_MAX_PACKET {
			return;
		}
		if self.ring.len() >= self.cap {
			self.ring.pop_front();
		}
		self.ring.push_back((seq, rtp.to_vec()));
	}

	/// A parity datagram arrived: rebuild the group's single missing packet, if any. The
	/// rebuilt packet is also remembered so a later parity over an overlapping range sees it.
	pub fn on_parity(&mut self, body: &[u8]) -> Option<(u16, Vec<u8>)> {
		let p = parse_parity(body)?;
		self.last_n = p.n;
		let n = p.n;
		let base = p.base_seq;
		let in_group = |seq: u16| seq.wrapping_sub(base) < n as u16;
		let (seq, pkt) = recover(&p, self.ring.iter().filter(|(s, _)| in_group(*s)).map(|(s, v)| (*s, v.as_slice())))?;
		self.on_packet(seq, &pkt);
		Some((seq, pkt))
	}

	/// The stream restarted (new sequence base): forget the old packets.
	pub fn reset(&mut self) {
		self.ring.clear();
	}
}

#[cfg(test)]
mod fec_tests {
	use super::*;

	fn rtp(seq: u16, len: usize) -> Vec<u8> {
		let mut v = vec![0x80u8, 96, (seq >> 8) as u8, seq as u8];
		v.extend((0..len.saturating_sub(4)).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seq as u8)));
		v
	}

	#[test]
	fn parity_frame_parses_as_media_and_rebuilds_the_missing_packet() {
		let pkts: Vec<Vec<u8>> = (0..8u16).map(|s| rtp(100 + s, 900 + (s as usize % 3) * 50)).collect();
		let refs: Vec<&[u8]> = pkts.iter().map(|v| v.as_slice()).collect();
		let frame = parity_frame(100, &refs).unwrap();
		let (tag, body) = parse(&frame).expect("parity is a media frame");
		assert_eq!(tag, TAG_FEC);
		let p = parse_parity(body).unwrap();
		assert_eq!((p.base_seq, p.n), (100, 8));
		assert_eq!(p.xor.len(), 1000);
		// Lose packet 103 (index 3): rebuild it from the other seven.
		let present = pkts.iter().enumerate().filter(|(i, _)| *i != 3).map(|(i, v)| (100 + i as u16, v.as_slice()));
		let (seq, rebuilt) = recover(&p, present).expect("one missing → repairable");
		assert_eq!(seq, 103);
		assert_eq!(rebuilt, pkts[3]);
		// Two missing → not repairable; none missing → nothing to do.
		let present2 = pkts.iter().enumerate().filter(|(i, _)| *i != 3 && *i != 5).map(|(i, v)| (100 + i as u16, v.as_slice()));
		assert!(recover(&p, present2).is_none());
		let all = pkts.iter().enumerate().map(|(i, v)| (100 + i as u16, v.as_slice()));
		assert!(recover(&p, all).is_none());
	}

	#[test]
	fn encoder_emits_one_parity_per_group_and_restarts_on_gaps() {
		let mut e = FecEncoder::new(4);
		let mut parities = 0;
		for s in 0..12u16 {
			if e.push(s, &rtp(s, 500)).is_some() {
				parities += 1;
			}
		}
		assert_eq!(parities, 3);
		// A gap restarts the group: 20,21,22 then 30 → no parity until 30..33 complete.
		let mut e = FecEncoder::new(4);
		for s in [20u16, 21, 22] {
			assert!(e.push(s, &rtp(s, 500)).is_none());
		}
		for s in [30u16, 31, 32] {
			assert!(e.push(s, &rtp(s, 500)).is_none());
		}
		let f = e.push(33, &rtp(33, 500)).expect("group 30..33 complete");
		assert_eq!(parse_parity(parse(&f).unwrap().1).unwrap().base_seq, 30);
		// n = 0 → off; set_n live.
		e.set_n(0);
		assert!(e.push(34, &rtp(34, 500)).is_none());
	}

	#[test]
	fn decoder_repairs_from_its_ring_across_wraparound() {
		let mut e = FecEncoder::new(5);
		let mut d = FecDecoder::new(64);
		let mut repaired = Vec::new();
		let start = 65533u16;
		for i in 0..10u16 {
			let seq = start.wrapping_add(i);
			let pkt = rtp(seq, 700);
			let parity = e.push(seq, &pkt);
			if seq != 1 {
				// Packet seq 1 (index 4 of the first group, across the wrap) is lost.
				d.on_packet(seq, &pkt);
			}
			if let Some(f) = parity {
				let (tag, body) = parse(&f).unwrap();
				assert_eq!(tag, TAG_FEC);
				if let Some((s, p)) = d.on_parity(body) {
					repaired.push((s, p));
				}
			}
		}
		assert_eq!(repaired.len(), 1);
		assert_eq!(repaired[0].0, 1);
		assert_eq!(repaired[0].1, rtp(1, 700));
		assert_eq!(d.last_n(), 5);
	}

	#[test]
	fn junk_parity_is_rejected() {
		assert!(parse_parity(&[1, 2, 3]).is_none());
		assert!(parse_parity(&[0, 1, 0, 0, 0, 0]).is_none(), "n = 0");
		assert!(parity_frame(0, &[]).is_none());
		let big = vec![0u8; FEC_MAX_PACKET + 1];
		assert!(parity_frame(0, &[&big]).is_none());
	}
}

// ── Reed-Solomon FEC (v2): per-frame parity, several losses per frame ────────────────────
//
// The XOR parity above repairs ONE loss per group. The gold standard of game streaming
// (Sunshine/Moonlight, Parsec) is Reed-Solomon per video frame: the frame's `k` packets are
// the data shards, `m = ceil(k × ratio)` parity shards ride behind them, and the client
// rebuilds ANY `≤ m` lost packets of that frame — still with zero round-trips. The ratio
// follows the measured loss (`adapt::fec_policy::parity_ratio`, 10–30 %; the desktop host
// uses `FecPolicy`: pre-repair loss, proactive on WAN, up to 50 %), off on a clean path.
// Small frames share one block across up to three frames (see `RsFecEncoder`). A separate
// tag so old clients (XOR only) ignore it and old hosts never see it.
//
// Framing: `[TAG_FEC_RS][base_seq u16][k u8][m u8][idx u8][shard_len u16][shard…]` — one
// parity shard per datagram. Every DATA shard is `[len u16][rtp…][zero pad]` so a rebuilt
// shard carries its own length; parity shards are RS(k, m) over those.

/// Tag byte: a Reed-Solomon parity shard over one video frame's packets follows.
pub const TAG_FEC_RS: u8 = 0x04;
/// Feature id: the host can send Reed-Solomon parity (client asks with `StreamReq::fec_rs`).
pub const FEAT_FEC_RS: &str = "fec_rs";
/// Feature id: the host injects real pinch gestures (`InputEvent::Pinch`) instead of the
/// client's Ctrl + wheel fallback.
pub const FEAT_PINCH: &str = "pinch";
/// Feature id: the host injects real pen input (`InputEvent::Pen`: pressure, tilt, eraser,
/// barrel button, hover) instead of the client's mouse fallback.
pub const FEAT_PEN: &str = "pen";
/// Feature id: the host takes multi-touch frames (`InputEvent::Touch`) — injected as real
/// touch on Windows / Linux, mapped to mouse + scroll on macOS (no public touch injection).
pub const FEAT_TOUCH: &str = "touch";
/// Feature id: the host performs 3 / 4-finger touchpad gestures (`InputEvent::Gesture`) as
/// its own OS defines them (`input::gesture::HostGestures`).
pub const FEAT_GESTURE: &str = "gesture";
/// Host injects the mouse side buttons (`PointerButton` 3 = back / X1, 4 = forward / X2, see
/// [`crate::input::mouse_button`]). Older hosts turned unknown button ids into a LEFT click,
/// so clients send the side buttons only to hosts that advertise this.
pub const FEAT_MOUSE_X: &str = "mouse_x";
/// Feature id: the host recovers a lost frame by reference-frame invalidation
/// ([`DataMsg::MediaRfi`](crate::service::DataMsg::MediaRfi)) instead of a keyframe, and tags
/// the recovery frame with [`RFI_RECOVERY_UUID`] in a user-data-unregistered SEI.
pub const FEAT_RFI: &str = "rfi";
/// Feature id: the host's default encoder really streams periodic intra refresh when asked
/// ([`LossRecovery::IntraRefresh`](crate::service::LossRecovery::IntraRefresh)) — a loss heals
/// within the refresh wave, no keyframe. A host without it falls back to a short GOP, which a
/// client that asked for intra refresh can only conceal until the next keyframe, so clients
/// ask for it only from hosts that say so (and from Linux libav paths that always could).
pub const FEAT_IR: &str = "ir";
/// Feature id: the host streams real HDR10 (10-bit, BT.2020 primaries, SMPTE ST 2084 PQ, HEVC
/// Main10 / AV1 10-bit, with mastering-display metadata where the encoder can carry it) when
/// the client asks with [`StreamReq::hdr10`](crate::service::StreamReq::hdr10) (never on the
/// legacy `hdr` bit) and the streamed monitor is in HDR mode
/// ([`DisplayInfo::hdr`](crate::service::DisplayInfo::hdr)); it then also sends
/// [`DataMsg::HdrMeta`](crate::service::DataMsg::HdrMeta). A host without it never sends HDR:
/// a client must not expect a 10-bit picture from it.
pub const FEAT_HDR: &str = "hdr";
/// Tag byte: a file transfer frame ([`crate::transfer`]). [`parse`] does not know it on purpose: a
/// caller that sorts media by tag must not take it for some; `Transfers::on_payload` does. (0x08 is
/// [`crate::pq`]'s, 0x09 and 0x0a are white space to a JSON parser.)
pub const TAG_XFER: u8 = 0x0b;
/// Tag byte: a bandwidth-probe packet follows (`adapt::probe::Hdr` + padding). Only sent in
/// answer to a client's [`DataMsg::ProbeReq`](crate::service::DataMsg::ProbeReq), so a client
/// that never asks never sees one.
pub const TAG_PROBE: u8 = 0x05;
/// Feature id: the host answers [`DataMsg::ProbeReq`](crate::service::DataMsg::ProbeReq) with
/// probe packet trains (the session-start bandwidth probe, `adapt::probe`).
pub const FEAT_PROBE: &str = "probe";
/// Feature id: the host can send uncompressed audio
/// ([`AudioQuality::Raw`](crate::audio::AudioQuality::Raw), RTP L16 on
/// [`L16_PAYLOAD_TYPE`](crate::audio::L16_PAYLOAD_TYPE)).
pub const FEAT_AUDIO_RAW: &str = "audio_raw";

/// One probe packet as a media session payload: `[TAG_PROBE][hdr][padding]`.
pub fn probe_frame(h: &crate::adapt::probe::Hdr) -> Vec<u8> {
	use crate::adapt::probe::{HDR_LEN, PACKET_BYTES};
	let mut v = Vec::with_capacity(1 + PACKET_BYTES.max(HDR_LEN));
	v.push(TAG_PROBE);
	h.write(&mut v);
	v.resize(1 + PACKET_BYTES.max(HDR_LEN), 0);
	v
}
/// The UUID of the SEI (`user_data_unregistered`, payload type 5) that marks a host's RFI
/// recovery frame: the client resumes decoding there. No zero bytes (no emulation prevention).
pub const RFI_RECOVERY_UUID: [u8; 16] = *b"PULSAR-RFI-RECOV";
/// Most data shards per RS block (a big keyframe is split into several blocks).
pub const RS_MAX_DATA: usize = 200;
const RS_HDR: usize = 7;

use reed_solomon_erasure::galois_8::ReedSolomon;

/// One parsed parity datagram (borrowed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RsParity<'a> {
	pub base_seq: u16,
	pub k: u8,
	pub m: u8,
	pub idx: u8,
	pub shard_len: u16,
	pub shard: &'a [u8],
}

/// Parse the body after `TAG_FEC_RS` (as `parse` returns it).
pub fn parse_rs_parity(body: &[u8]) -> Option<RsParity<'_>> {
	if body.len() < RS_HDR {
		return None;
	}
	let base_seq = u16::from_be_bytes([body[0], body[1]]);
	let (k, m, idx) = (body[2], body[3], body[4]);
	let shard_len = u16::from_be_bytes([body[5], body[6]]) as usize;
	if k == 0 || m == 0 || idx >= m || shard_len < 2 || body.len() < RS_HDR + shard_len {
		return None;
	}
	Some(RsParity { base_seq, k, m, idx, shard_len: shard_len as u16, shard: &body[RS_HDR..RS_HDR + shard_len] })
}

/// A length-prefixed, zero-padded data shard for `pkt`.
fn rs_data_shard(pkt: &[u8], shard_len: usize) -> Vec<u8> {
	let mut v = vec![0u8; shard_len];
	v[0..2].copy_from_slice(&(pkt.len() as u16).to_be_bytes());
	v[2..2 + pkt.len()].copy_from_slice(pkt);
	v
}

/// Build the parity datagrams for one block of consecutive packets (`base_seq` = the first
/// one's sequence number) at `ratio` (parity/data). Empty for an empty block or `ratio ≤ 0`.
pub fn rs_parity_frames(base_seq: u16, pkts: &[&[u8]], ratio: f32) -> Vec<Vec<u8>> {
	if ratio <= 0.0 {
		return Vec::new();
	}
	rs_parity_frames_m(base_seq, pkts, (pkts.len() as f32 * ratio).ceil() as usize)
}

/// [`rs_parity_frames`] with an explicit parity count `m` (≥ 1; clamped to the field size).
pub fn rs_parity_frames_m(base_seq: u16, pkts: &[&[u8]], m: usize) -> Vec<Vec<u8>> {
	let k = pkts.len();
	if k == 0 || k > RS_MAX_DATA || m == 0 {
		return Vec::new();
	}
	let max = pkts.iter().map(|p| p.len()).max().unwrap_or(0);
	if max == 0 || max > FEC_MAX_PACKET {
		return Vec::new();
	}
	let m = m.clamp(1, 255 - k);
	let shard_len = max + 2;
	let mut shards: Vec<Vec<u8>> = pkts.iter().map(|p| rs_data_shard(p, shard_len)).collect();
	shards.extend((0..m).map(|_| vec![0u8; shard_len]));
	let Ok(rs) = ReedSolomon::new(k, m) else { return Vec::new() };
	if rs.encode(&mut shards).is_err() {
		return Vec::new();
	}
	shards[k..]
		.iter()
		.enumerate()
		.map(|(j, parity)| {
			let mut v = Vec::with_capacity(1 + RS_HDR + shard_len);
			v.push(TAG_FEC_RS);
			v.extend_from_slice(&base_seq.to_be_bytes());
			v.push(k as u8);
			v.push(m as u8);
			v.push(j as u8);
			v.extend_from_slice(&(shard_len as u16).to_be_bytes());
			v.extend_from_slice(parity);
			v
		})
		.collect()
}

/// Most frames one RS block may span when frames are small (see [`RsFecEncoder`]).
pub const RS_GROUP_MAX_FRAMES: u8 = 3;
/// Longest RTP-time span (90 kHz ticks, 25 ms) one multi-frame RS block may cover — the
/// extra wait the first frame's parity takes.
pub const RS_GROUP_MAX_SPAN: u32 = 90 * 25;

/// Host side: groups the outgoing video datagrams by FRAME (RTP timestamp / marker) and
/// emits the block's parity when the frame completes. `ratio == 0` disables FEC.
///
/// Small frames: `m = ceil(k × ratio)` is at least 1, so a one-packet frame (every frame of
/// a low-bitrate stream at 120 fps) carried 100 % parity — twice the packet rate on exactly
/// the link that can't take it. When a closed frame's block is still below `⌈1/ratio⌉`
/// packets it is held open and the next frames join it (at most
/// [`RS_GROUP_MAX_FRAMES`] frames within [`RS_GROUP_MAX_SPAN`]). The decoder never cared
/// about frame boundaries — a block is any run of consecutive sequence numbers — so this
/// needs no format change and old clients repair it as before. Big frames are unchanged.
#[derive(Debug)]
pub struct RsFecEncoder {
	ratio: f32,
	group: Vec<Vec<u8>>,
	base: u16,
	next: Option<u16>,
	cur_ts: Option<u32>,
	/// RTP timestamp of the block's first frame, and how many of its frames are complete.
	first_ts: u32,
	frames: u8,
	/// The last packet carried the marker: the block holds only complete frames.
	closed: bool,
	/// Multi-frame blocks for small frames (on by default; `per_frame` turns it off).
	grouping: bool,
	/// Parity owed but not yet sent (fractional shards): a block's `k × ratio` adds to it and
	/// each whole shard is sent, so the AVERAGE overhead is the ratio even when blocks stay
	/// small. 2026-11-13, a 2.5 Mbit link at 30 fps: frames 33 ms apart can't group (25 ms
	/// span), so every 1-2 packet frame got `ceil` = 1 shard — 50-100 % parity, the encoder
	/// share halved, the rate collapsed. A block worth less than one whole shard now adds to
	/// this credit and only gets its shard once the credit holds one (NACK covers the others).
	/// Only with `use_credit` ([`with_parity_credit`](Self::with_parity_credit)); off, every
	/// block gets at least one shard (the original behaviour).
	credit: f32,
	use_credit: bool,
}

impl Default for RsFecEncoder {
	fn default() -> Self {
		Self {
			ratio: 0.0,
			group: Vec::new(),
			base: 0,
			next: None,
			cur_ts: None,
			first_ts: 0,
			frames: 0,
			closed: false,
			grouping: true,
			credit: 0.0,
			use_credit: false,
		}
	}
}

impl RsFecEncoder {
	pub fn new(ratio: f32) -> Self {
		Self { ratio: ratio.max(0.0), ..Default::default() }
	}

	/// Average the parity of blocks too small for a whole shard (see `credit`) instead of
	/// giving each its own: the overhead stays at the ratio on a low-bitrate stream.
	pub fn with_parity_credit(mut self) -> Self {
		self.use_credit = true;
		self
	}

	/// The strict one-block-per-frame encoder (no multi-frame blocks for small frames).
	pub fn per_frame(ratio: f32) -> Self {
		Self { grouping: false, ..Self::new(ratio) }
	}

	pub fn ratio(&self) -> f32 {
		self.ratio
	}

	/// Change the parity ratio live (applies from the next frame).
	pub fn set_ratio(&mut self, ratio: f32) {
		self.ratio = ratio.max(0.0);
	}

	/// Smallest block worth closing at `ratio`: below `⌈1/ratio⌉` packets the one parity shard
	/// costs more than the ratio asked for.
	fn min_block(&self) -> usize {
		if !self.grouping || self.ratio <= 0.0 {
			return 1;
		}
		((1.0 / self.ratio).ceil() as usize).clamp(1, RS_MAX_DATA)
	}

	/// Whether a frame starting at `ts` may still join the held block.
	fn can_extend(&self, ts: u32) -> bool {
		self.grouping
			&& self.frames < RS_GROUP_MAX_FRAMES
			&& self.group.len() < self.min_block()
			&& ts.wrapping_sub(self.first_ts) <= RS_GROUP_MAX_SPAN
	}

	/// Emit the parity of a block held back for the next frame (call from a timer when no
	/// frame follows — an idle screen — so the last small frames still get their parity).
	/// Empty when nothing is held or the open frame is still incomplete.
	pub fn flush_pending(&mut self) -> Vec<Vec<u8>> {
		if !self.closed {
			return Vec::new();
		}
		self.flush()
	}

	fn flush(&mut self) -> Vec<Vec<u8>> {
		self.frames = 0;
		self.closed = false;
		if self.group.is_empty() || self.ratio <= 0.0 {
			self.group.clear();
			return Vec::new();
		}
		let mut out = Vec::new();
		let mut base = self.base;
		let group = std::mem::take(&mut self.group);
		for chunk in group.chunks(RS_MAX_DATA) {
			let refs: Vec<&[u8]> = chunk.iter().map(|v| v.as_slice()).collect();
			// A block worth at least one whole shard keeps `ceil(k × ratio)`. A smaller one adds
			// its share to the credit and gets its single shard only once the credit holds one.
			let want = chunk.len() as f32 * self.ratio;
			let m = if want >= 1.0 || !self.use_credit {
				(want.ceil() as usize).max(1)
			} else {
				self.credit += want;
				if self.credit >= 1.0 {
					self.credit -= 1.0;
					1
				} else {
					0
				}
			};
			if m > 0 {
				out.extend(rs_parity_frames_m(base, &refs, m));
			}
			base = base.wrapping_add(chunk.len() as u16);
		}
		out
	}

	/// One outgoing video datagram (after it was sent). Returns the parity datagrams to send
	/// (usually empty; the block's parity when this packet closes its frame / block).
	pub fn push(&mut self, seq: u16, rtp: &[u8]) -> Vec<Vec<u8>> {
		if self.ratio <= 0.0 || rtp.len() < 12 || rtp.len() > FEC_MAX_PACKET {
			self.group.clear();
			self.frames = 0;
			self.closed = false;
			self.next = Some(seq.wrapping_add(1));
			return Vec::new();
		}
		let ts = u32::from_be_bytes([rtp[4], rtp[5], rtp[6], rtp[7]]);
		let marker = rtp[1] & 0x80 != 0;
		let mut out = Vec::new();
		if self.next != Some(seq) {
			// A gap at the intake (encoder restart): the open frame is unrepairable — drop.
			// Complete frames held for a multi-frame block are fine: they still get parity.
			if self.closed {
				out.extend(self.flush());
			} else {
				self.group.clear();
				self.frames = 0;
			}
		} else if self.cur_ts != Some(ts) && !self.group.is_empty() {
			if !self.closed {
				// The previous frame never carried a marker: it is complete now.
				self.frames = self.frames.saturating_add(1);
				self.closed = true;
			}
			// Close the block unless this small frame may still join it.
			if !self.can_extend(ts) {
				out.extend(self.flush());
			}
		}
		if self.group.is_empty() {
			self.base = seq;
			self.first_ts = ts;
			self.frames = 0;
		}
		self.cur_ts = Some(ts);
		self.next = Some(seq.wrapping_add(1));
		self.group.push(rtp.to_vec());
		self.closed = false;
		if marker {
			self.frames = self.frames.saturating_add(1);
			self.closed = true;
			// A small frame waits for the next ones (see the type doc); anything else closes now.
			if !self.grouping || self.frames >= RS_GROUP_MAX_FRAMES || self.group.len() >= self.min_block() {
				out.extend(self.flush());
			}
		}
		out
	}
}

#[derive(Debug)]
struct RsBlock {
	base: u16,
	k: u8,
	m: u8,
	shard_len: usize,
	parity: Vec<Option<Vec<u8>>>,
	age: u32,
}

/// Client side: remembers the recent video datagrams and rebuilds a frame's missing ones
/// once enough parity shards for it have arrived.
#[derive(Debug)]
pub struct RsFecDecoder {
	ring: std::collections::VecDeque<(u16, Vec<u8>)>,
	cap: usize,
	blocks: Vec<RsBlock>,
	last_ratio: f32,
	tick: u32,
}

impl Default for RsFecDecoder {
	fn default() -> Self {
		Self::new(1024)
	}
}

impl RsFecDecoder {
	pub fn new(cap: usize) -> Self {
		Self { ring: std::collections::VecDeque::with_capacity(cap.min(4096)), cap: cap.max(16), blocks: Vec::new(), last_ratio: 0.0, tick: 0 }
	}

	/// Parity overhead (`m/k`) of the most recent block — what the controller deducts.
	pub fn last_ratio(&self) -> f32 {
		self.last_ratio
	}

	pub fn on_packet(&mut self, seq: u16, rtp: &[u8]) {
		// No encoder protects a longer one, so it can't be part of a repair.
		if rtp.len() > FEC_MAX_PACKET {
			return;
		}
		if self.ring.len() >= self.cap {
			self.ring.pop_front();
		}
		self.ring.push_back((seq, rtp.to_vec()));
	}

	fn find(&self, seq: u16) -> Option<&[u8]> {
		self.ring.iter().rev().find(|(s, _)| *s == seq).map(|(_, p)| p.as_slice())
	}

	/// A parity datagram arrived: rebuild the block's missing packets if it is now
	/// repairable. Rebuilt packets are also remembered.
	pub fn on_parity(&mut self, body: &[u8]) -> Vec<(u16, Vec<u8>)> {
		let Some(p) = parse_rs_parity(body) else { return Vec::new() };
		// No encoder makes a longer shard (`rs_parity_frames_m`).
		if p.shard_len as usize > FEC_MAX_PACKET + 2 {
			return Vec::new();
		}
		self.tick += 1;
		self.last_ratio = p.m as f32 / p.k as f32;
		let pos = match self.blocks.iter().position(|b| b.base == p.base_seq && b.k == p.k && b.m == p.m) {
			Some(i) => i,
			None => {
				if self.blocks.len() >= 32 {
					self.blocks.remove(0);
				}
				self.blocks.push(RsBlock {
					base: p.base_seq,
					k: p.k,
					m: p.m,
					shard_len: p.shard_len as usize,
					parity: vec![None; p.m as usize],
					age: self.tick,
				});
				self.blocks.len() - 1
			}
		};
		{
			let b = &mut self.blocks[pos];
			if b.shard_len != p.shard_len as usize {
				return Vec::new();
			}
			b.parity[p.idx as usize] = Some(p.shard.to_vec());
			b.age = self.tick;
		}
		let (k, m, base, shard_len) = {
			let b = &self.blocks[pos];
			(b.k as usize, b.m as usize, b.base, b.shard_len)
		};
		// Data shards we have.
		let mut shards: Vec<Option<Vec<u8>>> = Vec::with_capacity(k + m);
		let mut missing = Vec::new();
		for i in 0..k {
			let seq = base.wrapping_add(i as u16);
			match self.find(seq) {
				Some(pkt) if pkt.len() + 2 <= shard_len => shards.push(Some(rs_data_shard(pkt, shard_len))),
				_ => {
					missing.push(i);
					shards.push(None);
				}
			}
		}
		if missing.is_empty() {
			self.blocks.remove(pos);
			return Vec::new();
		}
		let parity_present = self.blocks[pos].parity.iter().filter(|s| s.is_some()).count();
		if missing.len() > parity_present {
			return Vec::new(); // wait for more parity (or give up when the block ages out)
		}
		shards.extend(self.blocks[pos].parity.iter().cloned());
		let Ok(rs) = ReedSolomon::new(k, m) else {
			self.blocks.remove(pos);
			return Vec::new();
		};
		if rs.reconstruct_data(&mut shards).is_err() {
			self.blocks.remove(pos);
			return Vec::new();
		}
		let mut out = Vec::new();
		for i in missing {
			if let Some(shard) = &shards[i] {
				let len = u16::from_be_bytes([shard[0], shard[1]]) as usize;
				if len >= 12 && len + 2 <= shard_len {
					let pkt = shard[2..2 + len].to_vec();
					let seq = base.wrapping_add(i as u16);
					self.on_packet(seq, &pkt);
					out.push((seq, pkt));
				}
			}
		}
		self.blocks.remove(pos);
		out
	}

	/// The stream restarted (new sequence base): forget everything.
	pub fn reset(&mut self) {
		self.ring.clear();
		self.blocks.clear();
	}
}

// ── Audio FEC: Reed-Solomon parity over short runs of audio datagrams ──────────────────
//
// The audio stream had no repair at all (hidden-gaps 1.11a): one lost datagram on Wi-Fi was
// a PLC'd (Opus) or hard (L16) gap, and the audio NACK path does not exist (a retransmit is
// too late for a 15 ms queue anyway). Moonlight sends RS(4+2) over 5 ms Opus packets, i.e.
// one block per 20 ms. Here the block also spans ~20 ms whatever the packet length:
// RS(4+2) over the 5 ms L16 packets, RS(2+1) over the 10 ms Opus packets — 50 % parity
// either way (+64 kbit/s on Standard Opus), any one loss per 10 ms repairable with zero
// round trips. Same body as the video's `TAG_FEC_RS` (so `RsFecDecoder` rebuilds it) on its
// own tag: an old client (which would hand a TAG_FEC_RS shard to the VIDEO decoder) never
// sees one, because a host sends audio parity only to a client that asked
// (`StreamReq::audio_fec`).

/// Tag byte: a Reed-Solomon parity shard over a block of audio datagrams follows (body as
/// [`TAG_FEC_RS`], parsed with [`parse_rs_parity`] / [`RsFecDecoder`]).
pub const TAG_AUDIO_FEC: u8 = 0x07;
/// Feature id: the host sends audio parity to a client that asks (`StreamReq::audio_fec`).
pub const FEAT_AUDIO_FEC: &str = "audio_fec";

/// Data + parity shards of one audio block for a payload type: ~20 ms of audio per block.
pub fn audio_fec_shape(payload_type: u8) -> (usize, usize) {
	if payload_type == crate::audio::L16_PAYLOAD_TYPE {
		(4, 2)
	} else {
		(2, 1)
	}
}

/// Host side: groups consecutive audio datagrams (by RTP sequence number, per SSRC and payload
/// type) into blocks of [`audio_fec_shape`] and returns the block's parity datagrams
/// (`[TAG_AUDIO_FEC][…]`, ready to send) when its last packet passes. A sequence gap, a new
/// SSRC or payload type (encoder restart, quality change) drops the open block.
#[derive(Debug, Default)]
pub struct AudioFecEncoder {
	group: Vec<Vec<u8>>,
	base: u16,
	next: Option<u16>,
	stream: Option<(u32, u8)>,
}

impl AudioFecEncoder {
	pub fn new() -> Self {
		Self::default()
	}

	/// One outgoing audio RTP datagram (after it was sent).
	pub fn push(&mut self, rtp: &[u8]) -> Vec<Vec<u8>> {
		if rtp.len() < 12 || rtp.len() > FEC_MAX_PACKET {
			self.group.clear();
			self.next = None;
			return Vec::new();
		}
		let seq = u16::from_be_bytes([rtp[2], rtp[3]]);
		let pt = rtp[1] & 0x7f;
		let ssrc = u32::from_be_bytes([rtp[8], rtp[9], rtp[10], rtp[11]]);
		if self.next != Some(seq) || self.stream != Some((ssrc, pt)) {
			self.group.clear();
		}
		self.stream = Some((ssrc, pt));
		self.next = Some(seq.wrapping_add(1));
		if self.group.is_empty() {
			self.base = seq;
		}
		self.group.push(rtp.to_vec());
		let (k, m) = audio_fec_shape(pt);
		if self.group.len() < k {
			return Vec::new();
		}
		let group = std::mem::take(&mut self.group);
		let refs: Vec<&[u8]> = group.iter().map(|v| v.as_slice()).collect();
		let mut out = rs_parity_frames_m(self.base, &refs, m);
		for f in &mut out {
			f[0] = TAG_AUDIO_FEC;
		}
		out
	}
}

#[cfg(test)]
mod audio_fec_tests {
	use super::*;

	fn rtp(seq: u16, pt: u8, ssrc: u32, len: usize) -> Vec<u8> {
		let mut v = vec![0u8; len];
		v[0] = 0x80;
		v[1] = pt;
		v[2..4].copy_from_slice(&seq.to_be_bytes());
		v[8..12].copy_from_slice(&ssrc.to_be_bytes());
		for (i, b) in v[12..].iter_mut().enumerate() {
			*b = (seq as usize * 7 + i) as u8;
		}
		v
	}

	#[test]
	fn opus_blocks_are_two_plus_one_and_rebuild_a_loss() {
		let mut enc = AudioFecEncoder::new();
		let mut dec = RsFecDecoder::new(64);
		let a = rtp(65535, crate::audio::OPUS_PAYLOAD_TYPE, 9, 160);
		let b = rtp(0, crate::audio::OPUS_PAYLOAD_TYPE, 9, 143); // VBR: sizes differ, seq wraps
		assert!(enc.push(&a).is_empty());
		let par = enc.push(&b);
		assert_eq!(par.len(), 1);
		assert_eq!(par[0][0], TAG_AUDIO_FEC);
		let p = parse_rs_parity(&par[0][1..]).unwrap();
		assert_eq!((p.base_seq, p.k, p.m), (65535, 2, 1));
		// `a` lost: rebuilt from `b` + the parity.
		dec.on_packet(0, &b);
		let got = dec.on_parity(&par[0][1..]);
		assert_eq!(got, vec![(65535, a)]);
	}

	#[test]
	fn l16_blocks_are_four_plus_two_and_rebuild_two_losses() {
		let mut enc = AudioFecEncoder::new();
		let pkts: Vec<Vec<u8>> = (10..14).map(|s| rtp(s, crate::audio::L16_PAYLOAD_TYPE, 1, 972)).collect();
		let mut par = Vec::new();
		for p in &pkts {
			par.extend(enc.push(p));
		}
		assert_eq!(par.len(), 2);
		let mut dec = RsFecDecoder::new(64);
		dec.on_packet(11, &pkts[1]);
		dec.on_packet(13, &pkts[3]);
		assert!(dec.on_parity(&par[0][1..]).is_empty(), "two losses need both shards");
		let got = dec.on_parity(&par[1][1..]);
		assert_eq!(got, vec![(10, pkts[0].clone()), (12, pkts[2].clone())]);
	}

	#[test]
	fn a_gap_or_new_stream_drops_the_open_block() {
		let mut enc = AudioFecEncoder::new();
		let pt = crate::audio::OPUS_PAYLOAD_TYPE;
		assert!(enc.push(&rtp(1, pt, 5, 100)).is_empty());
		// Sequence gap: 1 is dropped, 3 opens a new block.
		assert!(enc.push(&rtp(3, pt, 5, 100)).is_empty());
		let par = enc.push(&rtp(4, pt, 5, 100));
		assert_eq!(parse_rs_parity(&par[0][1..]).unwrap().base_seq, 3);
		// New SSRC (encoder restart) with the next number: no block across the two streams.
		assert!(enc.push(&rtp(5, pt, 6, 100)).is_empty());
		assert!(enc.push(&rtp(6, pt, 7, 100)).is_empty());
		assert_eq!(enc.push(&rtp(7, pt, 7, 100)).len(), 1);
	}

	#[test]
	fn the_tag_parses_as_media() {
		let f = frame(TAG_AUDIO_FEC, &[1, 2, 3]);
		assert_eq!(parse(&f), Some((TAG_AUDIO_FEC, &[1u8, 2, 3][..])));
	}
}

// ── Host send counters (measurement) ───────────────────────────────────────────────────
//
// A field test on a ~10 Mbit/s mobile link showed the host putting ~6× the target on the
// wire (keyframes + parity) — invisible in the logs, so congestion could not be told from
// policing or an MTU problem. The video forwarder counts what it sends per kind; the
// session's stats handler diffs two snapshots per client window, logs them, and uses the
// first-copy packet count to rebuild the client's pre-repair loss
// (`adapt::fec_policy::raw_loss`). Lock-free: the forwarder bumps them per packet.

/// Cumulative per-session send counters of the media-over-session video flow.
#[derive(Debug, Default)]
pub struct MediaSendStats {
	video_pkts: std::sync::atomic::AtomicU64,
	video_bytes: std::sync::atomic::AtomicU64,
	parity_pkts: std::sync::atomic::AtomicU64,
	parity_bytes: std::sync::atomic::AtomicU64,
	rtx_pkts: std::sync::atomic::AtomicU64,
	rtx_bytes: std::sync::atomic::AtomicU64,
}

/// A point-in-time copy of [`MediaSendStats`] (or the difference of two).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaSendSnapshot {
	/// First copies of video RTP datagrams.
	pub video_pkts: u64,
	pub video_bytes: u64,
	/// FEC parity datagrams (XOR or RS).
	pub parity_pkts: u64,
	pub parity_bytes: u64,
	/// NACK retransmits of video datagrams.
	pub rtx_pkts: u64,
	pub rtx_bytes: u64,
}

impl MediaSendStats {
	fn bump(pkts: &std::sync::atomic::AtomicU64, bytes: &std::sync::atomic::AtomicU64, len: usize) {
		use std::sync::atomic::Ordering::Relaxed;
		pkts.fetch_add(1, Relaxed);
		bytes.fetch_add(len as u64, Relaxed);
	}

	/// One first-copy video datagram sent (`len` = session payload bytes).
	pub fn add_video(&self, len: usize) {
		Self::bump(&self.video_pkts, &self.video_bytes, len);
	}

	/// One parity datagram sent.
	pub fn add_parity(&self, len: usize) {
		Self::bump(&self.parity_pkts, &self.parity_bytes, len);
	}

	/// One retransmitted video datagram sent.
	pub fn add_rtx(&self, len: usize) {
		Self::bump(&self.rtx_pkts, &self.rtx_bytes, len);
	}

	pub fn snapshot(&self) -> MediaSendSnapshot {
		use std::sync::atomic::Ordering::Relaxed;
		MediaSendSnapshot {
			video_pkts: self.video_pkts.load(Relaxed),
			video_bytes: self.video_bytes.load(Relaxed),
			parity_pkts: self.parity_pkts.load(Relaxed),
			parity_bytes: self.parity_bytes.load(Relaxed),
			rtx_pkts: self.rtx_pkts.load(Relaxed),
			rtx_bytes: self.rtx_bytes.load(Relaxed),
		}
	}
}

impl MediaSendSnapshot {
	/// What was sent between `earlier` and `self` (saturating: a reset counter reads as 0).
	pub fn since(&self, earlier: &MediaSendSnapshot) -> MediaSendSnapshot {
		MediaSendSnapshot {
			video_pkts: self.video_pkts.saturating_sub(earlier.video_pkts),
			video_bytes: self.video_bytes.saturating_sub(earlier.video_bytes),
			parity_pkts: self.parity_pkts.saturating_sub(earlier.parity_pkts),
			parity_bytes: self.parity_bytes.saturating_sub(earlier.parity_bytes),
			rtx_pkts: self.rtx_pkts.saturating_sub(earlier.rtx_pkts),
			rtx_bytes: self.rtx_bytes.saturating_sub(earlier.rtx_bytes),
		}
	}

	/// Total datagrams.
	pub fn pkts(&self) -> u64 {
		self.video_pkts + self.parity_pkts + self.rtx_pkts
	}

	/// Total bytes.
	pub fn bytes(&self) -> u64 {
		self.video_bytes + self.parity_bytes + self.rtx_bytes
	}
}

#[cfg(test)]
mod send_stats_tests {
	use super::*;

	#[test]
	fn counters_snapshot_and_diff() {
		let s = MediaSendStats::default();
		let a = s.snapshot();
		s.add_video(1200);
		s.add_video(300);
		s.add_parity(1210);
		s.add_rtx(1200);
		let d = s.snapshot().since(&a);
		assert_eq!((d.video_pkts, d.video_bytes), (2, 1500));
		assert_eq!((d.parity_pkts, d.parity_bytes), (1, 1210));
		assert_eq!((d.rtx_pkts, d.rtx_bytes), (1, 1200));
		assert_eq!((d.pkts(), d.bytes()), (4, 3910));
		assert_eq!(a.since(&s.snapshot()), MediaSendSnapshot::default(), "saturates");
	}
}

#[cfg(test)]
mod rs_fec_tests {
	use super::*;

	#[test]
	fn oversized_parity_shards_are_not_buffered() {
		let mut d = RsFecDecoder::default();
		let body = |shard_len: usize| {
			let mut b = vec![0u8, 1, 10, 100, 0];
			b.extend_from_slice(&(shard_len as u16).to_be_bytes());
			b.resize(RS_HDR + shard_len, 0);
			b
		};
		d.on_parity(&body(FEC_MAX_PACKET + 3));
		assert!(d.blocks.is_empty());
		d.on_parity(&body(FEC_MAX_PACKET + 2));
		assert_eq!(d.blocks.len(), 1);
	}

	#[test]
	fn oversized_packets_are_not_remembered() {
		let (mut rs, mut xor) = (RsFecDecoder::default(), FecDecoder::default());
		for (seq, len) in [(1, FEC_MAX_PACKET + 1), (2, FEC_MAX_PACKET), (3, 60_000)] {
			let p = vec![0u8; len];
			rs.on_packet(seq, &p);
			xor.on_packet(seq, &p);
		}
		let seqs = |r: &std::collections::VecDeque<(u16, Vec<u8>)>| r.iter().map(|(s, _)| *s).collect::<Vec<_>>();
		assert_eq!(seqs(&rs.ring), [2]);
		assert_eq!(seqs(&xor.ring), [2]);
	}

	fn rtp(seq: u16, ts: u32, marker: bool, len: usize) -> Vec<u8> {
		let mut v = vec![0x80u8, if marker { 0x80 | 96 } else { 96 }, (seq >> 8) as u8, seq as u8];
		v.extend_from_slice(&ts.to_be_bytes());
		v.extend_from_slice(&[0, 0, 0, 1]);
		v.extend((0..len.saturating_sub(12)).map(|i| (i as u8).wrapping_mul(29).wrapping_add(seq as u8)));
		v
	}

	/// One 10-packet frame at ratio 0.25 → 3 parity; lose 3 packets → all rebuilt.
	#[test]
	fn rebuilds_several_losses_of_one_frame() {
		let mut enc = RsFecEncoder::new(0.25);
		let mut dec = RsFecDecoder::default();
		let pkts: Vec<Vec<u8>> = (0..10u16).map(|i| rtp(500 + i, 9000, i == 9, 900 + (i as usize % 4) * 60)).collect();
		let mut parity = Vec::new();
		for (i, p) in pkts.iter().enumerate() {
			let seq = 500 + i as u16;
			parity.extend(enc.push(seq, p));
			if ![2usize, 5, 7].contains(&i) {
				dec.on_packet(seq, p);
			}
		}
		assert_eq!(parity.len(), 3, "ceil(10 × 0.25) parity shards");
		let mut rebuilt = Vec::new();
		for f in &parity {
			let (tag, body) = parse(f).unwrap();
			assert_eq!(tag, TAG_FEC_RS);
			rebuilt.extend(dec.on_parity(body));
		}
		let mut got: Vec<u16> = rebuilt.iter().map(|(s, _)| *s).collect();
		got.sort();
		assert_eq!(got, vec![502, 505, 507]);
		for (s, p) in rebuilt {
			assert_eq!(p, pkts[(s - 500) as usize], "seq {s} byte-exact");
		}
		assert!((dec.last_ratio() - 0.3).abs() < 1e-6, "3/10 observed");
	}

	#[test]
	fn too_many_losses_wait_for_more_parity_then_give_up_cleanly() {
		let mut enc = RsFecEncoder::new(0.10); // 10 packets → 1 parity
		let mut dec = RsFecDecoder::default();
		let mut parity = Vec::new();
		for i in 0..10u16 {
			let p = rtp(i, 1, i == 9, 500);
			parity.extend(enc.push(i, &p));
			if i != 3 && i != 4 {
				dec.on_packet(i, &p);
			}
		}
		assert_eq!(parity.len(), 1);
		let (_, body) = parse(&parity[0]).unwrap();
		assert!(dec.on_parity(body).is_empty(), "2 lost, 1 parity: not repairable");
		// A complete frame's parity is a no-op.
		let mut enc2 = RsFecEncoder::per_frame(0.10);
		let mut par2 = Vec::new();
		for i in 20..25u16 {
			let p = rtp(i, 2, i == 24, 300);
			par2.extend(enc2.push(i, &p));
			dec.on_packet(i, &p);
		}
		let (_, body) = parse(&par2[0]).unwrap();
		assert!(dec.on_parity(body).is_empty());
	}

	#[test]
	fn frames_close_on_marker_or_timestamp_change_and_gaps_restart() {
		let mut enc = RsFecEncoder::per_frame(0.20);
		// Frame A without a marker (3 pkts), frame B starts → A's parity flushes.
		assert!(enc.push(1, &rtp(1, 100, false, 400)).is_empty());
		assert!(enc.push(2, &rtp(2, 100, false, 400)).is_empty());
		assert!(enc.push(3, &rtp(3, 100, false, 400)).is_empty());
		let out = enc.push(4, &rtp(4, 200, false, 400));
		assert_eq!(out.len(), 1, "frame A flushed on ts change");
		assert_eq!(parse_rs_parity(parse(&out[0]).unwrap().1).unwrap().base_seq, 1);
		// A gap drops the open frame B.
		let out = enc.push(9, &rtp(9, 200, true, 400));
		assert_eq!(out.len(), 1, "only the single packet 9 forms a block");
		assert_eq!(parse_rs_parity(parse(&out[0]).unwrap().1).unwrap().base_seq, 9);
		// ratio 0 → nothing.
		enc.set_ratio(0.0);
		assert!(enc.push(10, &rtp(10, 300, true, 400)).is_empty());
	}

	#[test]
	fn big_frames_split_into_blocks_and_wraparound_works() {
		let mut enc = RsFecEncoder::new(0.10);
		let mut dec = RsFecDecoder::new(2048);
		let start = 65500u16;
		let n = 250u16; // > RS_MAX_DATA → two blocks
		let mut parity = Vec::new();
		for i in 0..n {
			let seq = start.wrapping_add(i);
			let p = rtp(seq, 7, i == n - 1, 1100);
			parity.extend(enc.push(seq, &p));
			if i != 10 && i != 240 {
				dec.on_packet(seq, &p);
			}
		}
		assert!(parity.len() >= 2, "{}", parity.len());
		let mut rebuilt = Vec::new();
		for f in &parity {
			rebuilt.extend(dec.on_parity(parse(f).unwrap().1));
		}
		let mut got: Vec<u16> = rebuilt.iter().map(|(s, _)| *s).collect();
		got.sort();
		assert_eq!(got, vec![start.wrapping_add(240), start.wrapping_add(10)].into_iter().collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>());
	}

	#[test]
	fn junk_is_rejected() {
		assert!(parse_rs_parity(&[0; 5]).is_none());
		assert!(parse_rs_parity(&[0, 1, 0, 1, 0, 0, 4]).is_none(), "k = 0");
		assert!(parse_rs_parity(&[0, 1, 3, 1, 1, 0, 4, 0, 0, 0, 0]).is_none(), "idx ≥ m");
		assert!(rs_parity_frames(0, &[], 0.2).is_empty());
		let mut d = RsFecDecoder::default();
		assert!(d.on_parity(&[1, 2, 3]).is_empty());
	}

	/// 90 kHz ticks per frame at 120 fps.
	const T120: u32 = 750;

	#[test]
	fn small_frames_share_one_block_and_cut_the_parity_packet_rate() {
		let run = |mut enc: RsFecEncoder| -> usize {
			(0..30u16).map(|f| enc.push(100 + f, &rtp(100 + f, f as u32 * T120, true, 300)).len()).sum()
		};
		assert_eq!(run(RsFecEncoder::per_frame(0.15)), 30, "per frame: one parity per one-packet frame (100 %)");
		assert_eq!(run(RsFecEncoder::new(0.15)), 10, "grouped: one parity per three frames");
	}

	/// Multi-frame blocks are ordinary RS blocks of consecutive sequence numbers: the
	/// decoder (unchanged since released clients) repairs them from the packets alone.
	#[test]
	fn grouped_blocks_round_trip_with_losses() {
		// 1-packet frames at 34 %: blocks of 3 frames (⌈1/0.34⌉), 2 parity each → any 2 of 3 lost.
		let mut enc = RsFecEncoder::new(0.34);
		let mut dec = RsFecDecoder::default();
		let lost = [0u16, 1, 4, 5, 6, 8, 11];
		let mut pkts = Vec::new();
		let mut rebuilt = Vec::new();
		for f in 0..12u16 {
			let seq = 1000 + f;
			let p = rtp(seq, 5000 + f as u32 * T120, true, 200 + f as usize * 7);
			let parity = enc.push(seq, &p);
			if !lost.contains(&f) {
				dec.on_packet(seq, &p);
			}
			for par in &parity {
				let (tag, body) = parse(par).unwrap();
				assert_eq!(tag, TAG_FEC_RS);
				let h = parse_rs_parity(body).unwrap();
				assert_eq!((h.k, h.m), (3, 2), "one block = three frames");
				rebuilt.extend(dec.on_parity(body));
			}
			pkts.push(p);
		}
		let mut got: Vec<u16> = rebuilt.iter().map(|(s, _)| s - 1000).collect();
		got.sort();
		assert_eq!(got, lost.to_vec());
		for (s, p) in &rebuilt {
			assert_eq!(p, &pkts[(s - 1000) as usize], "seq {s} byte-exact");
		}
		// 2-packet frames at 25 %: two frames make the 4-packet block worth one parity.
		let mut enc = RsFecEncoder::new(0.25);
		let mut dec = RsFecDecoder::default();
		let mut rebuilt = Vec::new();
		let mut blocks = 0;
		for f in 0..8u16 {
			for j in 0..2u16 {
				let seq = 60_000 + f * 2 + j;
				let p = rtp(seq, f as u32 * T120, j == 1, 900);
				let parity = enc.push(seq, &p);
				if (f * 2 + j) % 4 != 2 {
					dec.on_packet(seq, &p);
				}
				for par in &parity {
					let h = parse_rs_parity(parse(par).unwrap().1).unwrap();
					assert_eq!((h.k, h.m), (4, 1));
					blocks += 1;
					rebuilt.extend(dec.on_parity(parse(par).unwrap().1));
				}
			}
		}
		assert_eq!(blocks, 4);
		let got: Vec<u16> = rebuilt.iter().map(|(s, _)| s - 60_000).collect();
		assert_eq!(got, vec![2, 6, 10, 14]);
	}

	#[test]
	fn parity_credit_keeps_small_blocks_at_the_ratio() {
		// 30 fps one-packet frames (33 ms apart: too far to group) at 25 %: without the credit
		// each frame gets a whole shard (100 %), with it one in four does.
		let run = |mut enc: RsFecEncoder| {
			let mut parity = 0;
			for f in 0..40u16 {
				parity += enc.push(f, &rtp(f, f as u32 * 3000, true, 200)).len();
			}
			parity += enc.flush_pending().len();
			parity
		};
		assert_eq!(run(RsFecEncoder::new(0.25)), 40, "without the credit: one shard per frame");
		let with = run(RsFecEncoder::new(0.25).with_parity_credit());
		assert!((9..=11).contains(&with), "with the credit ≈ 25 %: {with}");
		// Big blocks are unchanged: 8 packets × 25 % = 2 shards either way.
		let mut enc = RsFecEncoder::new(0.25).with_parity_credit();
		let mut n = 0;
		for i in 0..8u16 {
			n += enc.push(i, &rtp(i, 9000, i == 7, 900)).len();
		}
		n += enc.flush_pending().len();
		assert_eq!(n, 2);
	}

	#[test]
	fn grouping_stays_within_the_time_span() {
		// 30 fps: the next frame is 33 ms later — every frame keeps its own block.
		let mut enc = RsFecEncoder::new(0.15);
		let mut ks = Vec::new();
		for f in 0..6u16 {
			for par in enc.push(f, &rtp(f, f as u32 * 3000, true, 300)) {
				ks.push(parse_rs_parity(parse(&par).unwrap().1).unwrap().k);
			}
		}
		assert_eq!(ks, vec![1; 5], "each frame's parity leaves when the next frame starts");
		assert_eq!(enc.flush_pending().len(), 1, "the last one on the idle timer");
		assert!(enc.flush_pending().is_empty(), "nothing held any more");
		// 60 fps: two frames (16.7 ms) fit in the 25 ms span, a third does not.
		let mut enc = RsFecEncoder::new(0.15);
		let mut ks = Vec::new();
		for f in 0..6u16 {
			for par in enc.push(f, &rtp(f, f as u32 * 1500, true, 300)) {
				ks.push(parse_rs_parity(parse(&par).unwrap().1).unwrap().k);
			}
		}
		assert_eq!(ks, vec![2, 2]);
		assert_eq!(enc.flush_pending().len(), 1);
	}

	#[test]
	fn held_frames_survive_a_gap_and_big_frames_are_not_delayed() {
		let mut enc = RsFecEncoder::new(0.15);
		assert!(enc.push(1, &rtp(1, 0, true, 300)).is_empty(), "small frame held");
		let out = enc.push(5, &rtp(5, T120, true, 300));
		assert_eq!(out.len(), 1, "a gap flushes the complete held frame");
		assert_eq!(parse_rs_parity(parse(&out[0]).unwrap().1).unwrap().base_seq, 1);
		// An open (incomplete) frame is not flushed by the idle timer.
		let mut enc = RsFecEncoder::new(0.15);
		assert!(enc.push(1, &rtp(1, 0, false, 900)).is_empty());
		assert!(enc.flush_pending().is_empty());
		// A big frame closes at its own marker, as before.
		let mut enc = RsFecEncoder::new(0.15);
		for i in 0..9u16 {
			assert!(enc.push(i, &rtp(i, 0, false, 1100)).is_empty());
		}
		let out = enc.push(9, &rtp(9, 0, true, 1100));
		assert_eq!(out.len(), 2, "10 packets × 15 % → 2 parity at the marker");
		// A small frame held, then a big one inside the span: one block covers both.
		let mut enc = RsFecEncoder::new(0.15);
		assert!(enc.push(20, &rtp(20, 0, true, 300)).is_empty());
		let mut out = Vec::new();
		for i in 0..10u16 {
			out.extend(enc.push(21 + i, &rtp(21 + i, T120, i == 9, 1100)));
		}
		let h = parse_rs_parity(parse(&out[0]).unwrap().1).unwrap();
		assert_eq!((h.base_seq, h.k), (20, 11));
	}
}
