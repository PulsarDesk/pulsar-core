//! Pad speaker audio over Bluetooth: framing before the Opus encoder (which lives in the
//! apps, like every codec).
//!
//! The pad plays one 10 ms Opus frame (48 kHz stereo CELT, CBR 160 kbit/s = 200 B) per
//! 10.667 ms haptics slot. ZerkSense5 and DS5Dongle therefore squeeze every 512 input
//! frames into 480 (16:15) before encoding; this compresses the content by 6.25 % and
//! is the accepted behaviour of every known implementation.

/// Input stereo frames per haptics slot (10.667 ms at 48 kHz).
pub const IN_FRAMES: usize = 512;
/// Stereo frames in one 10 ms Opus frame at 48 kHz.
pub const OUT_FRAMES: usize = 480;
/// Opus bitrate that yields exactly 200 bytes per 10 ms frame.
pub const OPUS_BITRATE: i32 = 160_000;

/// 48 kHz stereo f32 in, 480-frame blocks (interleaved L, R) out, one per 512 frames in.
#[derive(Debug, Default)]
pub struct SpeakerFramer {
	pending: Vec<f32>,
}

impl SpeakerFramer {
	/// Feed interleaved stereo samples; each complete block (960 f32) goes to `out`.
	pub fn push(&mut self, stereo: &[f32], out: &mut Vec<Vec<f32>>) {
		self.pending.extend_from_slice(stereo);
		while self.pending.len() >= IN_FRAMES * 2 {
			let block: Vec<f32> = self.pending.drain(..IN_FRAMES * 2).collect();
			out.push(squeeze(&block));
		}
	}
}

/// Linear-interpolate 512 stereo frames down to 480 at a constant step of 512/480 (16/15).
/// Output frame `i` samples input position `i * 16/15`, so the last one (510.93) still sits
/// inside the block and the next block starts exactly one step later (512): the spacing is
/// the same inside a block and across blocks. (Pinning both ends, a step of 511/479, made
/// every block boundary a 1.0-frame step among 1.067 ones: a timing jitter at 93.75 Hz that
/// is heard as a buzz on high notes.)
fn squeeze(block: &[f32]) -> Vec<f32> {
	let mut o = Vec::with_capacity(OUT_FRAMES * 2);
	for i in 0..OUT_FRAMES {
		// Exact in integers: position = i * 512 / 480.
		let num = i * IN_FRAMES;
		let a = num / OUT_FRAMES;
		let t = (num % OUT_FRAMES) as f32 / OUT_FRAMES as f32;
		let b = (a + 1).min(IN_FRAMES - 1);
		for c in 0..2 {
			o.push(block[a * 2 + c] * (1.0 - t) + block[b * 2 + c] * t);
		}
	}
	o
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn one_block_per_512_frames() {
		let mut f = SpeakerFramer::default();
		let mut out = Vec::new();
		let input: Vec<f32> = (0..IN_FRAMES)
			.flat_map(|i| [i as f32, -(i as f32)])
			.collect();
		f.push(&input[..1000], &mut out);
		assert!(out.is_empty());
		f.push(&input[1000..], &mut out);
		assert_eq!(out.len(), 1);
		let b = &out[0];
		assert_eq!(b.len(), OUT_FRAMES * 2);
		assert_eq!((b[0], b[1]), (0.0, 0.0));
		assert!(b.windows(2).step_by(2).all(|w| w[0] >= 0.0 && w[1] <= 0.0));
	}

	#[test]
	fn the_step_is_the_same_across_blocks() {
		// A ramp over three blocks: every output step must be 16/15 input frames, also
		// from the last frame of one block to the first of the next.
		let mut f = SpeakerFramer::default();
		let mut out = Vec::new();
		let input: Vec<f32> = (0..IN_FRAMES * 3)
			.flat_map(|i| [i as f32, i as f32])
			.collect();
		f.push(&input, &mut out);
		assert_eq!(out.len(), 3);
		let left: Vec<f32> = out.iter().flat_map(|b| b.iter().step_by(2).copied()).collect();
		let step = IN_FRAMES as f32 / OUT_FRAMES as f32;
		for w in left.windows(2) {
			assert!((w[1] - w[0] - step).abs() < 1e-3, "step {} != {step}", w[1] - w[0]);
		}
	}
}
