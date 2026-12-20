//! Look-ahead peak limiter for captured host audio, before it is encoded.
//!
//! A host captures the mix BEFORE the OS audio engine's own limiter (Windows process
//! loopback; a console's raw PCM likewise), so overlapping loud effects — game menu clicks —
//! go well past full scale. The Opus decoder's output, the L16 packing and the client's
//! device conversion then clip them hard: an audible crackle on every transient while quieter
//! music stays clean (measured 2026-12-20: lowering the game's SFX volume made it go away).
//!
//! An instant-attack limiter (gain cut on the very sample that overshoots) only halved it: a
//! gain that drops within a waveform cycle is itself distortion. This one looks
//! [`LOOKAHEAD_MS`] ahead (that much added latency): the required gain is taken as the minimum
//! over the look-ahead window and then averaged over the same window, so the gain ramps down
//! smoothly BEFORE a peak and still never lets a sample past [`Limiter::CEILING`] (each
//! averaged value covers only minima that include the sample's own requirement). The release
//! is a slow exponential, so the gain never pumps within a cycle.
//!
//! Stereo-linked (any channel count). Audio under the ceiling passes unchanged, only delayed.

use std::collections::VecDeque;

/// Look-ahead (and added latency).
pub const LOOKAHEAD_MS: f32 = 2.0;

/// See the module docs.
#[derive(Debug, Clone)]
pub struct Limiter {
	channels: usize,
	/// Look-ahead in frames (≥ 1).
	len: usize,
	release: f32,
	/// Released required gain (`≤` the instantaneous requirement).
	env: f32,
	/// Audio delayed by `len - 1` frames (interleaved).
	delay: VecDeque<f32>,
	/// Monotonic deque for the sliding minimum of `env`: (frame index, value).
	mins: VecDeque<(u64, f32)>,
	/// The last `len` sliding minima, and their sum (the box average).
	ring: VecDeque<f32>,
	sum: f64,
	frame: u64,
}

impl Limiter {
	/// Highest output peak: −1 dBFS, headroom for the Opus decoder's overshoot.
	pub const CEILING: f32 = 0.89;
	/// Release time constant.
	const RELEASE_S: f32 = 0.080;

	/// A limiter for interleaved audio with `channels` channels at `rate` Hz.
	pub fn new(channels: usize, rate: u32) -> Self {
		let channels = channels.max(1);
		let rate = rate.max(1);
		let len = ((LOOKAHEAD_MS / 1000.0 * rate as f32).round() as usize).max(1);
		Self {
			channels,
			len,
			release: 1.0 / (Self::RELEASE_S * rate as f32),
			env: 1.0,
			delay: std::iter::repeat_n(0.0, (len - 1) * channels).collect(),
			mins: VecDeque::with_capacity(len + 1),
			ring: std::iter::repeat_n(1.0, len).collect(),
			sum: len as f64,
			frame: 0,
		}
	}

	/// Frames of added latency.
	pub fn latency_frames(&self) -> usize {
		self.len - 1
	}

	/// Limit interleaved samples in place; the output is the input delayed by
	/// [`Limiter::latency_frames`] (a trailing partial frame is left as is).
	pub fn process(&mut self, pcm: &mut [f32]) {
		let len = self.len as u64;
		for fr in pcm.chunks_exact_mut(self.channels) {
			let peak = fr.iter().fold(0f32, |m, v| m.max(v.abs()));
			let need = if peak > Self::CEILING { Self::CEILING / peak } else { 1.0 };
			self.env = need.min(self.env + (1.0 - self.env) * self.release);
			// Sliding minimum over the last `len` envelope values.
			while self.mins.back().is_some_and(|&(_, v)| v >= self.env) {
				self.mins.pop_back();
			}
			self.mins.push_back((self.frame, self.env));
			while self.mins.front().is_some_and(|&(i, _)| i + len <= self.frame) {
				self.mins.pop_front();
			}
			let m = self.mins.front().map_or(1.0, |&(_, v)| v);
			// Box average of the last `len` minima.
			self.sum += m as f64 - self.ring.pop_front().unwrap_or(1.0) as f64;
			self.ring.push_back(m);
			let gain = (self.sum / len as f64).min(1.0) as f32;
			self.frame += 1;
			// Delay line: the frame leaving now is the one this gain was computed for.
			self.delay.extend(fr.iter().copied());
			for s in fr.iter_mut() {
				*s = self.delay.pop_front().unwrap_or(0.0) * gain;
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn run(l: &mut Limiter, mut pcm: Vec<f32>) -> Vec<f32> {
		l.process(&mut pcm);
		pcm
	}

	#[test]
	fn quiet_audio_passes_unchanged_only_delayed() {
		let mut l = Limiter::new(2, 48_000);
		let d = l.latency_frames() * 2;
		let input: Vec<f32> = (0..2000).map(|i| 0.5 * (i as f32 * 0.01).sin()).collect();
		let out = run(&mut l, input.clone());
		assert!(out[..d].iter().all(|&v| v == 0.0));
		assert_eq!(&out[d..], &input[..input.len() - d]);
	}

	#[test]
	fn loud_peaks_stay_under_the_ceiling_and_the_gain_recovers_smoothly() {
		let mut l = Limiter::new(2, 48_000);
		// A 3× overshoot with sharp onsets, then quiet audio.
		let mut input: Vec<f32> = (0..9600).map(|i| 3.0 * ((i / 2) as f32 * 0.37).sin()).collect();
		input.extend(std::iter::repeat_n(0.1f32, 2 * 48_000));
		let out = run(&mut l, input);
		assert!(out.iter().all(|v| v.abs() <= Limiter::CEILING + 1e-5), "peak over the ceiling");
		// The gain never steps up within the release: consecutive quiet samples rise slowly.
		let tail = &out[9600 + 400..9600 + 2000];
		assert!(tail.windows(2).all(|w| w[1] >= w[0] - 1e-7 && w[1] - w[0] < 0.01));
		assert!((out[out.len() - 1] - 0.1).abs() < 1e-3, "released after a second");
	}

	#[test]
	fn the_gain_ramps_down_before_a_lone_peak() {
		let mut l = Limiter::new(1, 48_000);
		let mut input = vec![0.5f32; 400];
		input[300] = 1.78; // needs gain 0.5
		let out = run(&mut l, input);
		let p = 300 + l.latency_frames();
		assert!((out[p] - Limiter::CEILING).abs() < 1e-3 || out[p] < Limiter::CEILING);
		// Samples just before the peak are already reduced (look-ahead), the earlier ones not.
		assert!(out[p - 10] < 0.5);
		assert!((out[p - 200] - 0.5).abs() < 1e-6);
	}

	#[test]
	fn channels_are_linked() {
		let mut l = Limiter::new(2, 48_000);
		let mut input = vec![0.0f32; 2 * 400];
		input[2 * 200] = 1.78;
		input[2 * 200 + 1] = 0.4;
		let out = run(&mut l, input);
		let p = 2 * (200 + l.latency_frames());
		assert!(out[p] <= Limiter::CEILING + 1e-5);
		assert!(out[p + 1] < 0.4 * 0.6, "the quiet channel follows the same gain");
	}
}
