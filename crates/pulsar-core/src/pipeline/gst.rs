//! GStreamer encode backend: pure string builders for the host's gst-launch pipelines.
//!
//! Why gst next to ffmpeg: some hardware encoders are reachable ONLY through GStreamer
//! plugins — the canonical case is Rockchip MPP on RK3588 boards (`mpph264enc` /
//! `mpph265enc`), where the distro ffmpeg has rkmpp DECODE but no encode. The Wayland
//! host path already runs gst (PipeWire portal capture); this module generalizes its
//! previously hardcoded `x264enc` into a selectable encoder fragment, and adds an
//! `ximagesrc` pipeline so X11 hosts (e.g. an Orange Pi 5) can use gst HW encode too.
//!
//! Everything here is a pure `String` builder (no gst linkage), unit-tested like
//! `encode_command`. Runtime availability is probed by the app (`gst-inspect-1.0`,
//! then a one-frame `gst-launch` validation of each [`GstEncoder::elements`] candidate — see
//! `process::validated_gst_encoders`).

use super::types::VCodec;
use crate::service::LossRecovery;

/// The raw video every CPU-convert pipeline hands to the encoder, and what [`probe_pipeline`]
/// validates it with. NV12 is the one 8-bit format all of them take: Intel's VA driver encodes
/// from nothing else, `nvh26Xenc` has no I420 since GStreamer 1.26, and `x264enc` / the
/// Rockchip `mpph26Xenc` accept it too.
pub const ENCODER_INPUT_CAPS: &str = "video/x-raw,format=NV12,colorimetry=bt709";

/// A GStreamer encoder element family. Priority-ordered hardware first; X264 is the
/// software terminal fallback (H.264 only — realtime software HEVC stays off, same
/// policy as the ffmpeg path).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GstEncoder {
	/// Rockchip MPP (RK3588-class SBCs): `mpph264enc` / `mpph265enc`.
	Mpp,
	/// gstreamer-vaapi plugins (Intel/AMD on Linux): `vaapih264enc` / `vaapih265enc`.
	Vaapi,
	/// The `va` plugin from gst-plugins-bad (`vah264enc` / `vah265enc`, 1.22+): what newer
	/// distros ship instead of gstreamer-vaapi (dropped upstream in 1.26). Same wire id as
	/// [`Self::Vaapi`] — one VA-API entry in the UI, served by whichever plugin is present.
	Va,
	/// NVIDIA NVENC plugins: `nvh264enc` / `nvh265enc`.
	Nv,
	/// Software x264 (always buildable; H.264 only).
	X264,
}

impl GstEncoder {
	/// Hardware-first probe/selection order, terminal software last. `Va` goes before `Vaapi`
	/// (same wire id, the first that validates serves it): it converts colours on the GPU and
	/// gstreamer-vaapi is gone upstream. GStreamer 1.20 has no `va` encoders, so there the
	/// `Vaapi` family still serves the entry.
	pub const PRIORITY: [GstEncoder; 5] = [Self::Mpp, Self::Va, Self::Vaapi, Self::Nv, Self::X264];

	/// Every element that can serve `codec` in this family, best first. Validate each one
	/// ([`GstElement::fits_version`], then [`probe_pipeline`] on its fragment) and stream with
	/// the first that works: which one that is depends on the GPU, its firmware, the driver and
	/// the GStreamer version. Empty = this family can't emit the codec.
	///
	/// Unlike [`Self::element`] / [`Self::codecs`] this includes AV1, whose fragments need an
	/// access-unit handler ([`needs_packetizer`]).
	pub fn elements(self, codec: VCodec) -> &'static [GstElement] {
		use Props::*;
		macro_rules! list {
			($($name:literal $props:ident $since:expr),+) => {{
				const L: &[GstElement] =
					&[$(GstElement { name: $name, props: $props, since: $since }),+];
				L
			}};
		}
		match (self, codec) {
			(Self::Mpp, VCodec::H264) => list!["mpph264enc" Mpp None],
			(Self::Mpp, VCodec::H265) => list!["mpph265enc" Mpp None],
			(Self::Vaapi, VCodec::H264) => list!["vaapih264enc" Vaapi None],
			(Self::Vaapi, VCodec::H265) => list!["vaapih265enc" Vaapi None],
			// Intel's fixed-function (VDEnc) entry point first: several times faster than the
			// shader encoder behind `vah26Xenc`, and the only one on Arc A-series and with the
			// free-kernel media driver. No other vendor registers the `lp` elements. Its CBR
			// needs the HuC firmware, so the probe has to run the CBR fragment (it does).
			(Self::Va, VCodec::H264) => list!["vah264lpenc" Va None, "vah264enc" Va None],
			(Self::Va, VCodec::H265) => list!["vah265lpenc" Va None, "vah265enc" Va None],
			(Self::Va, VCodec::Av1) => {
				list!["vaav1lpenc" VaAv1 Some((1, 24)), "vaav1enc" VaAv1 Some((1, 24))]
			}
			// `nvh26Xenc` passes the old preset GUIDs to the driver up to GStreamer 1.24, and
			// new drivers no longer know them. 1.24 has the P1-P7 presets on `nvcudah26Xenc`;
			// 1.26 rewrote `nvh26Xenc` on that code and dropped the `nvcuda` names.
			(Self::Nv, VCodec::H264) => list![
				"nvh264enc" Nv Some((1, 26)),
				"nvcudah264enc" NvCuda Some((1, 24)),
				"nvh264enc" NvLegacy None
			],
			(Self::Nv, VCodec::H265) => list![
				"nvh265enc" Nv Some((1, 26)),
				"nvcudah265enc" NvCuda Some((1, 24)),
				"nvh265enc" NvLegacy None
			],
			(Self::Nv, VCodec::Av1) => list!["nvav1enc" Nv Some((1, 26))],
			(Self::X264, VCodec::H264) => list!["x264enc" X264 None],
			// No Rockchip AV1 encoder, no gstreamer-vaapi one, no realtime software HEVC / AV1.
			(Self::Mpp | Self::Vaapi, VCodec::Av1) | (Self::X264, VCodec::H265 | VCodec::Av1) => &[],
		}
	}

	/// The codecs [`Self::elements`] knows an element for (AV1 included), best-supported first.
	pub fn all_codecs(self) -> &'static [VCodec] {
		match self {
			Self::Va | Self::Nv => &[VCodec::H264, VCodec::H265, VCodec::Av1],
			_ => self.codecs(),
		}
	}

	/// The family's baseline gst element for a codec, or `None` if it has none that sends its
	/// own RTP. [`Self::elements`] lists every candidate (low-power, new NVENC, AV1).
	pub fn element(self, codec: VCodec) -> Option<&'static str> {
		Some(match (self, codec) {
			(Self::Mpp, VCodec::H264) => "mpph264enc",
			(Self::Mpp, VCodec::H265) => "mpph265enc",
			(Self::Vaapi, VCodec::H264) => "vaapih264enc",
			(Self::Vaapi, VCodec::H265) => "vaapih265enc",
			(Self::Va, VCodec::H264) => "vah264enc",
			(Self::Va, VCodec::H265) => "vah265enc",
			(Self::Nv, VCodec::H264) => "nvh264enc",
			(Self::Nv, VCodec::H265) => "nvh265enc",
			(Self::X264, VCodec::H264) => "x264enc",
			_ => return None, // AV1 only through `elements`; no software HEVC
		})
	}

	/// The codecs [`Self::element`] covers (static set; runtime presence is probed).
	pub fn codecs(self) -> &'static [VCodec] {
		match self {
			Self::X264 => &[VCodec::H264],
			_ => &[VCodec::H264, VCodec::H265],
		}
	}

	/// The shared wire/UI id (same vocabulary as `HwEncoder` wire ids, so the UI shows
	/// ONE entry per family regardless of the ffmpeg-vs-gst backend that serves it).
	pub fn wire_id(self) -> &'static str {
		match self {
			Self::Mpp => "rkmpp",
			Self::Vaapi | Self::Va => "vaapi",
			Self::Nv => "nvenc",
			Self::X264 => "software",
		}
	}

	pub fn label(self) -> &'static str {
		match self {
			Self::Mpp => "Rockchip MPP",
			Self::Vaapi | Self::Va => "VA-API",
			Self::Nv => "NVIDIA NVENC",
			Self::X264 => "Software (CPU)",
		}
	}
}

/// Map a wire/UI encoder id to the gst family that serves it (None = no gst analog).
/// "vaapi" maps to [`GstEncoder::Vaapi`]; match on [`GstEncoder::wire_id`] to also accept
/// [`GstEncoder::Va`].
pub fn from_wire_id(id: &str) -> Option<GstEncoder> {
	match id {
		"rkmpp" => Some(GstEncoder::Mpp),
		"vaapi" => Some(GstEncoder::Vaapi),
		"nvenc" => Some(GstEncoder::Nv),
		"software" => Some(GstEncoder::X264),
		_ => None,
	}
}

/// The property vocabulary of a [`GstElement`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Props {
	Mpp,
	Vaapi,
	Va,
	VaAv1,
	/// `nvh26Xenc` / `nvav1enc` since GStreamer 1.26.
	Nv,
	/// `nvcudah26Xenc` of GStreamer 1.24.
	NvCuda,
	/// `nvh26Xenc` up to GStreamer 1.24 (still parsed by later ones).
	NvLegacy,
	X264,
}

/// One concrete encoder element of a family ([`GstEncoder::elements`]): its name, the property
/// set it understands and the plugin version that brought them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GstElement {
	name: &'static str,
	props: Props,
	since: Option<(u32, u32)>,
}

impl GstElement {
	/// The element's factory name.
	pub fn name(&self) -> &'static str {
		self.name
	}

	/// Intel's fixed-function low-power encoder.
	pub fn is_low_power(&self) -> bool {
		self.name.ends_with("lpenc")
	}

	/// The oldest plugin version whose element of this name takes this entry's properties.
	pub fn min_version(&self) -> Option<(u32, u32)> {
		self.since
	}

	/// Whether an installed plugin of `version` ([`plugin_version`]) can run this entry.
	/// `None` (not readable) counts as yes: the probe has the last word.
	pub fn fits_version(&self, version: Option<(u32, u32)>) -> bool {
		match (self.since, version) {
			(Some(need), Some(have)) => have >= need,
			_ => true,
		}
	}

	/// The encoder fragment for this element: encoder → parser → RTP payloader for H.264 /
	/// HEVC, encoder → raw OBUs for AV1 ([`needs_packetizer`]). Low-latency knobs mirror the
	/// ffmpeg path: no B-frames, ~1 s GOP, CBR target bitrate, headers re-sent so a mid-stream
	/// join recovers. `recovery` as in [`encoder_fragment_with`].
	pub fn fragment(&self, bitrate_kbps: u32, fps: u32, recovery: LossRecovery) -> String {
		let element = self.name;
		let key_int = match recovery {
			LossRecovery::Normal => fps.max(1),
			LossRecovery::ShortGop | LossRecovery::IntraRefresh => (fps / 2).max(1),
		};
		let x264_refresh = if recovery == LossRecovery::IntraRefresh {
			" intra-refresh=true"
		} else {
			""
		};
		// `name=venc`: the in-process Wayland capture (`capture.rs`) finds the encoder by this
		// name to change its bitrate live and force key units on request.
		let enc_props = match self.props {
			// MPP wants absolute bits/s; gop=-1 means "fps", but pin it to the key interval.
			// Verified live on an Orange Pi 5 (gst 1.20): bps / gop / header-mode all apply.
			Props::Mpp => format!(
				"{element} name=venc bps={bps} gop={key_int} header-mode=each-idr",
				bps = (bitrate_kbps.max(1) as u64 * 1000).min(u32::MAX as u64) as u32
			),
			// vaapih26Xenc: bitrate in kbit/s; CBR; keyframe-period analog of key-int.
			Props::Vaapi => format!(
				"{element} name=venc rate-control=cbr bitrate={bitrate_kbps} keyframe-period={key_int}"
			),
			// vah26X(lp)enc: bitrate in kbit/s (live-changeable); CBR; key-int-max; no B-frames.
			// Verified on an AMD Cezanne iGPU (Mesa radeonsi, gst 1.28).
			Props::Va => format!(
				"{element} name=venc rate-control=cbr bitrate={bitrate_kbps} key-int-max={key_int} b-frames=0"
			),
			// vaav1(lp)enc has no `b-frames`: hierarchical-level=1 is its "no future
			// references" switch (the default reorders inside 32-frame groups).
			Props::VaAv1 => format!(
				"{element} name=venc rate-control=cbr bitrate={bitrate_kbps} key-int-max={key_int} hierarchical-level=1"
			),
			// P4 + low-latency tuning is what 1.26 itself turns `low-latency-hq` into (H.264).
			Props::Nv => format!(
				"{element} name=venc preset=p4 tune=low-latency rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} zerolatency=true"
			),
			Props::NvCuda => format!(
				"{element} name=venc preset=p4 tune=low-latency rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} zero-reorder-delay=true"
			),
			// bitrate in kbit/s; zerolatency preset + CBR; gop-size.
			Props::NvLegacy => format!(
				"{element} name=venc preset=low-latency-hq rc-mode=cbr bitrate={bitrate_kbps} gop-size={key_int} zerolatency=true"
			),
			Props::X264 => format!(
				"{element} name=venc tune=zerolatency speed-preset=ultrafast bitrate={bitrate_kbps} key-int-max={key_int} bframes=0{x264_refresh}"
			),
		};
		let (parse, pay) = match element {
			e if e.contains("av1") => return format!("{enc_props} ! {AV1_TU_CAPS}"),
			e if e.contains("h265") => ("h265parse", "rtph265pay"),
			_ => ("h264parse", "rtph264pay"),
		};
		// `mtu` = whole RTP packet, sized to fit a 1280-byte overlay / relay MTU after the
		// session framing (see `service::media::RTP_MAX_PACKET`).
		format!(
			"{enc_props} ! {parse} ! {pay} config-interval=1 pt=96 mtu={}",
			crate::service::media::RTP_MAX_PACKET
		)
	}
}

/// The `major.minor` plugin version in `gst-inspect-1.0 <element>` output (its "Version" line;
/// run it with `LC_ALL=C`), for [`GstElement::fits_version`].
pub fn plugin_version(inspect_output: &str) -> Option<(u32, u32)> {
	inspect_output.lines().find_map(|l| {
		let mut words = l.split_whitespace();
		if words.next()? != "Version" {
			return None;
		}
		let mut nums = words.next()?.split('.');
		Some((nums.next()?.parse().ok()?, nums.next()?.parse().ok()?))
	})
}

/// How an AV1 fragment ends: one temporal unit per buffer, every OBU with its size field.
///
/// Not `rtpav1pay`: it follows the AV1 RTP spec and strips the OBU size fields, while Pulsar's
/// clients (desktop renderer, mobile) rebuild the temporal unit by joining the payload bytes and
/// need those fields to find the OBUs. They also read its aggregation header differently from
/// each other, so the host has to send the framing of `pulsar-capture`'s `send_av1_tu` (header
/// byte 0, length-prefixed chunks of the unchanged temporal unit).
const AV1_TU_CAPS: &str = "video/x-av1,stream-format=obu-stream,alignment=tu";

/// Name of the sink that hands out access units ([`needs_packetizer`]).
pub const AU_SINK_NAME: &str = "ausink";

/// Whether this fragment (or whole pipeline description) puts out bare access units that the
/// app must packetize, instead of RTP. The pipeline builders then end in a handoff sink, not in
/// `udpsink`, and only the in-process runners can run it, given an access-unit handler
/// (`capture::start_pipeline_with_au`, `capture::start_full_with_au`).
pub fn needs_packetizer(desc: &str) -> bool {
	desc.contains(AV1_TU_CAPS)
}

/// Name of the sink that hands raw NV12 frames to the app's own encoder
/// (`capture::FrameEncoder`).
pub const FRAME_SINK_NAME: &str = "psink";

/// `videoconvert` to [`ENCODER_INPUT_CAPS`] on every core, then a CPU scale to `size` (made even)
/// when one is given. Ends without a trailing `!`.
fn cpu_convert(size: Option<(u32, u32)>) -> String {
	match size.map(even_size) {
		None => format!("videoconvert n-threads=0 ! {ENCODER_INPUT_CAPS}"),
		Some((w, h)) => format!(
			"videoconvert n-threads=0 ! videoscale n-threads=0 \
			 ! {ENCODER_INPUT_CAPS},width={w},height={h},pixel-aspect-ratio=1/1"
		),
	}
}

fn even_size((w, h): (u32, u32)) -> (u32, u32) {
	(w.max(2) & !1, h.max(2) & !1)
}

/// The raw-frame sink of the app's own encoder.
fn frame_sink() -> String {
	format!("fakesink name={FRAME_SINK_NAME} sync=false signal-handoffs=true")
}

/// `fragment` with the Rockchip encoder scaling its input to `size` itself (mppenc's `width` /
/// `height`: the RGA blitter that converts the BGRx frame anyway also scales it). `None` for any
/// other encoder.
fn mpp_scaled(fragment: &str, size: (u32, u32)) -> Option<String> {
	let (w, h) = even_size(size);
	let (name, rest) = fragment.split_once(" name=venc")?;
	name.starts_with("mpph26").then(|| format!("{name} name=venc width={w} height={h}{rest}"))
}

/// The sink a stream pipeline ends in: RTP to `ip:port`, or the access-unit handoff.
fn stream_sink(fragment: &str, ip: &str, port: u16) -> String {
	if needs_packetizer(fragment) {
		format!("fakesink name={AU_SINK_NAME} sync=false signal-handoffs=true")
	} else {
		format!("udpsink host={ip} port={port} sync=false")
	}
}

/// Build the encoder→parser→RTP-payloader fragment of the family's baseline element
/// ([`GstEncoder::element`]), or `None` for an impossible (family, codec) pair. The other
/// candidates of a family ([`GstEncoder::elements`]) build theirs with [`GstElement::fragment`].
pub fn encoder_fragment(
	enc: GstEncoder,
	codec: VCodec,
	bitrate_kbps: u32,
	fps: u32,
) -> Option<String> {
	encoder_fragment_with(enc, codec, bitrate_kbps, fps, LossRecovery::Normal)
}

/// [`encoder_fragment`] with the client's loss-recovery mode (Phase 0): `ShortGop` halves the
/// key interval to ~0.5 s on every element; `IntraRefresh` turns on x264enc's rolling
/// `intra-refresh` with that period (the other gst encoders have no refresh knob → short GOP).
pub fn encoder_fragment_with(
	enc: GstEncoder,
	codec: VCodec,
	bitrate_kbps: u32,
	fps: u32,
	recovery: LossRecovery,
) -> Option<String> {
	let name = enc.element(codec)?;
	// The last entry of that name: for `nvh26Xenc` the preset every GStreamer version parses.
	let el = enc.elements(codec).iter().rev().find(|e| e.name == name)?;
	Some(el.fragment(bitrate_kbps, fps, recovery))
}

/// Full Wayland (portal/PipeWire) pipeline: capture → bounded leaky queue (drop stale
/// frames instead of growing latency) → NV12 convert → encoder fragment → UDP RTP.
///
/// The encoder input is [`ENCODER_INPUT_CAPS`], as on X11 and in the probe.
pub fn wayland_pipeline(fd: i32, node_id: u32, fragment: &str, ip: &str, port: u16) -> String {
	wayland_pipeline_sized(fd, node_id, fragment, ip, port, None)
}

/// Where the Wayland pipeline turns the cast's RGB frames into the encoder's NV12
/// (hidden-gaps 1.10: one single-threaded CPU `videoconvert` did all of it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaylandConvert {
	/// `videoconvert` (and `videoscale` for a window cast) on the CPU, sliced over every core
	/// (`n-threads=0` = one slice per core; the element default is ONE thread, an fps ceiling
	/// at 1440p/4K 120 and worse on ARM64 hosts).
	Cpu,
	/// `vapostproc` (the `va` plugin) on the GPU, straight into the VA surfaces the `va`
	/// encoders encode without a copy. Whether the frames also arrive as DMA-BUF is up to the stack:
	/// a `pipewiresrc` / PipeWire pair that negotiates DMA-BUF caps (GStreamer 1.24+ with
	/// `DMA_DRM`) hands the compositor's buffer to `vapostproc` with no CPU touch at all; an
	/// older one sends SHM frames that `vapostproc` uploads (4 B/px, no CPU colour conversion
	/// either). Nothing is forced: the caps stay open so both negotiate. The caller checks
	/// that a frame really reaches the encoder and falls back to [`Self::Cpu`] otherwise
	/// (`capture::start_full`).
	Va,
}

/// The GPU conversion a gst encoder fragment can take (see [`WaylandConvert`]). Only the
/// `va` plugin's encoders get one. NVENC on Wayland normally runs the app's raw-frame
/// encoder (`capture/frames.rs`, CPU convert); gstreamer-vaapi (`vaapih26Xenc`, dropped
/// upstream), `nvh26Xenc` and software x264 keep the CPU path.
pub fn wayland_convert_for(fragment: &str) -> WaylandConvert {
	match fragment.split_whitespace().next() {
		Some(e) if e.starts_with("vah26") || e.starts_with("vaav1") => WaylandConvert::Va,
		_ => WaylandConvert::Cpu,
	}
}

/// [`wayland_pipeline`] with an optional FIXED output size. A window cast (portal source
/// type WINDOW) changes size whenever the window is resized, and the encoder must never
/// see a size change mid-stream: `Some((w, h))` scales every frame into an even `w`×`h`
/// box, keeping the aspect (`add-borders`). `None` = the cast's own size (a monitor).
pub fn wayland_pipeline_sized(
	fd: i32,
	node_id: u32,
	fragment: &str,
	ip: &str,
	port: u16,
	size: Option<(u32, u32)>,
) -> String {
	wayland_pipeline_conv(fd, node_id, fragment, ip, port, size, WaylandConvert::Cpu)
}

/// [`wayland_pipeline_sized`] with the colour conversion `convert`.
pub fn wayland_pipeline_conv(
	fd: i32,
	node_id: u32,
	fragment: &str,
	ip: &str,
	port: u16,
	size: Option<(u32, u32)>,
	convert: WaylandConvert,
) -> String {
	let size = size.map(|(w, h)| (w.max(2) & !1, h.max(2) & !1));
	let convert = match (convert, size) {
		(WaylandConvert::Cpu, None) => format!("videoconvert n-threads=0 ! {ENCODER_INPUT_CAPS} "),
		(WaylandConvert::Cpu, Some((w, h))) => format!(
			"videoconvert n-threads=0 ! {ENCODER_INPUT_CAPS} \
			 ! videoscale n-threads=0 add-borders=true ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1 "
		),
		(WaylandConvert::Va, None) => "vapostproc ! video/x-raw(memory:VAMemory),format=NV12,colorimetry=bt709 ".to_string(),
		(WaylandConvert::Va, Some((w, h))) => format!(
			"vapostproc add-borders=true \
			 ! video/x-raw(memory:VAMemory),format=NV12,colorimetry=bt709,width={w},height={h},pixel-aspect-ratio=1/1 "
		),
	};
	let sink = stream_sink(fragment, ip, port);
	// NB: keep autoconnect at its default (true). It sets PW_STREAM_FLAG_AUTOCONNECT, which is
	// what actually LINKS pipewiresrc to the `path` node — with autoconnect=false the stream
	// connects to PipeWire but never links to node `path`, so it sits SUSPENDED and no frames
	// flow (black screen). The webcam-grab-on-teardown that autoconnect can cause (once the
	// ScreenCast node dies PipeWire re-links a *lingering* src to the default video source =
	// v4l2 webcam) is prevented at the source instead: `WaylandCapture::{stop,drop}` kill the
	// gst child BEFORE closing the portal session, so no src outlives its node to be re-linked.
	// Older pipewiresrc defaults to eight buffers; newer KWin can offer fewer.
	// Set only the minimum, leaving the upper bound and autoconnect unchanged.
	format!(
		"pipewiresrc fd={fd} path={node_id} min-buffers=1 do-timestamp=true keepalive-time=1000 \
		 ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 \
		 ! {convert}! {fragment} \
		 ! {sink}"
	)
}

/// The Wayland capture for the app's own encoder (`capture::start_full`): the cast as NV12
/// frames, a window cast (`size`) scaled into its fixed box as in [`wayland_pipeline_sized`].
pub(crate) fn wayland_frames_pipeline(fd: i32, node_id: u32, size: Option<(u32, u32)>) -> String {
	let scale = size.map(even_size).map_or_else(String::new, |(w, h)| {
		format!(" ! videoscale n-threads=0 add-borders=true ! video/x-raw,width={w},height={h},pixel-aspect-ratio=1/1")
	});
	// Older pipewiresrc defaults to eight buffers; newer KWin can offer fewer.
	// Allow allocation to negotiate instead of failing when those ranges do not overlap.
	format!(
		"pipewiresrc fd={fd} path={node_id} min-buffers=1 do-timestamp=true keepalive-time=1000 \
		 ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 \
		 ! videoconvert n-threads=0 ! {ENCODER_INPUT_CAPS}{scale} \
		 ! {}",
		frame_sink()
	)
}

/// Full X11 pipeline (`ximagesrc`): for X11 hosts whose HW encoder lives in gst
/// (Orange Pi 5 MPP). `use-damage=0` = full frames at a steady rate (damage events
/// would starve the encoder on a static desktop).
///
/// `direct_bgrx` (MPP only): hand the capture's native BGRx STRAIGHT to the encoder
/// — Rockchip's mpp plugin converts it on the RGA blitter, so the CPU `videoconvert`
/// (the measured ~20 ms/frame bottleneck that capped streams at ~49 fps) drops out
/// entirely. Measured on the Orange Pi 5: 600 frames 20.5 s → 11.9 s, CPU halved.
/// Other encoders (va/vaapi/nv/x264) get the CPU convert to [`ENCODER_INPUT_CAPS`] — their
/// gst elements don't take BGRx everywhere.
pub fn x11_pipeline(
	display: &str,
	fps: u32,
	fragment: &str,
	ip: &str,
	port: u16,
	direct_bgrx: bool,
	region: Option<(i32, i32, u32, u32)>,
) -> String {
	x11_pipeline_sized(display, fps, fragment, ip, port, direct_bgrx, region, None)
}

/// [`x11_pipeline`] with an optional output size: `Some((w, h))` = the stream is scaled to
/// exactly that (made even; the caller keeps the monitor's aspect), `None` = the monitor's own
/// size. With `direct_bgrx` the Rockchip encoder scales on the RGA blitter, else the CPU does.
#[allow(clippy::too_many_arguments)]
pub fn x11_pipeline_sized(
	display: &str,
	fps: u32,
	fragment: &str,
	ip: &str,
	port: u16,
	direct_bgrx: bool,
	region: Option<(i32, i32, u32, u32)>,
	size: Option<(u32, u32)>,
) -> String {
	let sink = stream_sink(fragment, ip, port);
	let scaled = size.map(|s| mpp_scaled(fragment, s));
	// Direct BGRx only where nothing has to scale it, or the encoder does that itself.
	let direct = direct_bgrx && !matches!(scaled, Some(None));
	let fragment = scaled.flatten().filter(|_| direct).unwrap_or_else(|| fragment.to_string());
	format!("{} ! {fragment} ! {sink}", x11_screen_source(display, fps, direct, region, size))
}

/// The X11 capture for the app's own encoder (`capture::start_frames`): one window (`xid`) or the
/// screen (`region` = one monitor of several), as NV12 frames of `size` (`None` = its own size)
/// at a steady `fps`.
pub fn x11_frames_pipeline(
	display: &str,
	fps: u32,
	xid: Option<u64>,
	region: Option<(i32, i32, u32, u32)>,
	size: Option<(u32, u32)>,
) -> String {
	let source = match xid {
		Some(xid) => x11_window_source(display, xid, fps, size),
		None => x11_screen_source(display, fps, false, region, size),
	};
	format!("{source} ! {}", frame_sink())
}

/// `ximagesrc` on the screen up to the encoder's input: native BGRx (`direct`) or CPU-converted
/// NV12, scaled to `size` when one is given.
fn x11_screen_source(
	display: &str,
	fps: u32,
	direct: bool,
	region: Option<(i32, i32, u32, u32)>,
	size: Option<(u32, u32)>,
) -> String {
	let fps = fps.max(1);
	// Multi-monitor: ximagesrc captures the whole X root by default; constrain it to the
	// selected monitor's rectangle with startx/starty/endx/endy (inclusive end coords).
	let region = match region {
		Some((x, y, w, h)) if w > 0 && h > 0 => format!(
			" startx={x} starty={y} endx={} endy={}",
			x + w as i32 - 1,
			y + h as i32 - 1
		),
		_ => String::new(),
	};
	// Both variants keep the leaky queue right after capture, so stale frames drop
	// BEFORE any further work when the encoder can't keep up (bounded latency).
	let convert = if direct {
		format!(
			"! video/x-raw,format=BGRx,framerate={fps}/1 \
			 ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0"
		)
	} else {
		format!(
			"! video/x-raw,framerate={fps}/1 \
			 ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 \
			 ! {}",
			cpu_convert(size)
		)
	};
	// `PULSAR_DAMAGE=1` (opt-in, DEFAULT OFF): switch ximagesrc to damage-event capture
	// (`use-damage=1`) and re-pace with `videorate` so the encoder still sees a steady
	// `framerate` even though ximagesrc only emits on screen changes. The idea: a mostly
	// static remote desktop stops spending the X-server full-frame copy on every vblank
	// (the ~84 fps ximagesrc ceiling is that copy), so host encode CPU drops when little
	// moves. Trade-off (why it's gated, to be measured on the Pi): `videorate` duplicates
	// the last frame to hold the rate, which can ADD a frame of latency on motion. Default
	// stays `use-damage=0` (full frames, steady rate) — the proven path.
	let (damage, rate) = if std::env::var("PULSAR_DAMAGE").as_deref() == Ok("1") {
		(1, "! videorate ")
	} else {
		(0, "")
	};
	format!(
		"ximagesrc display-name={display}{region} use-damage={damage} show-pointer=true \
		 {rate}{convert}"
	)
}

/// `ximagesrc` on one window up to the encoder's NV12 input, scaled to `size`.
fn x11_window_source(display: &str, xid: u64, fps: u32, size: Option<(u32, u32)>) -> String {
	format!(
		"ximagesrc display-name={display} xid={xid} use-damage=0 show-pointer=true \
		 ! video/x-raw,framerate={}/1 \
		 ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 \
		 ! {}",
		fps.max(1),
		cpu_convert(size)
	)
}

/// X11 pipeline for ONE application window (`ximagesrc xid=`), the gst counterpart of
/// `x11grab -window_id` for hosts whose encoder only exists in GStreamer (Rockchip MPP).
/// The window can be any size and can be resized while it streams, so the frames are
/// always converted and scaled to a fixed even `width`×`height` (no BGRx-direct shortcut:
/// the encoder must never see a size change mid-stream).
pub fn x11_window_pipeline(
	display: &str,
	xid: u64,
	fps: u32,
	size: (u32, u32),
	fragment: &str,
	ip: &str,
	port: u16,
) -> String {
	let sink = stream_sink(fragment, ip, port);
	format!("{} ! {fragment} ! {sink}", x11_window_source(display, xid, fps, Some(size)))
}

/// Full KMS (DRM scanout) pipeline: ZERO-COPY capture for game streaming on
/// RK3588-class hosts. `kmssrc` imports the CRTC's framebuffer as a DMABuf every
/// vblank and `mpph26Xenc` imports that fd straight into the encoder — no CPU
/// touch at all, which is what lifts the ximagesrc ceiling (~84 fps spent on the
/// X server copy alone) to true 1080p120.
///
/// Runtime requirements — all probed by `kms_probe_pipeline`, never assumed:
/// - a gstreamer-rockchip build whose mppenc sink accepts `memory:DMABuf` caps
///   (the distro snapshot doesn't; a patched build in the user plugin dir does);
/// - a `CAP_SYS_ADMIN` gst-launch binary: DRM `GETFB2` hands out GEM handles only
///   to the DRM master or privileged callers (same rule as ffmpeg's `kmsgrab`),
///   otherwise kmssrc silently produces EMPTY buffers.
///
/// `sync-fb=false` is load-bearing: kmssrc then paces on the vblank alone
/// (120 Hz panel → 120 fps). The default waits for a NEW pageflip per frame,
/// which on an idle X desktop throttles to the compositor repaint rate
/// (~58 fps measured on the Orange Pi 5).
///
/// KNOWN limit: the X HW cursor lives on its own DRM plane, so it is NOT in the
/// captured frame. Game mode only (games draw their own pointer in-frame);
/// remote-desktop sessions keep the ximagesrc path, which composites the cursor.
pub fn kms_pipeline(fps: u32, fragment: &str, ip: &str, port: u16) -> String {
	let fps = fps.max(1);
	let sink = stream_sink(fragment, ip, port);
	format!(
		"kmssrc driver-name=rockchip dma-feature=true sync-fb=false \
		 ! video/x-raw(memory:DMABuf),format=BGRx,framerate={fps}/1 \
		 ! queue leaky=downstream max-size-buffers=2 max-size-bytes=0 max-size-time=0 \
		 ! {fragment} \
		 ! {sink}"
	)
}

/// Two-frame validation for the zero-copy KMS path: exit 0 ⇒ kmssrc can export
/// the scanout FB (privileged binary), the encoder negotiates DMABuf caps AND
/// encodes real frames. Any missing piece (stock plugin, no CAP_SYS_ADMIN, no
/// DRM access) fails fast and the caller falls back to `x11_pipeline`.
pub fn kms_probe_pipeline(fragment: &str) -> String {
	format!(
		"kmssrc driver-name=rockchip dma-feature=true sync-fb=false num-buffers=2 \
		 ! video/x-raw(memory:DMABuf),format=BGRx \
		 ! {fragment} \
		 ! fakesink sync=false"
	)
}

/// One-frame validation pipeline for an encoder fragment (the gst analog of the
/// ffmpeg `probe_command`): exit 0 ⇒ the elements exist AND initialize on this box.
pub fn probe_pipeline(fragment: &str) -> String {
	// The caps every CPU-convert pipeline here ends in: an encoder that passes the probe links
	// in the stream too. (The X11 pipelines used to force I420 while this probed NV12.)
	format!(
		"videotestsrc num-buffers=2 \
		 ! video/x-raw,width=640,height=360,framerate=30/1 \
		 ! videoconvert ! {ENCODER_INPUT_CAPS} \
		 ! {fragment} \
		 ! fakesink sync=false"
	)
}

/// Per-frame encode time of an IN-PROCESS gst encoder, fed from pad probes on the encoder
/// element itself: [`Self::frame_in`] when a raw frame enters its sink pad,
/// [`Self::frame_out`] when the encoded frame with the same PTS leaves its src pad. That is
/// the real time the frame spent in the encoder (what the in-process libav host reports as
/// "ms kodlama"), not the gap between two encoded frames that the `gst-launch -v` pace meter
/// has to settle for — which reads ~16.7 at 60 fps however fast the encoder is.
///
/// Pure bookkeeping (no gst types) so it is unit-tested on every OS; the probes live in
/// `capture/live.rs` (Linux). Frames that never come out (an encoder that drops one) are
/// forgotten once a later frame comes out, and at most [`Self::MAX_INFLIGHT`] are held.
#[derive(Debug, Default)]
pub struct EncodeTimer {
	inflight: std::collections::VecDeque<(u64, std::time::Instant)>,
	ema_ms: f32,
	last_report: Option<std::time::Instant>,
}

impl EncodeTimer {
	/// Raw frames waiting for their encoded output, at most (an encoder never holds this many
	/// in a no-B-frame low-latency setup; the bound only keeps a PTS-rewriting element from
	/// growing the queue forever).
	pub const MAX_INFLIGHT: usize = 64;
	/// How often [`Self::frame_out`] hands out the smoothed value.
	pub const REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(1);

	/// A raw frame with presentation time `pts_ns` entered the encoder at `now`.
	pub fn frame_in(&mut self, pts_ns: u64, now: std::time::Instant) {
		if self.inflight.len() >= Self::MAX_INFLIGHT {
			self.inflight.pop_front();
		}
		self.inflight.push_back((pts_ns, now));
	}

	/// The encoded frame with presentation time `pts_ns` left the encoder at `now`. Returns
	/// the smoothed encode time (ms) when a report is due (about once per
	/// [`Self::REPORT_EVERY`]), else `None`. An output whose PTS never went in (codec headers,
	/// an element that re-stamps) is ignored.
	pub fn frame_out(&mut self, pts_ns: u64, now: std::time::Instant) -> Option<f32> {
		let idx = self.inflight.iter().position(|(p, _)| *p == pts_ns)?;
		let (_, t_in) = self.inflight[idx];
		// Everything older than this frame never came out: forget it.
		self.inflight.drain(..=idx);
		let ms = now.saturating_duration_since(t_in).as_secs_f32() * 1000.0;
		self.ema_ms = if self.ema_ms == 0.0 { ms } else { self.ema_ms * 0.9 + ms * 0.1 };
		match self.last_report {
			None => {
				self.last_report = Some(now);
				None
			}
			Some(at) if now.saturating_duration_since(at) >= Self::REPORT_EVERY => {
				self.last_report = Some(now);
				Some(self.ema_ms)
			}
			Some(_) => None,
		}
	}

	/// The current smoothed encode time (ms); 0 before the first encoded frame.
	pub fn ema_ms(&self) -> f32 {
		self.ema_ms
	}

	/// Raw frames currently inside the encoder.
	pub fn inflight(&self) -> usize {
		self.inflight.len()
	}
}

#[cfg(test)]
mod wayland_buffer_tests {
	use super::*;

	#[test]
	fn wayland_pipeline_allows_smaller_pipewire_buffer_pools() {
		let fragment = encoder_fragment(GstEncoder::X264, VCodec::H264, 4000, 60).unwrap();
		for size in [None, Some((1280, 720))] {
			let desc = wayland_pipeline_sized(7, 42, &fragment, "127.0.0.1", 9, size);
			assert!(desc.starts_with("pipewiresrc fd=7 path=42 min-buffers=1 "));
		}
	}
}
