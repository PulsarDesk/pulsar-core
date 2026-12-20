//! Client side: which [`AudioQuality`] to ask the host for. Shared by every client so "Auto"
//! and a Settings pick mean the same thing on each.

use super::{AudioQuality, ChannelLayout};
use crate::netpath::PathClass;

/// "Otomatik" audio quality: the highest the path carries. Raw (~1.6 Mbit/s, no concealment to
/// speak of) only on a LAN the probe measured with plenty of room and a host that can send it;
/// High Opus (320 kb/s) once the probe saw a few Mbit/s — or on a LAN without a probe (older
/// host); Standard (128 kb/s) otherwise.
///
/// Never Raw when this client reaches the host over Wi-Fi (`wifi`): L16 has no codec
/// concealment, and Wi-Fi loses and reorders in bursts (hidden-gaps 1.11a). The user can still
/// pick "raw" by hand.
pub fn auto_quality(probe_kbps: Option<u32>, path: PathClass, host_raw: bool, wifi: bool) -> AudioQuality {
	match probe_kbps {
		Some(k) if host_raw && !wifi && path == PathClass::Lan && k >= 15_000 => AudioQuality::Raw,
		Some(k) if k >= 3_000 => AudioQuality::High,
		None if path == PathClass::Lan => AudioQuality::High,
		_ => AudioQuality::Standard,
	}
}

/// A Settings / session-menu preference → what to ask the host for. `raw` falls back to High on
/// a host that can't send it; anything else (incl. `auto`) takes the [`auto_quality`] pick.
pub fn quality_for(pref: &str, auto: AudioQuality, host_raw: bool) -> AudioQuality {
	match pref {
		"standard" => AudioQuality::Standard,
		"high" => AudioQuality::High,
		"raw" if host_raw => AudioQuality::Raw,
		"raw" => AudioQuality::High,
		_ => auto,
	}
}

/// The audio quality to ask for: uncompressed (`Raw`) is stereo only and needs a host that
/// advertises it; otherwise the best Opus (`High`) is asked for instead.
pub fn raw_guard(asked: AudioQuality, layout: ChannelLayout, host_raw: bool) -> AudioQuality {
	match asked {
		AudioQuality::Raw if !host_raw || layout != ChannelLayout::Stereo => AudioQuality::High,
		q => q,
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use AudioQuality::{High, Raw, Standard};

	#[test]
	fn auto_quality_is_raw_only_on_a_roomy_lan_with_a_raw_host() {
		assert_eq!(auto_quality(Some(18_920), PathClass::Lan, true, false), Raw);
		// Wi-Fi: never Raw automatically.
		assert_eq!(auto_quality(Some(18_920), PathClass::Lan, true, true), High);
		// A host without Raw, or a non-LAN path: High.
		assert_eq!(auto_quality(Some(18_920), PathClass::Lan, false, false), High);
		assert_eq!(auto_quality(Some(18_920), PathClass::Wan, true, false), High);
		assert_eq!(auto_quality(Some(9_000), PathClass::Lan, true, false), High);
		assert_eq!(auto_quality(Some(2_000), PathClass::Relay, true, false), Standard);
		assert_eq!(auto_quality(Some(2_000), PathClass::Lan, true, false), Standard);
		// No probe (older host): a LAN still gets High.
		assert_eq!(auto_quality(None, PathClass::Lan, false, false), High);
		assert_eq!(auto_quality(None, PathClass::Relay, false, false), Standard);
	}

	#[test]
	fn a_pick_overrides_auto_and_raw_needs_the_host() {
		assert_eq!(quality_for("auto", Raw, true), Raw);
		assert_eq!(quality_for("standard", Raw, true), Standard);
		assert_eq!(quality_for("high", Standard, true), High);
		assert_eq!(quality_for("raw", Standard, true), Raw);
		assert_eq!(quality_for("raw", Standard, false), High);
		assert_eq!(quality_for("???", High, true), High);
	}

	#[test]
	fn raw_is_stereo_only_and_needs_the_host() {
		assert_eq!(raw_guard(Raw, ChannelLayout::Stereo, true), Raw);
		assert_eq!(raw_guard(Raw, ChannelLayout::Stereo, false), High);
		assert_eq!(raw_guard(Raw, ChannelLayout::Surround51, true), High, "surround is Opus only");
		assert_eq!(raw_guard(Raw, ChannelLayout::Surround71, true), High);
		assert_eq!(raw_guard(Standard, ChannelLayout::Surround71, true), Standard);
		assert_eq!(raw_guard(High, ChannelLayout::Stereo, false), High);
	}
}
