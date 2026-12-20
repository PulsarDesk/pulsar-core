//! HDR10 negotiation on the client: whether a session can carry HDR10 end to end
//! ([`hdr_possible`], [`HdrNeg`], re-decided on a codec switch) and the "suggest HDR" card's
//! state ([`HdrSuggest`]). Pure; the apps feed it the host's caps and their decoder probe.

/// Can this session be HDR10 end to end? The host says it streams HDR (`FEAT_HDR`), the
/// codec has a 10-bit profile the host encodes (HEVC Main10 / AV1 10-bit; NVENC has no H.264
/// High 10) and this client's renderer decodes + shows that codec's 10-bit stream.
pub fn hdr_possible(host_hdr: bool, codec: &str, client_ten_bit: bool) -> bool {
	host_hdr && matches!(codec, "h265" | "av1") && client_ten_bit
}
/// What decides StreamReq::hdr10 for a session: the Settings preference, the host's
/// FEAT_HDR, the codecs this client's renderer really decodes + shows at 10 bits, and the
/// PULSAR_HDR debug override. Kept for the whole session so a codec change (session menu,
/// fallback) re-decides HDR for the NEW codec instead of keeping the first codec's answer.
#[derive(Clone, Debug, Default)]
pub struct HdrNeg {
	/// "Otomatik HDR" (Settings): ask for HDR10 whenever it is possible.
	pub pref: bool,
	pub host: bool,
	pub ten_bit: Vec<String>,
	pub force: bool,
	/// "HDR öner" (Settings): with `pref` off, offer the switch while the host monitor is HDR.
	pub suggest: bool,
	/// Each host monitor's HDR mode when the caps were taken `(idx, hdr)`; the hold loop
	/// follows `DataMsg::Displays` from there.
	pub mon_hdr: Vec<(u32, bool)>,
}

impl HdrNeg {
	/// Ask the host for HDR10 on codec?
	pub fn want(&self, codec: &str) -> bool {
		self.force || (self.pref && self.possible(codec))
	}

	/// HDR10 can be carried end to end on codec (whatever the Settings say).
	pub fn possible(&self, codec: &str) -> bool {
		hdr_possible(self.host, codec, self.ten_bit.iter().any(|c| c == codec))
	}
}

/// The lowest encoder rate the "HDR öner" card offers HDR at: 10-bit HDR asks a little more
/// of the bitrate than 8-bit SDR at the same quality, and on a starved link the SDR picture
/// is the better one.
pub const HDR_SUGGEST_MIN_KBPS: u32 = 10_000;
/// The loss the link may show (after repair) for the card to offer HDR.
pub const HDR_SUGGEST_MAX_LOSS: f32 = 0.02;

/// The "HDR öner" card's state for one session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HdrSuggest {
	/// The card is on screen.
	pub shown: bool,
	/// ✗ was pressed: not again until the host monitor leaves HDR mode.
	pub dismissed: bool,
}

impl HdrSuggest {
	/// One evaluation. `host_hdr`: the streamed host monitor is in HDR mode now. `can`: the
	/// switch is open to this session (suggest on, Otomatik HDR off, not streaming HDR10 already,
	/// possible end to end, a monitor and not a window is streamed). `link_ok`: the link carries
	/// it now. Returns `Some(show)` when the card must appear / go away.
	///
	/// A card on screen stays through a short link dip (it only goes when the offer itself is
	/// gone), so it does not flicker in and out with the ABR.
	pub fn update(&mut self, host_hdr: bool, can: bool, link_ok: bool) -> Option<bool> {
		if !host_hdr {
			self.dismissed = false;
		}
		let stay = host_hdr && can;
		let want = if self.shown { stay } else { stay && link_ok && !self.dismissed };
		if want == self.shown {
			return None;
		}
		self.shown = want;
		Some(want)
	}

	/// ✗: hide, and stay hidden until the host monitor leaves HDR.
	pub fn dismiss(&mut self) {
		self.shown = false;
		self.dismissed = true;
	}
}

#[cfg(test)]
mod hdr_suggest_tests {
	use super::HdrSuggest;

	#[test]
	fn the_card_shows_while_the_host_is_hdr_and_the_link_carries_it() {
		let mut s = HdrSuggest::default();
		assert_eq!(s.update(false, true, true), None, "host monitor SDR");
		assert_eq!(s.update(true, true, false), None, "link too weak");
		assert_eq!(s.update(true, true, true), Some(true));
		assert_eq!(s.update(true, true, false), None, "a link dip keeps it");
		assert_eq!(s.update(false, true, true), Some(false), "host left HDR");
	}

	#[test]
	fn a_dismissed_card_returns_only_after_the_host_left_hdr() {
		let mut s = HdrSuggest::default();
		assert_eq!(s.update(true, true, true), Some(true));
		s.dismiss();
		assert_eq!(s.update(true, true, true), None);
		assert_eq!(s.update(false, true, true), None);
		assert_eq!(s.update(true, true, true), Some(true), "a new HDR episode");
	}

	#[test]
	fn accepting_or_turning_hdr_on_takes_the_card_away() {
		let mut s = HdrSuggest::default();
		assert_eq!(s.update(true, true, true), Some(true));
		// Streaming HDR10 now: the offer is gone.
		assert_eq!(s.update(true, false, true), Some(false));
		assert_eq!(s.update(true, false, true), None);
	}
}

#[cfg(test)]
mod hdr_tests {
	use super::hdr_possible;

	#[test]
	fn hdr_is_asked_only_when_every_link_can_carry_it() {
		assert!(hdr_possible(true, "h265", true));
		assert!(hdr_possible(true, "av1", true));
		assert!(!hdr_possible(false, "h265", true), "host without FEAT_HDR");
		assert!(!hdr_possible(true, "h264", true), "no 10-bit H.264 on the host");
		assert!(!hdr_possible(true, "h265", false), "client cannot decode 10-bit");
	}
	#[test]
	fn a_codec_switch_re_decides_hdr() {
		use super::HdrNeg;
		// The client's AV1 decoder failed the 10-bit probe; HEVC passed.
		let n = HdrNeg { pref: true, host: true, ten_bit: vec!["h265".into()], force: false, ..Default::default() };
		assert!(n.want("h265"));
		assert!(!n.want("av1"), "h265 -> av1 must drop HDR (8-bit-only AV1 decoder)");
		assert!(!n.want("h264"));
		// A session that started on h264 asks for HDR after a switch to h265.
		assert!(!n.want("h264") && n.want("h265"));
		// Settings off / host without FEAT_HDR: never, whatever the codec.
		assert!(!HdrNeg { pref: false, ..n.clone() }.want("h265"));
		assert!(!HdrNeg { host: false, ..n.clone() }.want("h265"));
		// The debug override asks regardless.
		assert!(HdrNeg { force: true, pref: false, ..n }.want("h264"));
	}
}
