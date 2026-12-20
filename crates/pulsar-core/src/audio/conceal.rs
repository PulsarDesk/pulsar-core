//! Client side: what to play for audio packets [`AudioRepair`](super::AudioRepair) gave up on
//! ([`Repaired::Lost`](super::Repaired::Lost)), plus the small PCM helpers the players share
//! (L16 decode, halving, switch fades).

use super::L16_PAYLOAD_TYPE;

/// Lost packets in a row a player conceals (≈50 ms at the host's 10 ms Opus frames). A longer
/// gap is an outage: concealing it would only add latency, so the decoder restarts instead.
pub const MAX_CONCEAL: u16 = 5;

/// Fade length on a switch, frames (5 ms at 48 kHz).
pub const FADE_FRAMES: usize = 240;

/// What to do for `n` lost packets in a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConcealPlan {
	/// Codec concealment (Opus PLC), once per lost packet.
	Conceal(u16),
	/// Uncompressed audio has no codec PLC: replay the last packet, halved each time, so a
	/// lost one is a dip rather than a hard gap ([`halve_f32`] / [`halve_l16`]).
	ReplayL16(u16),
	/// An outage (more than `max` lost): restart the decoder, conceal nothing.
	Reset,
}

impl ConcealPlan {
	/// The plan for `lost` packets in a row, after a packet of payload type `last_pt` played.
	/// More than `max` ([`MAX_CONCEAL`] on the desktop player) is an outage.
	pub fn for_loss(lost: u16, last_pt: u8, max: u16) -> Self {
		if lost > max {
			ConcealPlan::Reset
		} else if last_pt == L16_PAYLOAD_TYPE {
			ConcealPlan::ReplayL16(lost)
		} else {
			ConcealPlan::Conceal(lost)
		}
	}
}

/// Decode an L16 payload (16-bit big-endian, interleaved, `channels` per frame) into `out`;
/// returns whole frames.
pub fn l16_to_f32(payload: &[u8], out: &mut [f32], channels: usize) -> usize {
	let n = (payload.len() / 2).min(out.len()) / channels * channels;
	for (o, b) in out[..n].iter_mut().zip(payload.chunks_exact(2)) {
		*o = i16::from_be_bytes([b[0], b[1]]) as f32 / 32768.0;
	}
	n / channels
}

/// Halve an L16 payload (16-bit big-endian samples) in place: the concealment of a lost packet.
pub fn halve_l16(pcm: &mut [u8]) {
	for b in pcm.chunks_exact_mut(2) {
		let v = i16::from_be_bytes([b[0], b[1]]) / 2;
		b.copy_from_slice(&v.to_be_bytes());
	}
}

/// Halve decoded samples in place: the concealment of a lost L16 packet.
pub fn halve_f32(pcm: &mut [f32]) {
	for x in pcm.iter_mut() {
		*x *= 0.5;
	}
}

/// Scale the first [`FADE_FRAMES`] frames up from 0 (`up`) or the whole packet's tail down
/// (interleaved, `channels` per frame).
pub fn fade(pcm: &mut [f32], channels: usize, up: bool) {
	let frames = pcm.len() / channels;
	let n = FADE_FRAMES.min(frames);
	if up {
		for i in 0..n {
			let g = i as f32 / n as f32;
			for c in 0..channels {
				pcm[i * channels + c] *= g;
			}
		}
	} else {
		let start = frames - n;
		for i in 0..n {
			let g = 1.0 - (i + 1) as f32 / n as f32;
			for c in 0..channels {
				pcm[(start + i) * channels + c] *= g;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::audio::OPUS_PAYLOAD_TYPE;

	#[test]
	fn a_short_loss_is_concealed_by_its_codec_and_a_long_one_resets() {
		assert_eq!(ConcealPlan::for_loss(1, OPUS_PAYLOAD_TYPE, MAX_CONCEAL), ConcealPlan::Conceal(1));
		assert_eq!(ConcealPlan::for_loss(5, OPUS_PAYLOAD_TYPE, MAX_CONCEAL), ConcealPlan::Conceal(5));
		assert_eq!(ConcealPlan::for_loss(6, OPUS_PAYLOAD_TYPE, MAX_CONCEAL), ConcealPlan::Reset);
		assert_eq!(ConcealPlan::for_loss(3, L16_PAYLOAD_TYPE, MAX_CONCEAL), ConcealPlan::ReplayL16(3));
		assert_eq!(ConcealPlan::for_loss(6, L16_PAYLOAD_TYPE, MAX_CONCEAL), ConcealPlan::Reset);
	}

	#[test]
	fn fades_ramp_in_and_out() {
		const CHANNELS: usize = 2;
		let mut a = vec![1.0f32; 480 * CHANNELS];
		fade(&mut a, CHANNELS, true);
		assert_eq!((a[0], a[1]), (0.0, 0.0));
		assert!(a[(FADE_FRAMES / 2) * CHANNELS] > 0.4 && a[(FADE_FRAMES / 2) * CHANNELS] < 0.6);
		assert_eq!(a[FADE_FRAMES * CHANNELS], 1.0);
		let mut b = vec![1.0f32; 480 * CHANNELS];
		fade(&mut b, CHANNELS, false);
		assert_eq!(b[0], 1.0);
		assert_eq!(*b.last().unwrap(), 0.0);
		// Shorter than the fade: the whole packet ramps.
		let mut c = vec![1.0f32; 10 * CHANNELS];
		fade(&mut c, CHANNELS, false);
		assert_eq!(c[c.len() - 1], 0.0);
		assert!(c[0] > 0.8);
	}

	#[test]
	fn l16_decodes_to_floats_and_halves() {
		let payload = [0x40, 0x00, 0xc0, 0x00, 0x7f, 0xff, 0x80, 0x00];
		let mut out = [0f32; 8];
		assert_eq!(l16_to_f32(&payload, &mut out, 2), 2, "two stereo frames");
		assert_eq!(&out[..4], &[0.5, -0.5, 32767.0 / 32768.0, -1.0]);
		// A trailing odd byte or half frame is dropped, never read past.
		assert_eq!(l16_to_f32(&payload[..5], &mut out, 2), 1);
		let mut l16 = [0x40, 0x00, 0xC0, 0x00];
		halve_l16(&mut l16);
		assert_eq!(l16, [0x20, 0x00, 0xE0, 0x00]);
		let mut f = [0.5f32, -1.0];
		halve_f32(&mut f);
		assert_eq!(f, [0.25, -0.5]);
	}
}
