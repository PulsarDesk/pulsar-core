//! Loss-recovery mapping on the client: whether reference-frame invalidation (RFI) is the
//! recovery, and which recovery mode a controller flip ([`crate::adapt::Decision::recovery`])
//! streams in on the current codec.
//!
//! Pure: the apps pass the host's RFI offer and the codec wire id (`"h264"`, `"h265"`, `"av1"`).

use crate::service::LossRecovery;

/// Reference-frame invalidation is the recovery: the host does it and the codec has the
/// recovery tag (H.264 / HEVC). Whether a reported hole still lies within the encoder's
/// reference buffer is the HOST's call — it knows its DPB depth and sends a keyframe itself
/// when the lost frame is out of reach or the invalidation fails. (The client used to gate on
/// RTT × fps ≤ 4 frames, which a 120 fps stream over any WAN never met: every loss became a
/// keyframe request.)
pub fn rfi_reach(host_rfi: bool, codec: &str) -> bool {
	host_rfi && codec != "av1"
}

/// The recovery mode to stream in for the controller's flip to `want`, on the current codec.
/// An intra-refresh flip becomes the short GOP while RFI reaches (H.264 / HEVC from an RFI
/// host): the client turns RFI off under intra refresh (`rfi 0`), and a host whose encoder was
/// built without the wave (it cannot start one live) then left every loss smeared until its
/// long-GOP IDR. The short GOP keeps RFI, which the RFI hosts absorb. Re-derived on a codec
/// switch: AV1 has no recovery tag, so there the flip stays intra refresh (the Linux renderer
/// resumes on it). Only a FLIP is mapped — a session that started in intra refresh on purpose
/// (desktop play.rs `ir_bad_link`) never flips.
///
/// `no_partial_ir`: the client never resumes on a partial intra refresh (it waits for a
/// keyframe), so an intra-refresh flip always becomes the short GOP, whatever the codec.
pub fn flip_recovery(want: LossRecovery, host_rfi: bool, codec: &str, no_partial_ir: bool) -> LossRecovery {
	if want == LossRecovery::IntraRefresh && (no_partial_ir || rfi_reach(host_rfi, codec)) {
		LossRecovery::ShortGop
	} else {
		want
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn an_intra_refresh_flip_keeps_rfi_where_it_reaches() {
		use LossRecovery::*;
		// H.264 / HEVC from an RFI host: the short GOP (RFI stays on).
		assert_eq!(flip_recovery(IntraRefresh, true, "h265", false), ShortGop);
		assert_eq!(flip_recovery(IntraRefresh, true, "h264", false), ShortGop);
		// AV1 (no recovery tag) or a host without RFI: intra refresh as asked.
		assert_eq!(flip_recovery(IntraRefresh, true, "av1", false), IntraRefresh);
		assert_eq!(flip_recovery(IntraRefresh, false, "h265", false), IntraRefresh);
		// Other flips pass through.
		assert_eq!(flip_recovery(ShortGop, true, "h265", false), ShortGop);
		assert_eq!(flip_recovery(ShortGop, false, "av1", false), ShortGop);
	}

	#[test]
	fn a_client_without_partial_ir_always_gets_the_short_gop() {
		use LossRecovery::*;
		assert_eq!(flip_recovery(IntraRefresh, false, "av1", true), ShortGop);
		assert_eq!(flip_recovery(IntraRefresh, false, "h264", true), ShortGop);
		assert_eq!(flip_recovery(Normal, false, "h264", true), Normal);
		assert_eq!(flip_recovery(ShortGop, true, "av1", true), ShortGop);
	}

	#[test]
	fn rfi_is_the_hosts_call_at_any_rtt_and_fps() {
		// No RTT × fps gate any more: the host knows its reference buffer.
		assert!(rfi_reach(true, "h265"));
		assert!(rfi_reach(true, "h264"));
		// AV1 has no recovery tag; a host without RFI keeps the keyframe recovery.
		assert!(!rfi_reach(true, "av1"));
		assert!(!rfi_reach(false, "h265"));
	}
}
