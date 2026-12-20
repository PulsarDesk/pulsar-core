//! Encoder/codec/capture types and the encoder detection + resolution helpers.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum HwEncoder {
	/// Pick the best available at runtime.
	Auto,
	/// NVIDIA NVENC hardware encoder.
	Nvenc,
	/// AMD AMF hardware encoder (Windows; AMD GPUs/iGPUs).
	Amf,
	/// VA-API (Intel iGPU / AMD on Linux).
	Vaapi,
	/// Intel QuickSync.
	Qsv,
	/// Apple VideoToolbox (macOS).
	VideoToolbox,
	/// Vulkan video encode (Linux; vendor-agnostic — any Vulkan-encode-capable GPU).
	Vulkan,
	/// Windows Media Foundation (Qualcomm/ARM Windows; the only HW encoder on Snapdragon).
	MediaFoundation,
	/// Rockchip MPP (RK3588-class SBCs). Reachable two ways: ffmpeg `h264/hevc_rkmpp`
	/// encoders when an ffmpeg-rockchip build is installed, or the GStreamer
	/// `mpph264enc/mpph265enc` elements (see `pipeline::gst`) — both share this id.
	Rkmpp,
	/// libx264/libx265/libsvtav1 on the CPU.
	Software,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VCodec {
	H264,
	H265,
	Av1,
}

/// Per-platform screen capture backend for ffmpeg.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureMethod {
	/// Linux X11 / XWayland.
	X11grab,
	/// Linux DRM/KMS (native Wayland; needs cap_sys_admin on ffmpeg).
	Kmsgrab,
	/// Windows GDI desktop grab (legacy fallback; can be black on multiseat / virtual displays).
	Gdigrab,
	/// Windows DXGI Desktop Duplication (GPU, low-latency — the Parsec-style path). Default on Windows.
	Ddagrab,
	/// macOS AVFoundation screen capture.
	AvFoundation,
}

impl CaptureMethod {
	/// The right default for the platform we're built for.
	pub fn default_for_os() -> Self {
		if cfg!(target_os = "windows") {
			Self::Ddagrab
		} else if cfg!(target_os = "macos") {
			Self::AvFoundation
		} else {
			Self::X11grab
		}
	}

	/// ffmpeg input args for this capture method.
	pub(super) fn input_args(self, plan: &StreamPlan) -> Vec<String> {
		let s = |x: &str| x.to_string();
		let fps = plan.fps.to_string();
		let size = format!("{}x{}", plan.width, plan.height);
		// A single application window instead of the screen (see [`WindowInput`]).
		match &plan.window {
			// Frames made in-process (macOS ScreenCaptureKit), read from a loopback socket.
			// rawvideo timestamps count frames at `-framerate`, so the producer paces them.
			Some(WindowInput::RawNv12 { url }) => {
				return vec![
					s("-f"),
					s("rawvideo"),
					s("-pix_fmt"),
					s("nv12"),
					s("-video_size"),
					size,
					s("-framerate"),
					fps,
					s("-i"),
					url.clone(),
				];
			}
			// x11grab of one window: no `-video_size` (that would be a region of the window,
			// and larger than it fails to open); the grab is the window's own size and
			// `encode_command` scales it to the plan's size. The id goes in decimal (the
			// option is an integer; hex parsing is up to the libc).
			Some(WindowInput::X11 { id }) if self == Self::X11grab => {
				return vec![
					s("-f"),
					s("x11grab"),
					s("-framerate"),
					fps,
					s("-window_id"),
					id.to_string(),
					s("-i"),
					plan.display.clone(),
				];
			}
			_ => {}
		}
		match self {
			Self::X11grab => vec![
				s("-f"),
				s("x11grab"),
				s("-framerate"),
				fps,
				s("-video_size"),
				size,
				s("-i"),
				plan.display.clone(),
			],
			Self::Kmsgrab => vec![s("-f"), s("kmsgrab"), s("-framerate"), fps, s("-i"), s("-")],
			// The whole desktop at ITS size: a `-video_size` larger than the screen (the client
			// asked for 1080p, the host desktop is 1280×800 — a VM, an RDP session) makes gdigrab
			// refuse to open. encode_command scales to the requested size instead.
			Self::Gdigrab => vec![
				s("-f"),
				s("gdigrab"),
				s("-framerate"),
				fps,
				s("-i"),
				s("desktop"),
			],
			// DXGI Desktop Duplication (GPU capture). The filter tail is ENCODER-AWARE so
			// the frame stays on the GPU wherever possible — the old "hwdownload → CPU
			// scale → yuv420p → re-upload" round trip pinned a CPU core + both GPUs.
			Self::Ddagrab => {
				let (fps, mut w, mut h) = (plan.fps, plan.width, plan.height);
				let oi = plan.output_idx;
				// Hybrid NVENC (no CUDA map): never UPSCALE the capture. On Windows the request
				// is the client's raw size (not clamped to the screen), and a duplication has
				// no more detail than its own size — upscaling only costs encoder pixels and
				// bits per real pixel. Clamp each axis to the capture (evened), as the native
				// DXGI path does (`pulsar-capture` `target_size`), so a request at or above
				// the capture streams the capture's own size and only a smaller one is
				// scaled. Unknown capture size (`None`): the request as is.
				if plan.encoder == HwEncoder::Nvenc && !plan.gpu_zerocopy {
					if let Some((cw, ch)) = plan.capture_size {
						w = (w.min(cw).max(2)) & !1;
						h = (h.min(ch).max(2)) & !1;
					}
				}
				// CPU-bounce target format honors HDR (10-bit) / YUV444 — the encoder's
				// `-pix_fmt` (set in encode_command) must match what the filter produces.
				// NOTE: uses plan.effective_hdr() / plan.effective_yuv444() (not the raw
				// fields) so GPU-path branches that cannot produce 10-bit/444 are already
				// clamped to SDR 4:2:0 here, and encode_command sees the same clamped
				// values when it appends -pix_fmt (via the same helpers).
				let (eff_hdr, eff_yuv444) = plan.effective_hdr_yuv444();
				let cpu_fmt = match (eff_yuv444, eff_hdr) {
					(true, true) => "yuv444p10le",
					(true, false) => "yuv444p",
					(false, true) => "p010le",
					(false, false) => "yuv420p",
				};
				// SDR: every RGB → YUV conversion of the chain names Pulsar's BT.709 limited rule
				// (`command::SDR_SCALE_OPTS`; the stream is tagged so): swscale's default is
				// BT.601, and the GPU scalers' default is not pinned either. HDR keeps its own.
				let sdr = if eff_hdr { String::new() } else { format!(":{}", super::command::SDR_SCALE_OPTS) };
				let filter = match plan.encoder {
					// NVENC + display on the NVIDIA GPU: fully zero-copy (D3D11→CUDA→NVENC).
					// HDR/YUV444 on the CUDA path would require scale_cuda to produce
					// p010le/yuv444p10le — risky driver/format compat; degraded to SDR 4:2:0
					// (eff_hdr/eff_yuv444 are false for this branch, matching encode_command).
					// scale_cuda converts the BGRA itself: its `out_color_matrix` / `out_range`
					// (FFmpeg 8, the bundled build) pin BT.709 limited.
					HwEncoder::Nvenc if plan.gpu_zerocopy => format!(
						"ddagrab=output_idx={oi}:framerate={fps}:draw_mouse=1,hwmap=derive_device=cuda,scale_cuda={w}:{h}:format=nv12{sdr}"
					),
					// NVENC where the zero-copy CUDA map isn't available (hybrid laptop: the
					// display is on the iGPU, so ffmpeg's `hwmap=derive_device=cuda` fails with
					// -40). ddagrab's frame lives on the iGPU's D3D11 device, and NVENC cannot open
					// a session on that device: feeding it straight in fails with
					// "OpenEncodeSessionEx failed: no encode device" (measured 2026-11-15, RTX 3080
					// Laptop + Vega panel, h264_nvenc and hevc_nvenc, bundled BtbN build) — so the
					// "direct D3D11 feed" this branch used to have never opened on a hybrid box.
					// The frame comes down once as raw BGRA (a readback, no CPU colour conversion
					// or scaling — the swscale step is what made the old round trip pin ~3 cores
					// and cap ~51 fps), goes up to CUDA, and `scale_cuda` scales + converts to NV12
					// on the NVIDIA GPU. The size is clamped to the capture above, so this only
					// ever keeps or DOWNscales. Measured 2026-11-15 on that box with a real
					// ddagrab of the 1920x1200@120 panel: 960/960 frames in 8 s at 120 fps for
					// 1920x1200, 1600x1000 and 1280x800, ~0.3-0.4 CPU core. The synthetic per-step
					// cost at 1920x1200 is ~3 ms readback + ~2-4 ms CUDA upload/scale per frame:
					// a few ms of latency the zero-copy branch does not pay, which is why the
					// native capture paths (DXGI/WGC + NVENC SDK) stay first on Windows.
					// `scale_d3d11` (scale on the capture GPU) is not an option: measured
					// 2026-11-15 on the bundled BtbN build it fails to create its output texture
					// (E_INVALIDARG) on both the RTX 3080 Laptop and the AMD iGPU.
					// `fps={fps}` forces CONSTANT-frame-rate output (even-interval timestamps):
					// ddagrab/DXGI only delivers a frame when the screen CHANGES, so on a desktop
					// it emits ~65 fps IRREGULARLY → jittery frame intervals at the client. The fps
					// filter duplicates the last frame to a steady {fps} (Sunshine does the same);
					// it goes last so its duplicates are references, not extra readbacks.
					// HDR/YUV444 degraded to SDR 4:2:0 for the same reason as zero-copy above.
					HwEncoder::Nvenc => format!(
						"ddagrab=output_idx={oi}:framerate={fps}:draw_mouse=1,hwdownload,format=bgra,hwupload_cuda,scale_cuda={w}:{h}:format=nv12,fps={fps}"
					),
					// AMD AMF: on-GPU scale is unreliable on iGPUs; do the minimal CPU work
					// (download + BGRA→NV12 + scale) — far lighter than the old yuv420p path.
					// AMF goes through cpu_fmt (eff_hdr/eff_yuv444 honored; AMF supports 10-bit).
					HwEncoder::Amf => format!(
						"ddagrab=output_idx={oi}:framerate={fps}:draw_mouse=1,hwdownload,format=bgra,scale={w}:{h}{sdr},format={f}",
						f = if eff_hdr || eff_yuv444 { cpu_fmt } else { "nv12" }
					),
					// Windows Media Foundation (the Qualcomm / ARM hardware MFT): it accepts only
					// NV12 in system memory — ddagrab's D3D11 frame fails ("failed processing
					// input") and yuv420p fails format negotiation, which used to drop every
					// Snapdragon host to libx264. Same minimal CPU bounce as AMF, always nv12:
					// the QCOM MFT has no 10-bit / 4:4:4 input (measured 2026-11-10, p010le
					// rejected), so HDR/YUV444 are clamped to SDR 4:2:0 (effective_hdr_yuv444).
					HwEncoder::MediaFoundation => format!(
						"ddagrab=output_idx={oi}:framerate={fps}:draw_mouse=1,hwdownload,format=bgra,scale={w}:{h}{sdr},format=nv12"
					),
					// Intel QSV: fully on-GPU. scale_qsv only supports nv12 and p010 (QSV
					// internal 10-bit); yuv444 via QSV on ddagrab is not reliably supported.
					// HDR/YUV444 degraded to SDR 4:2:0 (eff_hdr/eff_yuv444 false for QSV
					// ddagrab, matching encode_command). `vpp_qsv` = scale_qsv's own VPP with the
					// colour options scale_qsv lacks (`out_color_matrix` / `out_range`), so the
					// conversion is pinned BT.709 limited instead of the VPP's default.
					HwEncoder::Qsv => format!(
						"ddagrab=output_idx={oi}:framerate={fps}:draw_mouse=1,hwmap=derive_device=qsv,format=qsv,vpp_qsv=w={w}:h={h}:format=nv12{sdr}"
					),
					// Software / VAAPI / VideoToolbox / Auto: CPU frame (yuv420p, or the HDR/444
					// format when requested) as before.
					_ => format!(
						"ddagrab=output_idx={oi}:framerate={fps}:draw_mouse=1,hwdownload,format=bgra,scale={w}:{h}{sdr},format={cpu_fmt}"
					),
				};
				vec![s("-filter_complex"), filter]
			}
			Self::AvFoundation => vec![
				s("-f"),
				s("avfoundation"),
				s("-framerate"),
				fps,
				s("-capture_cursor"),
				s("1"),
				s("-i"),
				format!("{}:none", plan.display),
			],
		}
	}
}

// ── Wire ids ────────────────────────────────────────────────────────────────────────
// The ids `StreamReq` / `StreamCaps` and the apps' settings carry. `from_wire` takes exactly
// the ids the desktop app accepted (case-sensitive, no trimming); it returns `None` for
// anything else so each caller keeps its own fallback. Note the serde names differ for
// `CaptureMethod::AvFoundation` (serde `av-foundation`, wire `avfoundation`).

impl VCodec {
	/// The wire codec id (`"h264"`, `"h265"`, `"av1"`).
	pub fn wire_id(self) -> &'static str {
		match self {
			Self::H264 => "h264",
			Self::H265 => "h265",
			Self::Av1 => "av1",
		}
	}

	/// The codec of an exact wire id (see [`Self::wire_id`]); aliases (`hevc`, `avc`) and other
	/// spellings are `None`.
	pub fn from_wire(id: &str) -> Option<Self> {
		match id {
			"h264" => Some(Self::H264),
			"h265" => Some(Self::H265),
			"av1" => Some(Self::Av1),
			_ => None,
		}
	}
}

impl HwEncoder {
	/// UI/wire id for an encoder backend (the `StreamCaps.encoders` / settings vocabulary).
	pub fn wire_id(self) -> &'static str {
		match self {
			Self::Auto => "auto",
			Self::Nvenc => "nvenc",
			Self::Amf => "amf",
			Self::Vaapi => "vaapi",
			Self::Qsv => "qsv",
			Self::VideoToolbox => "videotoolbox",
			Self::Vulkan => "vulkan",
			Self::MediaFoundation => "mediafoundation",
			Self::Rkmpp => "rkmpp",
			Self::Software => "software",
		}
	}

	/// The encoder of a wire id (see [`Self::wire_id`]), plus the legacy ids persisted
	/// configs still carry: `quicksync` (the UI's old value for QSV) and `mf`.
	pub fn from_wire(id: &str) -> Option<Self> {
		Some(match id {
			"auto" => Self::Auto,
			"nvenc" => Self::Nvenc,
			"amf" => Self::Amf,
			"vaapi" => Self::Vaapi,
			"qsv" | "quicksync" => Self::Qsv,
			"videotoolbox" => Self::VideoToolbox,
			"vulkan" => Self::Vulkan,
			"mediafoundation" | "mf" => Self::MediaFoundation,
			"rkmpp" => Self::Rkmpp,
			"software" => Self::Software,
			_ => return None,
		})
	}
}

impl CaptureMethod {
	/// The capture method's id (the ffmpeg input device name).
	pub fn wire_id(self) -> &'static str {
		match self {
			Self::X11grab => "x11grab",
			Self::Kmsgrab => "kmsgrab",
			Self::Gdigrab => "gdigrab",
			Self::Ddagrab => "ddagrab",
			Self::AvFoundation => "avfoundation",
		}
	}

	/// The capture method of an exact id (see [`Self::wire_id`]). `kmsgrab` parses here; an
	/// app that cannot run it (no DRM_PRIME download stage) must refuse it itself.
	pub fn from_wire(id: &str) -> Option<Self> {
		Some(match id {
			"x11grab" => Self::X11grab,
			"kmsgrab" => Self::Kmsgrab,
			"gdigrab" => Self::Gdigrab,
			"ddagrab" => Self::Ddagrab,
			"avfoundation" => Self::AvFoundation,
			_ => return None,
		})
	}
}

impl HwEncoder {
	/// The ffmpeg encoder name for a codec, or `None` if unsupported by this hw.
	pub fn ffmpeg_name(self, codec: VCodec) -> Option<&'static str> {
		Some(match (self, codec) {
			(Self::Nvenc, VCodec::H264) => "h264_nvenc",
			(Self::Nvenc, VCodec::H265) => "hevc_nvenc",
			(Self::Nvenc, VCodec::Av1) => "av1_nvenc",
			(Self::Amf, VCodec::H264) => "h264_amf",
			(Self::Amf, VCodec::H265) => "hevc_amf",
			(Self::Amf, VCodec::Av1) => "av1_amf",
			(Self::Vaapi, VCodec::H264) => "h264_vaapi",
			(Self::Vaapi, VCodec::H265) => "hevc_vaapi",
			(Self::Vaapi, VCodec::Av1) => "av1_vaapi",
			(Self::Qsv, VCodec::H264) => "h264_qsv",
			(Self::Qsv, VCodec::H265) => "hevc_qsv",
			(Self::Qsv, VCodec::Av1) => "av1_qsv",
			(Self::VideoToolbox, VCodec::H264) => "h264_videotoolbox",
			(Self::VideoToolbox, VCodec::H265) => "hevc_videotoolbox",
			(Self::Vulkan, VCodec::H264) => "h264_vulkan",
			(Self::Vulkan, VCodec::H265) => "hevc_vulkan",
			(Self::Vulkan, VCodec::Av1) => "av1_vulkan",
			(Self::MediaFoundation, VCodec::H264) => "h264_mf",
			(Self::MediaFoundation, VCodec::H265) => "hevc_mf",
			(Self::MediaFoundation, VCodec::Av1) => "av1_mf",
			(Self::Rkmpp, VCodec::H264) => "h264_rkmpp",
			(Self::Rkmpp, VCodec::H265) => "hevc_rkmpp",
			(Self::Software, VCodec::H264) => "libx264",
			(Self::Software, VCodec::H265) => "libx265",
			(Self::Software, VCodec::Av1) => "libsvtav1",
			(Self::VideoToolbox, VCodec::Av1) | (Self::Rkmpp, VCodec::Av1) | (Self::Auto, _) => {
				return None
			}
		})
	}

	/// All codecs this backend can emit (the full static capability set). Used by
	/// `available_codecs` to intersect against what the bundled ffmpeg actually advertises.
	pub fn all_codecs(self) -> &'static [VCodec] {
		match self {
			// VideoToolbox has no AV1 ENCODE on Apple silicon (decode only).
			Self::VideoToolbox => &[VCodec::H264, VCodec::H265],
			// RK3588 VEPU does H.264 + HEVC (no AV1 encode).
			Self::Rkmpp => &[VCodec::H264, VCodec::H265],
			Self::Auto => &[],
			// Every other backend (NVENC/AMF/QSV/VAAPI/Software) covers all three.
			_ => &[VCodec::H264, VCodec::H265, VCodec::Av1],
		}
	}

	/// Which codecs are ACTUALLY usable for this backend in the running ffmpeg build —
	/// the static capability set (`all_codecs`) intersected with the encoder names present
	/// in `ffmpeg -encoders`. This is how HEVC/AV1 become selectable (the old code gated a
	/// whole vendor on its H.264 name alone, so HEVC/AV1 were dead even when present).
	pub fn available_codecs(self, ffmpeg_encoders_output: &str) -> Vec<VCodec> {
		self.all_codecs()
			.iter()
			.copied()
			.filter(|&c| {
				self.ffmpeg_name(c)
					.is_some_and(|n| ffmpeg_encoders_output.contains(n))
			})
			.collect()
	}

	pub fn label(self) -> &'static str {
		match self {
			Self::Auto => "Auto",
			Self::Nvenc => "NVIDIA NVENC",
			Self::Amf => "AMD AMF",
			Self::Vaapi => "VA-API",
			Self::Qsv => "Intel QuickSync",
			Self::VideoToolbox => "Apple VideoToolbox",
			Self::Vulkan => "Vulkan",
			Self::MediaFoundation => "Media Foundation",
			Self::Rkmpp => "Rockchip MPP",
			Self::Software => "Software (CPU)",
		}
	}
}

/// Parse `ffmpeg -hide_banner -encoders` output into the hw encoders available. A backend
/// is available if ANY of its codec encoders (H.264 / HEVC / AV1) is present — not just its
/// H.264 name, so an HEVC/AV1-only build still registers the vendor. Per-codec availability
/// is then `HwEncoder::available_codecs`.
pub fn detect(ffmpeg_encoders_output: &str) -> Vec<HwEncoder> {
	[
		HwEncoder::Nvenc,
		HwEncoder::Amf,
		HwEncoder::Vaapi,
		HwEncoder::Qsv,
		HwEncoder::Vulkan,
		HwEncoder::VideoToolbox,
		HwEncoder::MediaFoundation,
		HwEncoder::Rkmpp,
		HwEncoder::Software,
	]
	.into_iter()
	.filter(|e| !e.available_codecs(ffmpeg_encoders_output).is_empty())
	.collect()
}

/// Resolve a (possibly `Auto`/unavailable) choice to a concrete encoder, in
/// quality order, falling back to software.
pub fn resolve(choice: HwEncoder, available: &[HwEncoder]) -> HwEncoder {
	if choice != HwEncoder::Auto && available.contains(&choice) {
		return choice;
	}
	for c in [
		HwEncoder::Nvenc,
		HwEncoder::Amf,
		HwEncoder::Qsv,
		HwEncoder::Vaapi,
		HwEncoder::Vulkan,
		HwEncoder::VideoToolbox,
		HwEncoder::MediaFoundation,
		HwEncoder::Rkmpp,
		HwEncoder::Software,
	] {
		if available.contains(&c) {
			return c;
		}
	}
	HwEncoder::Software
}

/// Resolve the requested codec against what the chosen encoder can actually emit in this
/// ffmpeg build. Honors the request if available; else prefers H.264 (universally decodable
/// by the webview client); else the first available codec. Mirrors Sunshine's codec fallback.
pub fn resolve_codec(
	encoder: HwEncoder,
	requested: VCodec,
	ffmpeg_encoders_output: &str,
) -> VCodec {
	let avail = encoder.available_codecs(ffmpeg_encoders_output);
	if avail.contains(&requested) {
		requested
	} else if avail.contains(&VCodec::H264) {
		VCodec::H264
	} else {
		avail.first().copied().unwrap_or(VCodec::H264)
	}
}

/// One application window as the capture source instead of a whole screen (the client's
/// "Pencere" pick, or the window of a game the host launched). Windows does not use this:
/// it captures windows natively through WGC (`pulsar-capture`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowInput {
	/// Linux X11: `x11grab -window_id <id>` (the X window id from `_NET_CLIENT_LIST`).
	/// Only applies to [`CaptureMethod::X11grab`]; the grab is scaled to the plan's size.
	X11 { id: u64 },
	/// Raw NV12 frames of exactly the plan's `width`×`height`, made in-process (macOS:
	/// ScreenCaptureKit, `crate::window_capture`) and served on a loopback url such as
	/// `tcp://127.0.0.1:PORT`. Replaces the capture method's own input.
	RawNv12 { url: String },
}

/// The largest even size that fits `src` into `max` keeping the aspect ratio, never larger
/// than `src` itself (a small window is not blown up). Every encoder wants even 4:2:0
/// dimensions, and a window can be any size. A zero anywhere degrades to `max` (or 2×2).
pub fn fit_within(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
	let even = |v: u32| (v & !1).max(2);
	let (sw, sh) = src;
	let (mw, mh) = (max.0.max(2), max.1.max(2));
	if sw == 0 || sh == 0 {
		return (even(mw), even(mh));
	}
	if sw <= mw && sh <= mh {
		return (even(sw), even(sh));
	}
	// Scale by the tighter side; u64 so a 8K×8K window can't overflow.
	let (w, h) = if (sw as u64) * (mh as u64) >= (sh as u64) * (mw as u64) {
		(mw as u64, (sh as u64 * mw as u64 + sw as u64 / 2) / sw as u64)
	} else {
		((sw as u64 * mh as u64 + sh as u64 / 2) / sh as u64, mh as u64)
	};
	(even(w as u32).min(even(mw)), even(h as u32).min(even(mh)))
}

/// What/where to capture and encode.
#[derive(Clone, Debug)]
pub struct StreamPlan {
	pub encoder: HwEncoder,
	pub codec: VCodec,
	pub width: u32,
	pub height: u32,
	pub fps: u32,
	pub bitrate_kbps: u32,
	/// Screen capture backend (platform-dependent).
	pub capture: CaptureMethod,
	/// X11 display / macOS capture device index, e.g. `:0.0` or `1`.
	pub display: String,
	/// VA-API render node, e.g. `/dev/dri/renderD128`.
	pub vaapi_device: String,
	/// Destination URL, e.g. `rtp://1.2.3.4:9000` (RTP/H.264 for the WebCodecs client).
	pub dest: String,
	/// Tune for **lowest latency** (game mode) vs **quality** (remote desktop,
	/// AnyDesk-style). Game streaming makes latency paramount; desktop favors a
	/// sharper picture. Drives preset/tune/GOP in [`encode_command`].
	pub low_latency: bool,
	/// (Windows/ddagrab/NVENC) the display adapter IS the NVIDIA GPU, so a fully
	/// zero-copy D3D11→CUDA→NVENC path works (no CPU round-trip). Set from a one-time
	/// probe; false on hybrid boxes (iGPU display + dGPU encode), where we use the
	/// GPU-scale-with-CPU-bounce path instead. Ignored by non-NVENC encoders.
	pub gpu_zerocopy: bool,
	/// (Windows/ddagrab) DXGI output index to capture. 0 = primary monitor (default).
	/// Passed directly to `ddagrab=output_idx=N` in the ffmpeg filter graph so the
	/// ffmpeg fallback path captures the same monitor the client selected.
	pub output_idx: u32,
	/// (Windows/ddagrab) the captured output's own size, when the caller knows it. The
	/// hybrid NVENC branch (no zero-copy CUDA map) streams that size as-is when it equals the
	/// plan size, and scales on the NVIDIA GPU when it doesn't; `None` = unknown (stream the
	/// capture's own size, as before). Ignored everywhere else.
	pub capture_size: Option<(u32, u32)>,
	/// The client asked for 10-bit **HDR** (P010 + BT2020 primaries / SMPTE2084 PQ transfer).
	/// Only honoured when the CAPTURE delivers HDR pixels (see
	/// [`StreamPlan::effective_hdr_yuv444`]): none of the ffmpeg capture inputs this crate
	/// builds does, so an ffmpeg plan always streams SDR. Tagging an 8-bit SDR capture as PQ
	/// made the client decode sRGB pixels as PQ (washed-out / far too bright colours).
	pub hdr: bool,
	/// Encode **4:4:4** chroma (no subsampling — sharper text/lines for remote desktop).
	/// Only a few encoders support it (NVENC, QSV, software); ignored elsewhere.
	pub yuv444: bool,
	/// Loss-recovery encode mode the client asked for (see
	/// [`LossRecovery`](crate::service::LossRecovery)): drives the GOP and the encoder's
	/// periodic-intra-refresh knobs in [`encode_command`](super::encode_command).
	/// `Normal` = the long remote GOP.
	pub loss_recovery: crate::service::LossRecovery,
	/// Capture one window instead of the screen (`None` = the screen, as before). Linux X11
	/// (`WindowInput::X11`): the per-window "Pencere" pick and the same-host co-op per-window
	/// source; macOS: `WindowInput::RawNv12` from ScreenCaptureKit.
	pub window: Option<WindowInput>,
}

impl StreamPlan {
	/// Does this plan capture a single X window (and so need a scale to the plan size)?
	pub fn captures_x11_window(&self) -> bool {
		self.capture == CaptureMethod::X11grab && matches!(self.window, Some(WindowInput::X11 { .. }))
	}
}

/// The encode size for a captured window of `win_w`×`win_h`: the window's own aspect,
/// no larger than the window (no upscale) nor than `max_w`×`max_h`, both even (every
/// hardware encoder wants even 4:2:0 dimensions), at least 2×2.
pub fn fit_window_size(win_w: u32, win_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
	let (ww, wh) = (win_w.max(2) as f64, win_h.max(2) as f64);
	let k = (max_w.max(2) as f64 / ww).min(max_h.max(2) as f64 / wh).min(1.0);
	let even = |v: f64| ((v.floor() as u32) & !1).max(2);
	(even(ww * k), even(wh * k))
}

impl StreamPlan {
	/// Returns the `(hdr, yuv444)` values that are **actually achievable** for the
	/// current encoder + capture combination.
	///
	/// **HDR is never achievable through these ffmpeg plans.** Every capture input here
	/// delivers 8-bit SDR pixels: `ddagrab` runs with its default `output_fmt=bgra` (an HDR
	/// desktop is handed over already mapped to SDR), `gdigrab` / `x11grab` / `kmsgrab` /
	/// `avfoundation` produce 8-bit RGB / YUV. Re-quantising those to P010 and writing
	/// BT.2020 + PQ into the VUI does not make them HDR: the client then interprets sRGB code
	/// values as PQ and shows wrong colours. An 8-bit source is SDR, so `hdr` is dropped here
	/// and the stream is plain BT.709 8-bit. Real HDR is the Windows native NVENC path
	/// (pulsar-desktop `pulsar-capture`, FP16 Desktop Duplication / WGC → P010 → Main10);
	/// this is the one place to flip when an ffmpeg capture with a 10-bit HDR output is added.
	///
	/// `yuv444`: NVENC (both zero-copy and hybrid) and QSV with `Ddagrab` use GPU-side filters
	/// (`scale_cuda` / `scale_qsv`) that only reliably output `nv12` (8-bit 4:2:0) on
	/// current ffmpeg builds, and Media Foundation MFTs take NV12 only, so 4:4:4 is dropped
	/// for those paths (the filter format and `-pix_fmt` must agree). All other encoders
	/// (AMF, Software, VAAPI, catch-all) use a CPU-bounce path whose `format=` step can
	/// produce any pixel format, so they respect the request.
	///
	/// **Both `CaptureMethod::input_args` (filter) and `encode_command` (-pix_fmt /
	/// -profile:v) call this method**, so the two can never disagree.
	pub fn effective_hdr_yuv444(&self) -> (bool, bool) {
		let hdr = self.hdr && self.capture_delivers_hdr();
		// NVENC/QSV Ddagrab GPU paths, and Media Foundation (NV12-only MFTs): clamp to 4:2:0.
		let is_gpu_ddagrab = self.capture == CaptureMethod::Ddagrab
			&& matches!(self.encoder, HwEncoder::Nvenc | HwEncoder::Qsv | HwEncoder::MediaFoundation);
		if is_gpu_ddagrab {
			(false, false)
		} else {
			(hdr, self.yuv444)
		}
	}

	/// Does this plan's capture input deliver HDR (10-bit PQ / scRGB) pixels? None of the
	/// ffmpeg inputs built here does (see [`Self::effective_hdr_yuv444`]).
	pub fn capture_delivers_hdr(&self) -> bool {
		match self.capture {
			CaptureMethod::Ddagrab
			| CaptureMethod::Gdigrab
			| CaptureMethod::X11grab
			| CaptureMethod::Kmsgrab
			| CaptureMethod::AvFoundation => false,
		}
	}
}
