//! The client's session codec pick against the host's negotiated set (moved from the desktop
//! client). Pure: the app passes the requested codec (`"auto"` / empty or a wire id), the host's
//! set, the codecs it decodes in hardware and the ones it shows in 4:4:4.
//!
//! The quality order is AV1 > HEVC > H.264. Other clients (mobile, PS5) still pick their own
//! way; see the core-move plan before switching them (their preferences differ on purpose).

/// The codec to actually stream for a requested one against the negotiated set. "auto" (or
/// empty) picks by quality (av1 > h265 > h264) among the codecs this client decodes in
/// hardware (`hw`) first, then among the whole set: a software decode of a "better" codec
/// costs more decode latency (and drops frames at high fps) than a hardware decode of an
/// older one. An empty `hw` (software-only box, no probe) leaves the plain order. An explicit codec outside the set (the host
/// can't encode it, or this client can't decode the host's bitstream for it) degrades to that
/// pick: honoring it verbatim puts one codec in the renderer's SDP and another on the wire →
/// the decoder consumes AUs forever without a frame (permanent black). `forced` (the desktop's
/// `PULSAR_FORCE_CODEC`) bypasses the clamp for testing. An EMPTY set means we learned nothing
/// (caps timed out / old host), not "nothing is supported" — the request is honored and the
/// host degrades it.
pub fn resolve_codec(requested: &str, allowed: &[String], hw: &[String], forced: bool) -> String {
	let auto_pick = || {
		const ORDER: [&str; 3] = ["av1", "h265", "h264"];
		let in_set = |c: &&str| allowed.iter().any(|a| a == *c);
		ORDER
			.iter()
			.find(|c| in_set(c) && hw.iter().any(|h| h == **c))
			.or_else(|| ORDER.iter().find(|c| in_set(c)))
			.map(|c| c.to_string())
			.unwrap_or_else(|| "h264".to_string())
	};
	if requested.is_empty() || requested == "auto" {
		auto_pick()
	} else if !forced && !allowed.is_empty() && !allowed.iter().any(|a| a == requested) {
		let picked = auto_pick();
		tracing::warn!(requested, ?allowed, %picked, "requested codec not in negotiated set — degraded");
		picked
	} else {
		requested.to_string()
	}
}

/// The session codec: [`resolve_codec`], except that with 4:4:4 wanted an "auto" pick is made
/// among the codecs the renderer shows in 4:4:4 first — "auto" goes best-first (AV1 > HEVC >
/// H.264), and an AV1 pick would stream 4:2:0 although HEVC 4:4:4 was there.
pub fn pick_codec(
	requested: &str,
	allowed: &[String],
	hw: &[String],
	decode_yuv444: &[String],
	yuv444_wanted: bool,
	forced: bool,
) -> String {
	if yuv444_wanted && (requested.is_empty() || requested == "auto") {
		let both: Vec<String> = allowed.iter().filter(|c| decode_yuv444.contains(c)).cloned().collect();
		if !both.is_empty() {
			return resolve_codec("auto", &both, hw, forced);
		}
	}
	resolve_codec(requested, allowed, hw, forced)
}

#[cfg(test)]
mod tests {
	use super::{pick_codec, resolve_codec as resolve};

	fn set(v: &[&str]) -> Vec<String> {
		v.iter().map(|s| s.to_string()).collect()
	}

	fn resolve_codec(requested: &str, allowed: &[String], hw: &[String]) -> String {
		resolve(requested, allowed, hw, false)
	}

	#[test]
	fn yuv444_auto_prefers_a_444_codec() {
		let all = set(&["h264", "h265", "av1"]);
		// Not wanted: the normal best-first pick.
		assert_eq!(pick_codec("auto", &all, &[], &set(&["h265"]), false, false), "av1");
		// Wanted: HEVC 4:4:4 beats AV1 4:2:0.
		assert_eq!(pick_codec("auto", &all, &[], &set(&["h265"]), true, false), "h265");
		assert_eq!(pick_codec("", &all, &[], &set(&["h264", "h265"]), true, false), "h265");
		// Nothing decodes 4:4:4: the normal order.
		assert_eq!(pick_codec("auto", &all, &[], &[], true, false), "av1");
		// A codec picked by name stays.
		assert_eq!(pick_codec("h264", &all, &[], &set(&["h265"]), true, false), "h264");
	}

	#[test]
	fn auto_picks_the_best_negotiated_codec() {
		let none = set(&[]);
		assert_eq!(resolve_codec("auto", &set(&["h264", "h265"]), &none), "h265");
		assert_eq!(resolve_codec("", &set(&["h264"]), &none), "h264");
		assert_eq!(resolve_codec("auto", &set(&[]), &none), "h264");
	}

	#[test]
	fn auto_prefers_a_hardware_decoded_codec() {
		// The gaming PC as client: AV1 decodes in software, H.264/HEVC in hardware.
		let all = set(&["av1", "h265", "h264"]);
		assert_eq!(resolve_codec("auto", &all, &set(&["h264", "h265"])), "h265");
		assert_eq!(resolve_codec("auto", &all, &set(&["h264"])), "h264");
		assert_eq!(resolve_codec("auto", &all, &set(&["av1", "h265", "h264"])), "av1");
		// A hw codec the host cannot send does not count: the plain order applies.
		assert_eq!(resolve_codec("auto", &set(&["h265", "h264"]), &set(&["av1"])), "h265");
		// No hardware decoder at all: the plain quality order.
		assert_eq!(resolve_codec("auto", &all, &set(&[])), "av1");
		// An explicit pick in the set still wins over the hardware preference.
		assert_eq!(resolve_codec("av1", &all, &set(&["h264", "h265"])), "av1");
		// An explicit pick outside the set degrades to the hw-aware pick.
		assert_eq!(resolve_codec("av1", &set(&["h265", "h264"]), &set(&["h264"])), "h264");
	}

	#[test]
	fn a_codec_the_host_cannot_send_degrades_instead_of_going_black() {
		let none = set(&[]);
		// The 2026-10-29 session: an h264-only software host, h265 picked in the menu.
		assert_eq!(resolve_codec("h265", &set(&["h264"]), &none), "h264");
		assert_eq!(resolve_codec("h264", &set(&["h264", "h265"]), &none), "h264");
		// Nothing learned (old host / caps timeout): honored, the host degrades it.
		assert_eq!(resolve_codec("av1", &set(&[]), &none), "av1");
	}

	#[test]
	fn a_forced_codec_bypasses_the_clamp() {
		assert_eq!(resolve("h265", &set(&["h264"]), &[], true), "h265");
	}
}
