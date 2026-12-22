//! Synthetic RTP media: every packet describes itself (frame, index, count) and carries a
//! payload derived from that, so the receiver can prove it arrived whole, whatever repaired it.

use crate::world::Rng;

pub const VIDEO_PT: u8 = 96;
pub const AUDIO_PT: u8 = 97;
/// Media bytes per video packet (the RTP packet stays under `media::RTP_MAX_PACKET`).
pub const CHUNK: usize = 1100;
const RTP: usize = 12;
const HEAD: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tag {
	pub frame: u32,
	pub idx: u16,
	pub count: u16,
	pub key: bool,
}

fn fill(tag: &Tag, pt: u8, len: usize) -> Vec<u8> {
	let mut rng = Rng::new((tag.frame as u64) << 32 | (tag.idx as u64) << 8 | pt as u64);
	let mut out = Vec::with_capacity(len + 8);
	while out.len() < len {
		out.extend_from_slice(&rng.next().to_le_bytes());
	}
	out.truncate(len);
	out
}

/// One RTP packet with `len` patterned bytes behind the self-description.
pub fn packet(pt: u8, seq: u16, ts: u32, ssrc: u32, tag: Tag, len: usize) -> Vec<u8> {
	let last = tag.idx + 1 == tag.count;
	let mut p = Vec::with_capacity(RTP + HEAD + len);
	p.extend_from_slice(&[0x80, pt | if last { 0x80 } else { 0 }]);
	p.extend_from_slice(&seq.to_be_bytes());
	p.extend_from_slice(&ts.to_be_bytes());
	p.extend_from_slice(&ssrc.to_be_bytes());
	p.extend_from_slice(&tag.frame.to_be_bytes());
	p.extend_from_slice(&tag.idx.to_be_bytes());
	p.extend_from_slice(&tag.count.to_be_bytes());
	p.push(tag.key as u8);
	p.extend_from_slice(&fill(&tag, pt, len));
	p
}

/// The packet's description, or `None` if any byte of it is not what the host sent.
pub fn verify(rtp: &[u8]) -> Option<Tag> {
	if rtp.len() < RTP + HEAD || rtp[0] != 0x80 {
		return None;
	}
	let b = &rtp[RTP..];
	let tag = Tag {
		frame: u32::from_be_bytes(b[0..4].try_into().unwrap()),
		idx: u16::from_be_bytes(b[4..6].try_into().unwrap()),
		count: u16::from_be_bytes(b[6..8].try_into().unwrap()),
		key: b[8] == 1,
	};
	let marker = rtp[1] & 0x80 != 0;
	let whole = marker == (tag.idx + 1 == tag.count)
		&& b[HEAD..] == fill(&tag, rtp[1] & 0x7f, b.len() - HEAD)[..];
	(whole && b[8] <= 1).then_some(tag)
}
