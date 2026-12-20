//! Client side: the volume curve of Pulsar's own level controls (the master volume, a
//! DualSense headset bar), a click-free gain ramp and the soft limiter of a boosted mix.
//!
//! Not [`Limiter`](super::Limiter): that one looks ahead (added latency) and keeps state per
//! stream; a boosted block here only needs its peaks bent under full scale, sample by sample.

/// Range of a volume bar: 1 % = -40 dB, 100 % = 0 dB, 0 % = mute.
pub const RANGE_DB: f32 = 40.0;
/// Highest level with boost on: 200 % = twice the amplitude (+6 dB), soft-limited.
pub const MAX_BOOST_VOLUME: u8 = 200;
/// Where the soft limiter of a boosted mix starts bending (below it a boost is a plain gain).
pub const LIMIT_KNEE: f32 = 0.8;

/// Linear gain for a volume level: 0 = mute, 1..=100 spans -40..0 dB (even steps for the
/// ear, unlike a linear bar where the top half barely changes anything); boost levels
/// 101..=200 go linearly from 1.0 to 2.0 (+6 dB), soft-limited in [`ramp_gain`].
pub fn volume_gain(volume: u8) -> f32 {
	match volume.min(MAX_BOOST_VOLUME) {
		0 => 0.0,
		100 => 1.0,
		v if v > 100 => 1.0 + (v - 100) as f32 / 100.0,
		v => 10f32.powf((v as f32 - 100.0) / 99.0 * RANGE_DB / 20.0),
	}
}

/// Scale an interleaved stereo block, ramping linearly from `from` to `to` across it.
pub fn ramp_gain(pcm: &mut [f32], from: f32, to: f32) {
	let frames = pcm.len() / 2;
	if frames == 0 || (from == 1.0 && to == 1.0) {
		return;
	}
	let boosted = from > 1.0 || to > 1.0;
	for (i, fr) in pcm.chunks_exact_mut(2).enumerate() {
		let g = from + (to - from) * (i + 1) as f32 / frames as f32;
		fr[0] *= g;
		fr[1] *= g;
		if boosted {
			fr[0] = soft_limit(fr[0]);
			fr[1] = soft_limit(fr[1]);
		}
	}
}

/// A boosted sample kept under full scale without a hard clip: unchanged up to
/// [`LIMIT_KNEE`], then bent smoothly towards 1.0.
pub fn soft_limit(x: f32) -> f32 {
	let a = x.abs();
	if a <= LIMIT_KNEE {
		return x;
	}
	let room = 1.0 - LIMIT_KNEE;
	(LIMIT_KNEE + room * ((a - LIMIT_KNEE) / room).tanh()).copysign(x)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn gain_curve_and_ramp() {
		assert_eq!(volume_gain(0), 0.0);
		assert_eq!(volume_gain(100), 1.0);
		assert_eq!(volume_gain(200), 2.0, "boost: twice the amplitude");
		assert_eq!(volume_gain(250), 2.0, "clamped");
		assert!((100..200).all(|v| volume_gain(v) < volume_gain(v + 1)));
		assert!((20.0 * volume_gain(1).log10() + 40.0).abs() < 0.01, "1 % = -40 dB");
		let mid = 20.0 * volume_gain(50).log10();
		assert!((-21.0..-19.0).contains(&mid), "50 % ≈ -20 dB ({mid})");
		assert!((1..100).all(|v| volume_gain(v) < volume_gain(v + 1)));
		let mut b = vec![1.0f32; 8];
		ramp_gain(&mut b, 1.0, 0.0);
		assert_eq!(b[7], 0.0);
		assert!(b[0] > 0.7, "ramped, not a step");
		let mut u = vec![0.3f32; 4];
		ramp_gain(&mut u, 1.0, 1.0);
		assert_eq!(u, vec![0.3; 4]);
		// Boosted: quiet samples are a plain gain, loud ones are bent under full scale.
		let mut q = vec![0.2f32, -0.2];
		ramp_gain(&mut q, 2.0, 2.0);
		assert_eq!(q, vec![0.4, -0.4]);
		let mut l = vec![0.9f32, -0.9];
		ramp_gain(&mut l, 2.0, 2.0);
		assert!(l[0] > 0.8 && l[0] < 1.0 && l[1] == -l[0], "soft-limited: {l:?}");
	}
}
