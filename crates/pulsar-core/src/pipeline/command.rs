//! ffmpeg/ffplay command builders for the host encode + client decode paths.

use super::{CaptureMethod, HwEncoder, StreamPlan, VCodec, WindowInput};
use crate::service::LossRecovery;

/// Refresh period (frames) of the loss-recovery modes: after a loss the picture is whole
/// again within ~0.5 s — an IDR (`ShortGop`) or one full intra-refresh wave
/// (`IntraRefresh`). Game mode's normal 0.25 s GOP is already shorter and is kept.
fn refresh_period(fps: u32) -> u32 {
	(fps / 2).max(1)
}

/// Whether `enc` × `codec` exposes a periodic-intra-refresh knob in the bundled ffmpeg
/// (checked against `ffmpeg -h encoder=…`, FFmpeg 8, 2026-09): libx264, NVENC (H.264 /
/// HEVC / AV1), QSV (H.264 / HEVC), AMF (H.264 only — `hevc_amf`/`av1_amf` have none).
/// VA-API, VideoToolbox, Media Foundation, Vulkan, rkmpp, libx265 and SVT-AV1 have no such
/// option → those fall back to the short GOP.
pub fn supports_intra_refresh(enc: HwEncoder, codec: VCodec) -> bool {
	matches!(
		(enc, codec),
		(HwEncoder::Software, VCodec::H264)
			| (HwEncoder::Nvenc, _)
			| (HwEncoder::Qsv, VCodec::H264)
			| (HwEncoder::Qsv, VCodec::H265)
			| (HwEncoder::Amf, VCodec::H264)
	)
}

/// The remote (desktop) GOP in frames when nothing but the next IDR heals a loss. This
/// command runs an ffmpeg CLI encoder, which cannot be asked for a keyframe while it runs:
/// after an unrepaired loss the client's picture stays held until the next scheduled IDR.
/// At 2 s that was a 2-3 s "recovering" on a LAN Wi-Fi link losing one packet now and then
/// (2026-11-13, a Windows host on its AMF fallback). The IDRs cost bitrate, so the period
/// follows it: 0.5 s from 8 Mbit/s up, 1 s at 4 Mbit/s, the old 2 s at 2 Mbit/s and below
/// (and when the bitrate is unknown) — a thin link keeps its bits for the picture, and the
/// client asks for [`LossRecovery::ShortGop`] there once it actually loses packets.
fn remote_idr_gop(fps: u32, bitrate_kbps: u32) -> u32 {
	let secs = if bitrate_kbps == 0 { 2.0 } else { (4000.0 / bitrate_kbps as f32).clamp(0.5, 2.0) };
	((fps as f32 * secs).round() as u32).max(1)
}

/// The GOP (`-g`) plus the encoder-specific intra-refresh arguments for the plan's
/// [`LossRecovery`] mode. Returns `(gop, extra_args)`.
///
/// * `Normal` — game ≈ 0.25 s, remote 0.5-2 s by bitrate ([`remote_idr_gop`]).
/// * `ShortGop` — `min(normal, fps/2)`: an IDR at least every ~0.5 s.
/// * `IntraRefresh` — where the encoder has it, a rolling intra wave with the refresh
///   period as the cycle; x264/NVENC take the period via `-g` (no IDRs in steady state),
///   QSV/AMF keep the long GOP (game ≈ 0.25 s, remote ≈ 2 s — the wave heals, not the
///   IDRs) and add their cycle option. Without support → `ShortGop`.
fn recovery_args(plan: &StreamPlan) -> (u32, Vec<String>) {
	let (normal, long) = if plan.low_latency {
		let g = (plan.fps / 4).max(1);
		(g, g)
	} else {
		(remote_idr_gop(plan.fps, plan.bitrate_kbps), (plan.fps * 2).max(1))
	};
	let period = refresh_period(plan.fps);
	let short = normal.min(period);
	let s = |x: &str| x.to_string();
	match plan.loss_recovery {
		LossRecovery::Normal => (normal, Vec::new()),
		LossRecovery::ShortGop => (short, Vec::new()),
		LossRecovery::IntraRefresh => match (plan.encoder, plan.codec) {
			(HwEncoder::Software, VCodec::H264) | (HwEncoder::Nvenc, _) => {
				// `-g` is the refresh period here: x264/NVENC replace IDRs by the wave.
				(period, vec![s("-intra-refresh"), s("1")])
			}
			(HwEncoder::Qsv, VCodec::H264) | (HwEncoder::Qsv, VCodec::H265) => (
				long,
				vec![
					s("-int_ref_type"),
					s("1"), // vertical (column) refresh
					s("-int_ref_cycle_size"),
					period.to_string(),
				],
			),
			(HwEncoder::Amf, VCodec::H264) => {
				// AMF counts macroblocks per slot: refresh the whole frame within `period`.
				let (w, h) = if plan.width == 0 || plan.height == 0 {
					(1920, 1080)
				} else {
					(plan.width, plan.height)
				};
				let mbs = w.div_ceil(16) * h.div_ceil(16);
				(long, vec![s("-intra_refresh_mb"), mbs.div_ceil(period).max(1).to_string()])
			}
			_ => (short, Vec::new()),
		},
	}
}

/// The plan's size rounded down to even (at least 2×2), or `None` when it already is even
/// or the frames come pre-made at exactly that size (`WindowInput::RawNv12`).
fn evened_size(plan: &StreamPlan) -> Option<(u32, u32)> {
	if matches!(plan.window, Some(WindowInput::RawNv12 { .. })) {
		return None;
	}
	let even = |v: u32| v.max(2) & !1;
	let size = (even(plan.width), even(plan.height));
	(size != (plan.width, plan.height)).then_some(size)
}

/// Pulsar's SDR colour rule: **BT.709, limited (16-235) range** on every host and every
/// client. Without a colour description ffmpeg converts RGB captures with the BT.601 matrix
/// and writes nothing into the VUI, so each client guessed (Windows BT.601, Linux / macOS
/// BT.709: skin tones and reds / greens shifted between them).
///
/// * The encoder options `-colorspace bt709 -color_range tv` (plus primaries / transfer for
///   the encoders that read them from the context) make ffmpeg's colour negotiation
///   (FFmpeg 7.1+, the bundled build) convert RGB → YUV with the BT.709 matrix into limited
///   range, and the encoder writes that into the VUI / sequence header.
/// * FFmpeg 7.1+ takes primaries and transfer from the FRAMES, not from those options (an
///   untagged capture left them "unknown" in the VUI), so a `setparams` tag filter labels the
///   frames too: primaries + transfer only for an RGB capture (the conversion picks matrix
///   and range), all four for a capture that is YUV already ([`yuv_source`]), so nothing is
///   converted there.
/// * Every swscale conversion of an RGB capture is a `scale` this module writes itself with
///   the matrix named ([`SDR_SCALE_OPTS`]): x11grab / gdigrab here, the ddagrab CPU bounces
///   in `CaptureMethod::input_args`. An ffmpeg older than 7.1 (the Rockchip PPA build the
///   OPi5 .deb ships, a system `/usr/bin/ffmpeg` on linux-arm64) still converts with swscale's
///   BT.601 default wherever it inserts the scaler itself, which would contradict the tag.
///   The ddagrab GPU scalers name it too (`scale_cuda` / `vpp_qsv` `out_color_matrix`).
const SDR_ENCODER_OPTS: [&str; 8] = [
	"-colorspace",
	"bt709",
	"-color_primaries",
	"bt709",
	"-color_trc",
	"bt709",
	"-color_range",
	"tv",
];
const SDR_TAG_RGB: &str = "setparams=color_primaries=bt709:color_trc=bt709";
const SDR_TAG_YUV: &str = "setparams=colorspace=bt709:range=tv:color_primaries=bt709:color_trc=bt709";
pub(super) const SDR_SCALE_OPTS: &str = "out_color_matrix=bt709:out_range=tv";

/// Does the capture hand over YUV frames the OS already converted (macOS ScreenCaptureKit
/// NV12 video range = BT.709, avfoundation's UYVY)? Those are labelled, not re-converted.
fn yuv_source(plan: &StreamPlan) -> bool {
	matches!(plan.window, Some(WindowInput::RawNv12 { .. })) || plan.capture == CaptureMethod::AvFoundation
}

/// Build the host capture+encode command: `(program, args)`. Program is always
/// `ffmpeg` (the bundled binary is substituted by the caller); the encoder is
/// selected via ffmpeg's `-c:v` flag, no external wrapper.
pub fn encode_command(plan: &StreamPlan) -> (String, Vec<String>) {
	// Every encoder wants even 4:2:0 dimensions, and the requested size can be odd (screen
	// adaptation / a client window of any size): even it here, as the native capture paths
	// do (`& !1`), so `scale=`/`scale_cuda=`/`-video_size` never ask for an odd frame — the
	// encoder would refuse it and the stream would die. Raw NV12 window frames are made at
	// exactly the plan size by their producer (already even, `fit_within`): left alone.
	let evened;
	let plan = match evened_size(plan) {
		Some((width, height)) => {
			evened = StreamPlan { width, height, ..plan.clone() };
			&evened
		}
		None => plan,
	};
	let enc = plan.encoder.ffmpeg_name(plan.codec).unwrap_or("libx264");
	let s = |x: &str| x.to_string();
	let mut a: Vec<String> = vec![s("-hide_banner"), s("-loglevel"), s("error")];

	// VA-API needs the device declared before the input.
	if plan.encoder == HwEncoder::Vaapi {
		a.push(s("-vaapi_device"));
		a.push(plan.vaapi_device.clone());
	}

	// Vulkan encode needs a vulkan hwdevice declared up front (frames are uploaded to it
	// below). `vk` is the device alias used by `hwupload`.
	if plan.encoder == HwEncoder::Vulkan {
		a.extend([
			s("-init_hw_device"),
			s("vulkan=vk"),
			s("-filter_hw_device"),
			s("vk"),
		]);
	}

	// QSV on Windows/ddagrab: ddagrab creates and uses its OWN internal D3D11 device,
	// so the filter device must be that D3D11 device (`dx`), NOT the global QSV device
	// (`qs`). The downstream QSV device is derived from ddagrab's own frames by
	// `hwmap=derive_device=qsv` in the filter (see CaptureMethod::input_args), which
	// attaches a valid QSV device to the output frames for `scale_qsv`/`h264_qsv`. So
	// capture→scale→encode all stay on the Intel GPU.
	if plan.encoder == HwEncoder::Qsv && plan.capture == CaptureMethod::Ddagrab {
		a.extend([
			s("-init_hw_device"),
			s("d3d11va=dx"),
			s("-init_hw_device"),
			s("qsv=qs@dx"),
			s("-filter_hw_device"),
			s("dx"),
		]);
	}

	// Screen capture (platform-specific).
	a.extend(plan.capture.input_args(plan));
	// SDR colour (see `SDR_ENCODER_OPTS`); HDR keeps its own signalling below.
	let sdr = !plan.effective_hdr_yuv444().0;
	let sdr_tag = if yuv_source(plan) { SDR_TAG_YUV } else { SDR_TAG_RGB };
	// One `-vf` chain (a second `-vf` would replace the first).
	let mut vf: Vec<String> = Vec::new();
	// A capture whose chain is a `-filter_complex` (ddagrab) takes the tag at its end: a
	// `-vf` cannot be added to a stream that comes out of a complex graph.
	let complex = a.iter().position(|x| x == "-filter_complex").map(|i| i + 1).filter(|&i| i < a.len());
	match complex {
		Some(i) if sdr => a[i] = format!("{},{sdr_tag}", a[i]),
		// YUV frames are labelled before anything reads them (no conversion in between).
		None if sdr && yuv_source(plan) => vf.push(sdr_tag.to_string()),
		_ => {}
	}
	// gdigrab captures the desktop at its own size (see CaptureMethod::input_args), and so
	// does an x11grab of one window: scale both to the plan size.
	let scaled = plan.capture == CaptureMethod::Gdigrab || plan.captures_x11_window();
	if scaled {
		let colour = if sdr { format!(":{SDR_SCALE_OPTS}") } else { String::new() };
		vf.push(format!("scale={}:{}{colour}", plan.width, plan.height));
	}
	// Any other RGB capture would reach swscale through an AUTO-inserted scaler (the encoder's
	// `-pix_fmt`, the VA-API / Vulkan upload's NV12): name the conversion here, so it never
	// depends on FFmpeg 7.1+'s colour negotiation (an older ffmpeg converts BT.601 there) or on
	// it crossing `hwupload`. The scale above, when there is one, already converts. An encoder
	// that takes the RGB itself gets it through unchanged. Not kmsgrab (DRM-PRIME hw frames,
	// no swscale) unless the old VA-API / Vulkan upload chain applies.
	let cpu_rgb = complex.is_none() && plan.capture != CaptureMethod::Kmsgrab;
	if sdr
		&& !scaled
		&& !yuv_source(plan)
		&& (cpu_rgb || matches!(plan.encoder, HwEncoder::Vaapi | HwEncoder::Vulkan))
	{
		vf.push(format!("scale={SDR_SCALE_OPTS}"));
	}

	// VA-API / Vulkan upload CPU frames into a GPU hwframe before the encoder. The upload
	// format matches the effective depth/chroma (p010 for HDR, yuv444 for 4:4:4) — the same
	// `effective_hdr_yuv444` the `-pix_fmt` below uses, so an SDR capture is never uploaded
	// as P010 while the encoder is told something else.
	if plan.encoder == HwEncoder::Vaapi || plan.encoder == HwEncoder::Vulkan {
		let (eff_hdr, eff_yuv444) = plan.effective_hdr_yuv444();
		let up = match (eff_yuv444, eff_hdr) {
			(true, true) => "yuv444p10le",
			(true, false) => "yuv444p",
			(false, true) => "p010le",
			(false, false) => "nv12",
		};
		vf.push(format!("format={up},hwupload"));
	}
	// An RGB capture is labelled at the end of the chain (primaries / transfer only, so its
	// place does not change the conversion).
	if sdr && complex.is_none() && !yuv_source(plan) {
		vf.push(sdr_tag.to_string());
	}
	if !vf.is_empty() {
		a.extend([s("-vf"), vf.join(",")]);
	}

	// GOP: game mode uses a short GOP (~0.25 s) so the picture self-heals fast after
	// loss (the UDP relay has no retransmit); desktop/quality mode uses a longer one —
	// desktop is low-motion, so fewer keyframes spends the bitrate on a sharper picture —
	// that shortens with the bitrate (2 s on a thin link, 0.5 s from 8 Mbit/s: this
	// encoder can't be asked for a keyframe, see `remote_idr_gop`). On a LOSSY path the
	// client asks for a loss-recovery mode (short GOP / intra refresh) and `recovery_args`
	// overrides both — see there.
	let (gop, recovery) = recovery_args(plan);
	a.extend([
		s("-c:v"),
		s(enc),
		s("-b:v"),
		format!("{}k", plan.bitrate_kbps),
		s("-g"),
		gop.to_string(),
	]);
	a.extend(recovery);
	match (plan.encoder, plan.low_latency) {
		// NVENC, game: absolute lowest latency (ultra-low-latency tune, CBR, no lookahead).
		(HwEncoder::Nvenc, true) => a.extend([
			s("-preset"),
			s("p1"),
			s("-tune"),
			s("ull"),
			s("-delay"),
			s("0"),
			// CBR low-delay: spread bits evenly so an IDR doesn't burst far above the
			// target rate and overflow the receive buffers right after each keyframe.
			s("-rc"),
			s("cbr"),
			s("-rc-lookahead"),
			s("0"),
		]),
		// NVENC, desktop: lean on quality — higher preset, low-latency-high-quality
		// tune, spatial AQ for sharper text/edges.
		(HwEncoder::Nvenc, false) => a.extend([
			s("-preset"),
			s("p5"),
			s("-tune"),
			s("ll"),
			s("-rc"),
			s("vbr"),
			s("-spatial-aq"),
			s("1"),
		]),
		// Software: zerolatency both ways; ultrafast for games, veryfast (sharper) for
		// the desktop.  libsvtav1 (AV1) takes -preset as an INTEGER (0-13) and has NO
		// -tune flag — libx264/libx265 string presets cause "Unable to parse preset
		// option value ultrafast" / exit 127 → dead video.  Branch on the codec so each
		// encoder gets its own vocabulary.
		(HwEncoder::Software, true) => match plan.codec {
			VCodec::Av1 => {
				// libsvtav1 low-latency game: preset 8 (fast) + low-power thread params.
				a.extend([
					s("-preset"),
					s("8"),
					s("-svtav1-params"),
					s("lp=0:fast-decode=1"),
				])
			}
			_ => {
				// libx264 / libx265: string preset + zerolatency tune.
				a.extend([s("-preset"), s("ultrafast"), s("-tune"), s("zerolatency")])
			}
		},
		(HwEncoder::Software, false) => match plan.codec {
			VCodec::Av1 => {
				// libsvtav1 quality mode: preset 6 (balanced quality/speed), no tune.
				a.extend([s("-preset"), s("6")])
			}
			_ => {
				// libx264 / libx265: string preset + zerolatency tune.
				a.extend([s("-preset"), s("veryfast"), s("-tune"), s("zerolatency")])
			}
		},
		(HwEncoder::Qsv, true) => a.extend([s("-preset"), s("veryfast"), s("-low_power"), s("1")]),
		(HwEncoder::Qsv, false) => a.extend([s("-preset"), s("medium")]),
		// AMD AMF: low-latency CBR for games, quality "transcoding" for desktop.
		(HwEncoder::Amf, true) => a.extend([s("-usage"), s("lowlatency"), s("-rc"), s("cbr")]),
		(HwEncoder::Amf, false) => a.extend([s("-usage"), s("transcoding")]),
		// VA-API (Intel/AMD on Linux): CBR + low-delay-B disabled for games (no B-frames →
		// no reorder latency); desktop leans on the default rate control for a sharper frame.
		(HwEncoder::Vaapi, true) => a.extend([
			s("-rc_mode"),
			s("CBR"),
			s("-bf"),
			s("0"),
			s("-async_depth"),
			s("1"),
		]),
		(HwEncoder::Vaapi, false) => a.extend([s("-rc_mode"), s("VBR"), s("-bf"), s("0")]),
		// Apple VideoToolbox: realtime + no frame reordering for low latency; desktop allows
		// the encoder its default quality path. `-realtime 1` is the VT low-latency switch.
		(HwEncoder::VideoToolbox, true) => {
			a.extend([s("-realtime"), s("1"), s("-prio_speed"), s("1")])
		}
		(HwEncoder::VideoToolbox, false) => a.extend([s("-realtime"), s("1")]),
		// Vulkan video encode: low-power-ish defaults; no B-frames for low latency. The
		// frames must already be on a Vulkan hwframe (uploaded below).
		(HwEncoder::Vulkan, true) => a.extend([s("-bf"), s("0"), s("-async_depth"), s("1")]),
		(HwEncoder::Vulkan, false) => a.extend([s("-bf"), s("0")]),
		// Windows Media Foundation (Qualcomm/ARM): low-latency hardware mode for games.
		(HwEncoder::MediaFoundation, true) => {
			a.extend([s("-hw_encoding"), s("1"), s("-rate_control"), s("cbr")])
		}
		(HwEncoder::MediaFoundation, false) => a.extend([s("-hw_encoding"), s("1")]),
		_ => {}
	}
	// HDR (10-bit) / YUV444: pick the encode profile, pixel format, and HDR colorspace.
	// For CPU-fed encoders (software / x11grab / the ddagrab CPU-bounce branches) swscale
	// honors `-pix_fmt` directly; the ddagrab filter also emits the matching format so the
	// frame reaches the encoder in the requested depth/chroma (see CaptureMethod::input_args).
	//
	// Use effective_hdr_yuv444() — NOT plan.hdr/plan.yuv444 directly — so that GPU-filter
	// paths (NVENC/QSV ddagrab) that are clamped to SDR 4:2:0 in the filter are also clamped
	// here.  The filter and -pix_fmt MUST derive from the same source; this call is that source.
	let (eff_hdr, eff_yuv444) = plan.effective_hdr_yuv444();
	if eff_hdr || eff_yuv444 {
		// Profile bumps required for 10-bit / 4:4:4. AV1 `main` already spans 8/10-bit 4:2:0.
		let profile = match (plan.codec, eff_hdr, eff_yuv444) {
			(VCodec::H265, _, true) => Some("rext"), // HEVC Range Extensions = 4:4:4
			(VCodec::H265, true, false) => Some("main10"),
			(VCodec::H264, _, true) => Some("high444p"),
			(VCodec::H264, true, false) => Some("high10"),
			_ => None,
		};
		if let Some(p) = profile {
			a.extend([s("-profile:v"), s(p)]);
		}
		let pix = match (eff_yuv444, eff_hdr) {
			(true, true) => "yuv444p10le",
			(true, false) => "yuv444p",
			(false, true) => "p010le",
			(false, false) => "nv12",
		};
		a.extend([s("-pix_fmt"), s(pix)]);
		// HDR10 signaling: BT.2020 primaries + SMPTE-2084 (PQ) transfer + non-constant
		// luminance matrix. Only for a capture that really delivers HDR pixels
		// (`effective_hdr_yuv444`; none of the ffmpeg inputs does today) — an 8-bit SDR
		// source tagged PQ decodes to wrong colours on every client.
		if eff_hdr {
			a.extend([
				s("-color_primaries"),
				s("bt2020"),
				s("-color_trc"),
				s("smpte2084"),
				s("-colorspace"),
				s("bt2020nc"),
			]);
		}
	} else if matches!(plan.encoder, HwEncoder::Software) {
		// SDR software encode: PIN 4:2:0. Without it ffmpeg matches the capture's BGR frames
		// to the encoder's "closest" format — libx264 then silently produces High 4:4:4
		// (yuv444p), which hardware decoders (rkmpp) and 4:2:0-only client paths can't play
		// (the "stream runs, screen stays black" failure). HW encoders keep their native
		// formats (nv12/hwframes) via their own format= chains.
		a.extend([s("-pix_fmt"), s("yuv420p")]);
	}
	if sdr {
		a.extend(SDR_ENCODER_OPTS.iter().map(|x| s(x)));
	}

	// RTP/H.264 so the client can depacketize and feed WebCodecs in the webview.
	// `dump_extra` re-inserts SPS/PPS so a mid-stream join still gets a keyframe.
	a.extend([
		s("-bsf:v"),
		s("dump_extra"),
		s("-f"),
		s("rtp"),
		s("-payload_type"),
		s("96"),
		rtp_output_url(&plan.dest),
	]);

	// Always invoke ffmpeg directly. NVENC works without any wrapper; if a user
	// on a hybrid-GPU Linux box needs PRIME/Optimus offload, that's their call —
	// they launch Pulsar itself under `prime-run` and ffmpeg inherits it.
	("ffmpeg".to_string(), a)
}

/// Build a **validation-probe** command (Sunshine technique): encode ONE frame of a
/// synthetic `testsrc` with the given encoder/codec to `null`. Exit 0 ⇒ the encoder is not
/// just listed by ffmpeg but actually initializes on THIS machine's driver/GPU (catches the
/// "h264_qsv is listed but no Intel GPU present" and "av1_nvenc on an Ampere card" cases that
/// name-presence detection misses). Returns `(program, args)`; `None` if the codec is
/// unsupported by the encoder at all. `vaapi_device` is only used for VA-API.
pub fn probe_command(
	encoder: HwEncoder,
	codec: VCodec,
	vaapi_device: &str,
) -> Option<(String, Vec<String>)> {
	let name = encoder.ffmpeg_name(codec)?;
	let s = |x: &str| x.to_string();
	let mut a: Vec<String> = vec![s("-hide_banner"), s("-loglevel"), s("error")];

	// Per-encoder hw-device init (mirrors encode_command), so the probe exercises the real
	// upload+encode path, not a CPU shortcut that would falsely pass.
	match encoder {
		HwEncoder::Vaapi => a.extend([s("-vaapi_device"), s(vaapi_device)]),
		HwEncoder::Vulkan => a.extend([
			s("-init_hw_device"),
			s("vulkan=vk"),
			s("-filter_hw_device"),
			s("vk"),
		]),
		HwEncoder::Qsv => a.extend([
			s("-init_hw_device"),
			s("qsv=qs"),
			s("-filter_hw_device"),
			s("qs"),
		]),
		_ => {}
	}

	// One synthetic 320x240 frame.
	a.extend([
		s("-f"),
		s("lavfi"),
		s("-i"),
		s("testsrc=size=320x240:rate=30"),
		s("-frames:v"),
		s("1"),
	]);

	// Upload to the GPU where the encoder needs a hwframe.
	match encoder {
		HwEncoder::Vaapi | HwEncoder::Vulkan => a.extend([s("-vf"), s("format=nv12,hwupload")]),
		HwEncoder::Qsv => a.extend([s("-vf"), s("format=nv12,hwupload=extra_hw_frames=4")]),
		// The stream feeds Media Foundation NV12 and forces the hardware MFT (`encode_command`);
		// the probe must too. The Qualcomm HEVC / AV1 MFTs reject testsrc's yuv420p
		// ("failed processing input"), so without this they were never listed although they
		// stream fine (measured 2026-11-15, Snapdragon X Elite).
		HwEncoder::MediaFoundation => a.extend([s("-vf"), s("format=nv12")]),
		_ => {}
	}

	a.extend([s("-c:v"), s(name)]);
	if encoder == HwEncoder::MediaFoundation {
		a.extend([s("-hw_encoding"), s("1")]);
	}

	// Mirror the encoder-specific options from encode_command so the probe exercises the
	// same init path the real spawn uses.  Without this, a Software+AV1 probe passes
	// (no options → libsvtav1 defaults are fine) while the real encode_command would have
	// previously failed with an x264-style string preset.  Now that encode_command emits
	// the correct integer preset for libsvtav1, the probe must match.
	if encoder == HwEncoder::Software && codec == VCodec::Av1 {
		// Use the low-latency preset for the probe (fastest init; same preset string the
		// real encode uses so the probe catches any preset-parse failure).
		a.extend([s("-preset"), s("8"), s("-svtav1-params"), s("lp=0:fast-decode=1")]);
	}

	// AV1: probe through the REAL RTP muxer, not just `-f null`. Current ffmpeg gates AV1
	// packetization behind `-strict experimental` (header write fails outright), and the
	// Software arms emit x264-style presets libsvtav1 rejects — so a null-mux probe passes
	// for a stream `encode_command` then can't start ("ffmpeg did not start", dead video). With
	// the muxer in the probe, validation fails on such builds and `resolve_codec_validated`
	// degrades AV1 to HEVC/H.264 instead; a future build where AV1-over-RTP works passes the
	// probe and re-enables it with no code change. One frame to stdout (the caller drops it), not
	// to an `rtp://` address: that opens a socket that listens on every network, and Windows then
	// asks at every first start whether ffmpeg may through the firewall.
	if codec == VCodec::Av1 {
		a.extend([
			s("-f"),
			s("rtp"),
			s("-packetsize"),
			s("1200"),
			s("pipe:1"),
			s("-frames:v"),
			s("1"),
		]);
	}

	a.extend([s("-f"), s("null"), s("-")]);
	Some(("ffmpeg".to_string(), a))
}

/// Build the client decode+display command (`ffplay`) reading from `listen`,
/// e.g. `udp://@:9000`.
pub fn decode_command(listen: &str) -> (String, Vec<String>) {
	let s = |x: &str| x.to_string();
	(
		"ffplay".to_string(),
		vec![
			s("-hide_banner"),
			s("-loglevel"),
			s("error"),
			s("-fflags"),
			s("nobuffer"),
			s("-flags"),
			s("low_delay"),
			s("-framedrop"),
			s("-probesize"),
			s("32"),
			s("-analyzeduration"),
			s("0"),
			s("-i"),
			s(listen),
		],
	)
}

/// The ffmpeg RTP output URL for `dest`, with the packet size capped: ffmpeg's RTP muxer
/// otherwise fills UDP's default 1472-byte packets, which the session framing pushes past a
/// 1500-byte MTU (IP fragmentation on every path) and far past a 1280-byte overlay / relay
/// one. See `service::media::RTP_MAX_PACKET`. A `dest` that already carries options is kept.
pub fn rtp_output_url(dest: &str) -> String {
	if dest.starts_with("rtp://") && !dest.contains('?') {
		format!("{dest}?pkt_size={}", crate::service::media::RTP_MAX_PACKET)
	} else {
		dest.to_string()
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Minimal StreamPlan for unit tests.  Only the fields that encode_command reads
	/// need to be filled in; the rest are inert defaults.
	fn sw_av1_plan(low_latency: bool) -> StreamPlan {
		StreamPlan {
			encoder: HwEncoder::Software,
			codec: VCodec::Av1,
			width: 1920,
			height: 1080,
			fps: 60,
			bitrate_kbps: 8000,
			capture: CaptureMethod::X11grab,
			display: ":0.0".to_string(),
			vaapi_device: String::new(),
			dest: "rtp://127.0.0.1:9000".to_string(),
			low_latency,
			gpu_zerocopy: false,
			output_idx: 0,
			capture_size: None,
			hdr: false,
			yuv444: false,
			loss_recovery: LossRecovery::Normal,
			window: None,
		}
	}

	fn plan_for(enc: HwEncoder, codec: VCodec, low_latency: bool, rec: LossRecovery) -> StreamPlan {
		StreamPlan {
			encoder: enc,
			codec,
			low_latency,
			loss_recovery: rec,
			..sw_av1_plan(false)
		}
	}

	fn arg_after(args: &[String], key: &str) -> Option<String> {
		args.iter().position(|a| a == key).map(|i| args[i + 1].clone())
	}

	#[test]
	fn normal_gop_follows_the_bitrate_in_remote_mode_only() {
		// 60 fps. Remote: 0.5 s from 8 Mbit/s, 1 s at 4 Mbit/s, 2 s at 2 Mbit/s and below or
		// when the bitrate is unknown. No refresh args.
		for (kbps, gop) in [(30_000, "30"), (8000, "30"), (6000, "40"), (4000, "60"), (2000, "120"), (700, "120"), (0, "120")] {
			let mut p = plan_for(HwEncoder::Software, VCodec::H264, false, LossRecovery::Normal);
			p.bitrate_kbps = kbps;
			let (_, a) = encode_command(&p);
			assert_eq!(arg_after(&a, "-g").as_deref(), Some(gop), "{kbps} kbit/s");
			assert!(!a.iter().any(|x| x == "-intra-refresh"));
		}
		// Game ≈ 0.25 s at any bitrate.
		for kbps in [30_000, 2000] {
			let mut p = plan_for(HwEncoder::Software, VCodec::H264, true, LossRecovery::Normal);
			p.bitrate_kbps = kbps;
			let (_, a) = encode_command(&p);
			assert_eq!(arg_after(&a, "-g").as_deref(), Some("15"), "{kbps} kbit/s");
		}
	}

	#[test]
	fn short_gop_is_half_a_second_but_never_longer_than_normal() {
		let (_, a) = encode_command(&plan_for(HwEncoder::Vaapi, VCodec::H265, false, LossRecovery::ShortGop));
		assert_eq!(arg_after(&a, "-g").as_deref(), Some("30"), "remote 60 fps → IDR every 0.5 s");
		let (_, a) = encode_command(&plan_for(HwEncoder::Vaapi, VCodec::H265, true, LossRecovery::ShortGop));
		assert_eq!(arg_after(&a, "-g").as_deref(), Some("15"), "game mode's 0.25 s GOP stays");
	}

	#[test]
	fn intra_refresh_x264_and_nvenc_use_the_flag_with_period_as_gop() {
		for (enc, codec) in [
			(HwEncoder::Software, VCodec::H264),
			(HwEncoder::Nvenc, VCodec::H264),
			(HwEncoder::Nvenc, VCodec::H265),
			(HwEncoder::Nvenc, VCodec::Av1),
		] {
			let (_, a) = encode_command(&plan_for(enc, codec, false, LossRecovery::IntraRefresh));
			let j = a.join(" ");
			assert!(j.contains("-intra-refresh 1"), "{enc:?}/{codec:?}: {j}");
			assert_eq!(arg_after(&a, "-g").as_deref(), Some("30"), "{enc:?}/{codec:?}: refresh period");
		}
	}

	#[test]
	fn intra_refresh_qsv_uses_cycle_option_and_keeps_the_long_gop() {
		let (_, a) = encode_command(&plan_for(HwEncoder::Qsv, VCodec::H264, false, LossRecovery::IntraRefresh));
		let j = a.join(" ");
		assert!(j.contains("-int_ref_type 1 -int_ref_cycle_size 30"), "{j}");
		assert_eq!(arg_after(&a, "-g").as_deref(), Some("120"));
	}

	#[test]
	fn intra_refresh_amf_h264_counts_macroblocks_per_slot() {
		// 1920×1080 = 120×68 = 8160 MBs; refreshed over 30 frames → 272 per slot.
		let (_, a) = encode_command(&plan_for(HwEncoder::Amf, VCodec::H264, false, LossRecovery::IntraRefresh));
		let j = a.join(" ");
		assert!(j.contains("-intra_refresh_mb 272"), "{j}");
		assert_eq!(arg_after(&a, "-g").as_deref(), Some("120"));
	}

	#[test]
	fn intra_refresh_falls_back_to_short_gop_where_unsupported() {
		for (enc, codec) in [
			(HwEncoder::Amf, VCodec::H265),
			(HwEncoder::Vaapi, VCodec::H264),
			(HwEncoder::VideoToolbox, VCodec::H265),
			(HwEncoder::MediaFoundation, VCodec::H264),
			(HwEncoder::Software, VCodec::H265),
			(HwEncoder::Software, VCodec::Av1),
			(HwEncoder::Qsv, VCodec::Av1),
		] {
			assert!(!supports_intra_refresh(enc, codec), "{enc:?}/{codec:?}");
			let (_, a) = encode_command(&plan_for(enc, codec, false, LossRecovery::IntraRefresh));
			let j = a.join(" ");
			assert!(!j.contains("intra") && !j.contains("int_ref"), "{enc:?}/{codec:?}: {j}");
			assert_eq!(arg_after(&a, "-g").as_deref(), Some("30"), "{enc:?}/{codec:?}: short GOP");
		}
	}

	/// [sw-av1-preset-probe-divergence] Software+AV1 must NOT emit libx264/libx265
	/// preset vocabulary — libsvtav1 rejects the string preset with exit 127 ("Unable
	/// to parse preset option value ultrafast").  It must also NOT emit "-tune" (which
	/// libsvtav1 does not accept), and MUST include an integer -preset.
	#[test]
	fn software_av1_low_latency_uses_integer_preset() {
		let (_prog, args) = encode_command(&sw_av1_plan(true));
		let args_str = args.join(" ");
		// Must not contain x264/x265 string presets.
		assert!(
			!args_str.contains("ultrafast"),
			"Software+AV1 low_latency must not emit 'ultrafast': {args_str}"
		);
		assert!(
			!args_str.contains("veryfast"),
			"Software+AV1 low_latency must not emit 'veryfast': {args_str}"
		);
		// Must not contain the zerolatency tune flag (not valid for libsvtav1).
		assert!(
			!args_str.contains("zerolatency"),
			"Software+AV1 low_latency must not emit 'zerolatency': {args_str}"
		);
		// Must contain an integer -preset value (specifically "8" for low_latency).
		let preset_idx = args.iter().position(|a| a == "-preset");
		assert!(
			preset_idx.is_some(),
			"Software+AV1 low_latency must emit -preset: {args_str}"
		);
		let preset_val = &args[preset_idx.unwrap() + 1];
		assert!(
			preset_val.parse::<u32>().is_ok(),
			"Software+AV1 low_latency -preset value must be an integer, got '{preset_val}'"
		);
		assert_eq!(preset_val, "8", "Software+AV1 low_latency preset should be 8");
		// Must include the svtav1 low-latency params.
		assert!(
			args_str.contains("svtav1-params"),
			"Software+AV1 low_latency must emit -svtav1-params: {args_str}"
		);
	}

	#[test]
	fn software_av1_quality_uses_integer_preset() {
		let (_prog, args) = encode_command(&sw_av1_plan(false));
		let args_str = args.join(" ");
		assert!(
			!args_str.contains("ultrafast"),
			"Software+AV1 quality must not emit 'ultrafast': {args_str}"
		);
		assert!(
			!args_str.contains("veryfast"),
			"Software+AV1 quality must not emit 'veryfast': {args_str}"
		);
		assert!(
			!args_str.contains("zerolatency"),
			"Software+AV1 quality must not emit 'zerolatency': {args_str}"
		);
		let preset_idx = args.iter().position(|a| a == "-preset");
		assert!(
			preset_idx.is_some(),
			"Software+AV1 quality must emit -preset: {args_str}"
		);
		let preset_val = &args[preset_idx.unwrap() + 1];
		assert!(
			preset_val.parse::<u32>().is_ok(),
			"Software+AV1 quality -preset value must be an integer, got '{preset_val}'"
		);
		assert_eq!(preset_val, "6", "Software+AV1 quality preset should be 6");
	}

	/// Ensure the H.264 software path is NOT broken by the AV1 branch — it must still
	/// emit the string preset and zerolatency tune.
	#[test]
	fn software_h264_still_uses_string_preset() {
		let plan = StreamPlan {
			codec: VCodec::H264,
			..sw_av1_plan(true)
		};
		let (_prog, args) = encode_command(&plan);
		let args_str = args.join(" ");
		assert!(
			args_str.contains("ultrafast"),
			"Software+H264 low_latency must still emit 'ultrafast': {args_str}"
		);
		assert!(
			args_str.contains("zerolatency"),
			"Software+H264 low_latency must still emit 'zerolatency': {args_str}"
		);
	}
}
