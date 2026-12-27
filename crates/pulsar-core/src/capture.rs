//! Wayland screen capture for the host: XDG ScreenCast portal → PipeWire → an **in-process
//! GStreamer pipeline** (`pipewiresrc ! … ! encoder ! rtp payloader ! udpsink`).
//!
//! Why in-process (adaptive streaming, 2026-09-03): the old `gst-launch` child could not be
//! touched while running — every bitrate/GOP change meant killing it and re-opening the
//! portal, which on KDE regularly ended in a black screen (the new pipeline never reached
//! PAUSED while KWin was still tearing the old cast down). With the pipeline inside the
//! app the encoder's bitrate changes live, a keyframe can be forced on request, and a
//! short-GOP recovery mode is a timer that forces key units — no restart, no portal churn.
//!
//! Linux-only (`cfg`); `x11grab` of a rootless Xwayland is always black, so this is the
//! only way to stream a Wayland desktop.
//!
//! Fallback: when the in-process GStreamer lacks an element of the pipeline (an AppImage
//! whose bundled 1.20 core can't load the distro's newer plugins), the same description
//! runs under the SYSTEM `gst-launch-1.0` instead — no live bitrate/keyframe control then,
//! but a picture instead of a black screen. The caller can also force it (`system_gst`):
//! the element exists in-process but can't open the hardware (the AppImage's 1.20 NVENC
//! plugin on a newer NVIDIA driver) while the system plugin can.
//!
//! Raw frames ([`start_with_frames`], `frames.rs`): the app can hand in its own encoder
//! (the desktop's NVENC SDK encoder, which can invalidate reference frames); the pipeline then
//! ends in NV12 frames for it instead of a gst encoder, and falls back to the gst encoder
//! pipeline on the same portal session when that encoder cannot be built.
//!
//! X11 hosts without a portal ([`start_pipeline`], `live.rs`): the same in-process machinery
//! runs a complete `ximagesrc ! … ! encoder ! udpsink` description (the RK3588 / Orange Pi
//! MPP host, whose encoder exists only as a GStreamer element), so its bitrate steps,
//! keyframe requests and short-GOP recovery are live too — no `gst-launch` restart per step.
//! [`start_frames`] is the same for the app's own encoder on the X11 screen's raw frames.

#![cfg(target_os = "linux")]

mod au;
mod frames;
mod live;
pub use au::{AccessUnit, AccessUnitFn};
pub use frames::{start_frames, FrameEncoder, FrameEncoderFactory, RawFrame};
pub use live::{start_pipeline, start_pipeline_with_au, EncodeMsFn, StartError};
use crate::pipeline::gst::WaylandConvert;

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};
use ashpd::zbus;
use gstreamer as gst;
use gstreamer::prelude::*;

/// Are we on a Wayland session (so `x11grab` would be black)?
pub fn is_wayland() -> bool {
	std::env::var("XDG_SESSION_TYPE")
		.map(|v| v.eq_ignore_ascii_case("wayland"))
		.unwrap_or(false)
		|| std::env::var("WAYLAND_DISPLAY")
			.map(|v| !v.is_empty())
			.unwrap_or(false)
}

/// Name the encoder element carries inside the pipeline (`… name=venc …`), so the live
/// controls can find it.
pub const ENCODER_NAME: &str = "venc";

/// A running Wayland capture: the GStreamer pipeline + the portal session that feeds it.
/// Dropping it (or `stop()`) tears the pipeline down AND closes the portal session — the
/// session lingers otherwise and PipeWire may re-link a stale source to a webcam.
///
/// Also the handle of a portal-less in-process pipeline ([`start_pipeline`], X11 hosts):
/// no session, no PipeWire fd, same live controls.
pub struct WaylandCapture {
	backend: Backend,
	session: Option<Session<Screencast>>,
	/// The PipeWire remote (Wayland); `None` on a portal-less X11 pipeline.
	_pw_fd: Option<OwnedFd>,
	/// Frames the encoder put out, counted by the encode meter of [`start_pipeline`] or the
	/// app's raw-frame encoder (stays 0 on a portal capture with a gst encoder).
	encoded: Arc<AtomicU64>,
	/// Set when the bus reported an error / EOS (the pipeline is dead).
	dead: Arc<AtomicBool>,
	/// Short-GOP recovery: a timer forces a key unit every 500 ms while set.
	short_gop: Arc<AtomicBool>,
	/// Set on stop/drop so the helper tasks exit.
	stopped: Arc<AtomicBool>,
	/// Where the streamed monitor sits in the output layout, see [`Self::pointer_region`].
	pointer_region: Option<PointerRegion>,
	/// The streamed monitor's `(x, y, w, h)` in the compositor's logical layout, as the
	/// portal reported it; see [`Self::stream_rect`].
	stream_rect: Option<(i32, i32, i32, i32)>,
}

/// The streamed monitor's rectangle as fractions (0..1) of the bounding box of all outputs
/// — the area the compositor maps the absolute uinput pointer onto.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerRegion {
	pub x: f64,
	pub y: f64,
	pub w: f64,
	pub h: f64,
}

/// Where the pipeline runs: in this process (live controls), or as a system
/// `gst-launch-1.0` child (fallback, see the module docs).
enum Backend {
	InProcess {
		pipeline: gst::Pipeline,
		venc: Option<gst::Element>,
	},
	Child(std::sync::Mutex<std::process::Child>),
	/// The raw-frame pipeline feeding the app's encoder (`frames.rs`).
	Frames {
		pipeline: gst::Pipeline,
		slot: Arc<frames::Slot>,
	},
}

impl Backend {
	fn venc(&self) -> Option<&gst::Element> {
		match self {
			Backend::InProcess { venc, .. } => venc.as_ref(),
			Backend::Child(_) | Backend::Frames { .. } => None,
		}
	}

	fn frames(&self) -> Option<&frames::Slot> {
		match self {
			Backend::Frames { slot, .. } => Some(slot),
			_ => None,
		}
	}

	/// Tear the pipeline down. Runs BEFORE the portal session closes (see `gst.rs`).
	fn shutdown(&self) {
		match self {
			Backend::InProcess { pipeline, .. } | Backend::Frames { pipeline, .. } => {
				let _ = pipeline.set_state(gst::State::Null);
			}
			Backend::Child(child) => {
				let mut child = child.lock().unwrap_or_else(|e| e.into_inner());
				let _ = child.kill();
				let _ = child.wait();
			}
		}
	}
}

impl WaylandCapture {
	/// Whether the pipeline is still running (no bus error / EOS seen, child not exited).
	pub fn is_alive(&self) -> bool {
		match &self.backend {
			Backend::InProcess { .. } | Backend::Frames { .. } => !self.dead.load(Ordering::Relaxed),
			Backend::Child(child) => matches!(
				child.lock().unwrap_or_else(|e| e.into_inner()).try_wait(),
				Ok(None)
			),
		}
	}

	/// Whether the encoder can be driven live (`false` on the `gst-launch-1.0` fallback:
	/// a bitrate change then needs a pipeline restart).
	pub fn is_in_process(&self) -> bool {
		matches!(self.backend, Backend::InProcess { .. } | Backend::Frames { .. })
	}

	/// Whether the app's own encoder (raw frames) runs this capture, not a gst encoder.
	pub fn is_raw_frames(&self) -> bool {
		matches!(self.backend, Backend::Frames { .. })
	}

	/// Reference-frame invalidation for the lost RTP packets `first..=last` — only the app's
	/// raw-frame encoder can (`false` on a gst encoder, or when it declined).
	pub fn request_rfi(&self, first: u16, last: u16) -> bool {
		self.backend.frames().and_then(|s| s.with(|e| e.request_rfi(first, last))).unwrap_or(false)
	}

	/// Change the encoder's target bitrate (kbit/s) **live** — no restart. Handles the
	/// property vocabulary of the elements `pipeline::gst::encoder_fragment` can emit
	/// (`bitrate` in kbit/s on x264enc / vaapih26xenc / nvh26xenc, `bps` in bit/s on the
	/// Rockchip mpp encoders). `false` when the element has no such property.
	pub fn set_bitrate(&self, kbps: u32) -> bool {
		if let Some(slot) = self.backend.frames() {
			return slot.with(|e| e.set_bitrate(kbps.max(1))).unwrap_or(false);
		}
		let Some(enc) = self.backend.venc() else { return false };
		set_encoder_bitrate(enc, kbps)
	}

	/// Force the next frame to be a keyframe (a client keyframe request after an
	/// unrepaired loss) — an upstream force-key-unit event into the encoder.
	pub fn request_keyframe(&self) -> bool {
		if let Some(slot) = self.backend.frames() {
			return slot.with(|e| e.request_keyframe()).is_some();
		}
		let Some(enc) = self.backend.venc() else { return false };
		force_key_unit(enc)
	}

	/// Frames the encoder has put out so far — counted on a pipeline started with
	/// [`start_pipeline`] (its encode meter) and by the app's raw-frame encoder; always 0 on a
	/// portal capture with a gst encoder. The caller's
	/// "no first frame" watchdog reads it.
	pub fn frames_encoded(&self) -> u64 {
		self.encoded.load(Ordering::Relaxed)
	}

	/// Loss-recovery mode: `true` = force a key unit every ~0.5 s (the client asked for the
	/// short GOP / intra refresh; gst encoders can't change their GOP live, so the keyframes
	/// are forced instead), `false` = the element's own key interval.
	pub fn set_short_gop(&self, on: bool) {
		self.short_gop.store(on, Ordering::Relaxed);
	}

	/// The streamed monitor within the output layout, for
	/// [`crate::input::DesktopInput::set_region`]: without it a client's 0..1 pointer spans
	/// every monitor on a multi-monitor host. `None` for a window cast or when the portal /
	/// compositor gives no geometry (then the pointer covers the whole layout, as before).
	pub fn pointer_region(&self) -> Option<PointerRegion> {
		self.pointer_region
	}

	/// The streamed monitor's `(x, y, w, h)` in the compositor's logical layout — which
	/// monitor the person at the host picked in the portal dialog (map it to an index with
	/// [`crate::displays::index_of_rect`]). `None` for a window cast / no portal geometry.
	pub fn stream_rect(&self) -> Option<(i32, i32, i32, i32)> {
		self.stream_rect
	}

	/// Stop the capture: tear the pipeline down and **close the portal session**.
	pub async fn stop(mut self) {
		self.stopped.store(true, Ordering::Relaxed);
		self.backend.shutdown();
		if let Some(session) = self.session.take() {
			let _ = session.close().await;
		}
	}
}

impl Drop for WaylandCapture {
	fn drop(&mut self) {
		self.stopped.store(true, Ordering::Relaxed);
		self.backend.shutdown();
		if let Some(session) = self.session.take() {
			if let Ok(handle) = tokio::runtime::Handle::try_current() {
				handle.spawn(async move {
					let _ = session.close().await;
				});
			}
		}
	}
}

fn clear_cloexec(fd: i32) -> std::io::Result<()> {
	let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
	if flags < 0 {
		return Err(std::io::Error::last_os_error());
	}
	if unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
		return Err(std::io::Error::last_os_error());
	}
	Ok(())
}

/// Closes the portal session if `start` bails out before the capture owns it.
struct SessionCloseGuard(Option<Session<Screencast>>);

impl Drop for SessionCloseGuard {
	fn drop(&mut self) {
		if let Some(session) = self.0.take() {
			if let Ok(handle) = tokio::runtime::Handle::try_current() {
				handle.spawn(async move {
					let _ = session.close().await;
				});
			}
		}
	}
}

/// What the portal offers the person at the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
	/// The screen stream: monitors (and windows — the dialog's own choice), restored from
	/// the session's screen token after its first pick (the host keeps the token per
	/// session: a re-stream skips the dialog, a new connection asks again).
	#[default]
	Screen,
	/// ONE application window (the client's "Pencere" pick): the dialog offers windows
	/// only. Wayland lets no program list or choose other programs' windows, so the person
	/// at the host picks it. The restore token passed and returned is then a WINDOW token
	/// (the caller keeps it apart from the screen's, so a re-stream re-opens the same window
	/// without the dialog, and the screen pick is never replaced by a window). Frames are
	/// scaled into an even `max` box keeping the window's aspect, so a resize never changes
	/// the encoded size.
	Window { max: (u32, u32) },
}

/// Open the portal (with the session's restore token, if any, so the share dialog is
/// skipped after the first time), then run the pipeline in-process — or under the system
/// `gst-launch-1.0` when `system_gst` is set (the caller validated the encoder only there).
/// Returns the capture and the (possibly new) restore token for the caller to keep.
pub async fn start(
	ip: &str,
	port: u16,
	encoder_fragment: &str,
	restore_token: Option<String>,
	system_gst: bool,
) -> anyhow::Result<(WaylandCapture, Option<String>)> {
	start_full(ip, port, encoder_fragment, restore_token, system_gst, Source::Screen, None).await
}

/// [`start`] for a chosen [`Source`] (the restore token is of that source's kind).
pub async fn start_with(
	ip: &str,
	port: u16,
	encoder_fragment: &str,
	restore_token: Option<String>,
	system_gst: bool,
	source: Source,
) -> anyhow::Result<(WaylandCapture, Option<String>)> {
	start_full(ip, port, encoder_fragment, restore_token, system_gst, source, None).await
}

/// [`start`], but first try the app's own encoder on raw NV12 frames (`frames`, see
/// `frames.rs`); when it cannot be built (or the frames never come) the gst-encoder pipeline
/// (`encoder_fragment` to `ip:port`) runs on the same portal session, exactly as `start`.
pub async fn start_with_frames(
	ip: &str,
	port: u16,
	encoder_fragment: &str,
	restore_token: Option<String>,
	system_gst: bool,
	frames: Option<FrameEncoderFactory>,
) -> anyhow::Result<(WaylandCapture, Option<String>)> {
	start_full(ip, port, encoder_fragment, restore_token, system_gst, Source::Screen, frames).await
}

/// The general form of [`start`]: a [`Source`] plus an optional app-side raw-frame encoder
/// (`frames`; a window cast is scaled into its box for it too).
pub async fn start_full(
	ip: &str,
	port: u16,
	encoder_fragment: &str,
	restore_token: Option<String>,
	system_gst: bool,
	source: Source,
	frames: Option<FrameEncoderFactory>,
) -> anyhow::Result<(WaylandCapture, Option<String>)> {
	start_full_with_au(ip, port, encoder_fragment, restore_token, system_gst, source, frames, None).await
}

/// [`start_full`] for an encoder fragment that may put out bare access units instead of RTP
/// (`pipeline::gst::needs_packetizer`, AV1): `on_au` gets each one and the app sends them, `ip` /
/// `port` are then unused. Such a fragment only runs in-process; without a handler, with
/// `system_gst`, or when the in-process GStreamer lacks an element, this fails (before the
/// portal dialog opens, unless `frames` may still serve the stream).
///
/// A failure of the pipeline itself, after the portal gave its stream, is a [`StartError`]
/// inside the `anyhow::Error` (an unavailable or dismissed portal is not).
///
/// An EMPTY `encoder_fragment` = no gst encoder has this codec, only `frames` does.
#[allow(clippy::too_many_arguments)]
pub async fn start_full_with_au(
	ip: &str,
	port: u16,
	encoder_fragment: &str,
	restore_token: Option<String>,
	system_gst: bool,
	source: Source,
	frames: Option<FrameEncoderFactory>,
	on_au: Option<AccessUnitFn>,
) -> anyhow::Result<(WaylandCapture, Option<String>)> {
	start_remembered(ip, port, encoder_fragment, restore_token, system_gst, source, frames, on_au, None).await
}

/// Told, as soon as the portal answered, what brings this share back in a later run of the app:
/// the restore token of a shared MONITOR, or `None` when there is nothing to come back to (the
/// person shared a window, a region or the whole workspace, or the portal keeps no permission).
/// `None` replaces an older token.
pub type RememberFn = Box<dyn FnOnce(Option<String>) + Send>;

/// [`start_full_with_au`] whose permission may outlive the app: with `remember` the portal is
/// asked to keep it until it is revoked (else: while the app runs). Only for a client the host
/// user trusts for good; the caller stores the token and hands it back as `restore_token`.
#[allow(clippy::too_many_arguments)]
pub async fn start_remembered(
	ip: &str,
	port: u16,
	encoder_fragment: &str,
	restore_token: Option<String>,
	system_gst: bool,
	source: Source,
	frames: Option<FrameEncoderFactory>,
	on_au: Option<AccessUnitFn>,
	remember: Option<RememberFn>,
) -> anyhow::Result<(WaylandCapture, Option<String>)> {
	let window = matches!(source, Source::Window { .. });
	// Fixed output size for a window cast: the window's aspect fitted into `max` once the
	// portal says how big it is, else the `max` box itself (letterboxed by `add-borders`).
	let size_for = |cast: Option<(i32, i32)>| match source {
		Source::Screen => None,
		Source::Window { max } => Some(match cast {
			Some((w, h)) if w > 0 && h > 0 => crate::pipeline::fit_within((w as u32, h as u32), max),
			_ => crate::pipeline::fit_within((0, 0), max),
		}),
	};
	// Can the in-process GStreamer build this pipeline at all? (The fd/node/address don't
	// change which elements it needs.) If not, run it under the system gst-launch-1.0.
	let in_process = !system_gst && match gst::init() {
		Ok(()) => {
			let missing = missing_elements(&crate::pipeline::gst::wayland_pipeline_sized(
				0,
				0,
				encoder_fragment,
				ip,
				port,
				size_for(None),
			));
			if !missing.is_empty() {
				tracing::warn!(?missing, "in-process GStreamer lacks elements — using the system gst-launch-1.0");
			}
			missing.is_empty()
		}
		Err(e) => {
			tracing::warn!("in-process GStreamer init failed ({e}) — using the system gst-launch-1.0");
			false
		}
	};
	// Nothing would send this encoder's output. The app's own raw-frame encoder may still run.
	const NO_AU_PATH: &str = "this encoder puts out bare access units: it needs the in-process GStreamer and a handler for them";
	let no_gst_path = if encoder_fragment.is_empty() {
		Some("no GStreamer encoder has this codec")
	} else {
		(crate::pipeline::gst::needs_packetizer(encoder_fragment) && (!in_process || on_au.is_none())).then_some(NO_AU_PATH)
	};
	if let Some(why) = no_gst_path.filter(|_| frames.is_none()) {
		anyhow::bail!(why);
	}
	let (mut guard, node_id, pw_fd, token, stream_rect, cast_size) = open_portal(restore_token, window, remember).await?;
	let size = size_for(cast_size);
	if window {
		tracing::info!(?cast_size, ?size, "wayland window cast");
	}
	let desc = |fd: i32, convert: WaylandConvert| {
		crate::pipeline::gst::wayland_pipeline_conv(fd, node_id, encoder_fragment, ip, port, size, convert)
	};
	// GPU colour conversion for the `va` encoders (hidden-gaps 1.10), in-process only: the
	// first frame has to reach the encoder within `GPU_CONVERT_VERIFY` or the CPU convert
	// takes over on the same portal session (a `vapostproc` that is missing, too old for
	// `add-borders`, or can't negotiate with this PipeWire then costs one short start per
	// process, not the stream: `VA_CONVERT_BROKEN` remembers it). `PULSAR_WAYLAND_CPU_CONVERT=1`
	// skips it.
	let gpu_convert = in_process
		&& crate::pipeline::gst::wayland_convert_for(encoder_fragment) == WaylandConvert::Va
		&& std::env::var("PULSAR_WAYLAND_CPU_CONVERT").as_deref() != Ok("1")
		&& gst::ElementFactory::find("vapostproc").is_some();
	// A window cast has no place in the output layout (the pointer can't be confined to
	// it through uinput), so no pointer region.
	let stream_rect = if window { None } else { stream_rect };
	let pointer_region = stream_rect.and_then(|r| {
		let region = outputs::bounds().and_then(|b| region_in(r, b));
		tracing::info!(?r, ?region, "wayland pointer region");
		region
	});

	// The app's own encoder on raw frames first (in-process GStreamer only).
	let frames_desc = crate::pipeline::gst::wayland_frames_pipeline(pw_fd.as_raw_fd(), node_id, size);
	let mut frames_err = None;
	if let Some(factory) = frames.filter(|_| gst::init().is_ok() && missing_elements(&frames_desc).is_empty()) {
		let dead = Arc::new(AtomicBool::new(false));
		match frames::run(&frames_desc, factory, dead.clone()).await {
			Ok((pipeline, slot)) => {
				let session = guard.0.take().expect("session present on success");
				let short_gop = Arc::new(AtomicBool::new(false));
				let stopped = Arc::new(AtomicBool::new(false));
				spawn_watchers(&pipeline, None, dead.clone(), short_gop.clone(), stopped.clone());
				spawn_frames_short_gop(slot.clone(), dead.clone(), short_gop.clone(), stopped.clone());
				tracing::info!("wayland capture on the app's raw-frame encoder");
				return Ok((
					WaylandCapture {
						encoded: slot.encoded(),
						backend: Backend::Frames { pipeline, slot },
						session: Some(session),
						_pw_fd: Some(pw_fd),
						dead,
						short_gop,
						stopped,
						pointer_region,
						stream_rect: stream_rect.map(|r| (r.x, r.y, r.w, r.h)),
					},
					token,
				));
			}
			Err(e) => {
				tracing::warn!("raw-frame encoder unavailable, using the gst encoder pipeline: {e}");
				frames_err = Some(e);
			}
		}
	}
	if let Some(why) = no_gst_path {
		let why = frames_err.map_or_else(|| why.to_string(), |e| e.to_string());
		return Err(StartError::Failed(why).into());
	}

	// The PipeWire node can lag the portal reply by a moment: retry the pipeline start a
	// few times before giving up (each attempt tears its pipeline down cleanly). A GPU
	// conversion, when there is one, goes first in EVERY slot: a "not PLAYING" failure is
	// usually that start race, not the GPU path, so the next slot tries it again (with the CPU
	// convert right after it in the same slot, in case it was the GPU path after all). Only a
	// failure that says the GPU path itself is broken (bad description, or no frame after
	// PLAYING) drops it, for the rest of this process (`VA_CONVERT_BROKEN`): a re-stream or
	// reconnect doesn't pay the verify wait again.
	let mut va = gpu_convert && !VA_CONVERT_BROKEN.load(Ordering::Relaxed);
	if gpu_convert && !va {
		tracing::info!("wayland GPU colour conversion failed earlier in this process, using the CPU convert");
	}
	let mut last_err: Option<anyhow::Error> = None;
	for attempt in 0..3u32 {
		if attempt > 0 {
			tokio::time::sleep(std::time::Duration::from_millis(300 * attempt as u64)).await;
		}
		let slot: &[WaylandConvert] = if va { &[WaylandConvert::Va, WaylandConvert::Cpu] } else { &[WaylandConvert::Cpu] };
		for &convert in slot {
			let started = if in_process {
				let verify = (convert == WaylandConvert::Va).then_some(GPU_CONVERT_VERIFY);
				run_pipeline(&desc(pw_fd.as_raw_fd(), convert), verify, on_au.clone())
					.await
					.map(|(pipeline, venc)| Backend::InProcess { pipeline, venc })
			} else {
				run_child(&desc(pw_fd.as_raw_fd(), convert))
					.await
					.map(|child| Backend::Child(std::sync::Mutex::new(child)))
					.map_err(WaylandStartError::not_playing)
			};
			match started {
				Ok(backend) => {
					tracing::info!(?convert, in_process, attempt, "wayland capture colour conversion");
					let session = guard.0.take().expect("session present on success");
					let dead = Arc::new(AtomicBool::new(false));
					let short_gop = Arc::new(AtomicBool::new(false));
					let stopped = Arc::new(AtomicBool::new(false));
					if let Backend::InProcess { pipeline, venc } = &backend {
						spawn_watchers(pipeline, venc.clone(), dead.clone(), short_gop.clone(), stopped.clone());
					}
					return Ok((
						WaylandCapture {
							backend,
							session: Some(session),
							_pw_fd: Some(pw_fd),
							encoded: Arc::new(AtomicU64::new(0)),
							dead,
							short_gop,
							stopped,
							pointer_region,
							stream_rect: stream_rect.map(|r| (r.x, r.y, r.w, r.h)),
						},
						token,
					));
				}
				Err(e) if convert == WaylandConvert::Va && e.gpu_path_broken => {
					tracing::warn!(
						"wayland GPU colour conversion (vapostproc) unusable, CPU convert for this process: {}",
						e.err
					);
					VA_CONVERT_BROKEN.store(true, Ordering::Relaxed);
					va = false;
				}
				Err(e) if convert == WaylandConvert::Va => {
					tracing::warn!(attempt, "wayland GPU colour conversion did not start, trying the CPU convert: {}", e.err);
				}
				Err(e) => {
					tracing::warn!(attempt, in_process, "gst pipeline start failed, retrying: {}", e.err);
					last_err = Some(e.err);
				}
			}
		}
	}
	let why = last_err.map_or_else(|| "wayland capture start failed".into(), |e| e.to_string());
	Err(StartError::Failed(why).into())
}

/// Factory names of a `gst-launch` description that the in-process GStreamer can't make
/// (the first word of each `!` segment; caps segments contain a `/` and are skipped).
fn missing_elements(desc: &str) -> Vec<String> {
	desc.split('!')
		.filter_map(|seg| seg.split_whitespace().next())
		.filter(|name| !name.contains('/'))
		.filter(|name| gst::ElementFactory::find(name).is_none())
		.map(str::to_owned)
		.collect()
}

/// Headless check of the IN-PROCESS GStreamer for one encoder fragment (`pulsar --selftest`,
/// CI's AppImage smoke test): every element of the Wayland pipeline must be loadable, and a
/// short `videotestsrc` encode through `encoder_fragment` must reach EOS — which is what
/// actually opens a hardware encoder (VA-API driver, NVENC) rather than just its factory.
pub fn self_check(encoder_fragment: &str) -> Result<(), String> {
	gst::init().map_err(|e| format!("gst init: {e}"))?;
	let full = crate::pipeline::gst::wayland_pipeline(0, 0, encoder_fragment, "127.0.0.1", 9);
	let missing = missing_elements(&full);
	if !missing.is_empty() {
		return Err(format!("missing elements: {}", missing.join(", ")));
	}
	let desc = format!(
		"videotestsrc num-buffers=30 ! video/x-raw,width=640,height=360,framerate=30/1 \
		 ! videoconvert ! {} ! {encoder_fragment} ! fakesink sync=false",
		crate::pipeline::gst::ENCODER_INPUT_CAPS
	);
	let pipeline = gst::parse::launch(&desc)
		.map_err(|e| format!("parse: {e}"))?
		.downcast::<gst::Pipeline>()
		.map_err(|_| "not a pipeline".to_string())?;
	let bus = pipeline.bus().ok_or("no bus")?;
	let res = match pipeline.set_state(gst::State::Playing) {
		Err(e) => Err(format!("start: {e}")),
		Ok(_) => match bus.timed_pop_filtered(
			gst::ClockTime::from_seconds(15),
			&[gst::MessageType::Eos, gst::MessageType::Error],
		) {
			None => Err("timed out".into()),
			Some(m) => match m.view() {
				gst::MessageView::Error(e) => Err(format!("{}", e.error())),
				_ => Ok(()),
			},
		},
	};
	let _ = pipeline.set_state(gst::State::Null);
	res
}

/// File-name prefix of the AppImage's own GStreamer registry (`GST_REGISTRY_1_0`, set by the
/// desktop app at startup): it lives outside `$APPDIR`, so [`use_system_gst_env`] matches it
/// by name.
pub const APPIMAGE_REGISTRY_PREFIX: &str = "registry.appimage.";

/// Environment variables an AppImage points at its bundled GStreamer.
const BUNDLED_ENV: &[&str] = &[
	"GST_PLUGIN_SYSTEM_PATH",
	"GST_PLUGIN_SYSTEM_PATH_1_0",
	"GST_PLUGIN_PATH",
	"GST_PLUGIN_PATH_1_0",
	"GST_PLUGIN_SCANNER",
	"GST_PLUGIN_SCANNER_1_0",
	"GST_PTP_HELPER",
	"GST_PTP_HELPER_1_0",
	"GST_REGISTRY",
	"GST_REGISTRY_1_0",
];

/// Make `cmd` (a SYSTEM gst tool) see the system's own plugins: drop every
/// variable from [`BUNDLED_ENV`] that points into the running AppImage (`$APPDIR`, or its
/// registry file, [`APPIMAGE_REGISTRY_PREFIX`]) and `$APPDIR` entries of `LD_LIBRARY_PATH`/`PATH`. The
/// system 1.2x tools can't load the AppImage's 1.20 plugins and vice versa. Variables the
/// user set themselves (not under `$APPDIR`) are kept; a no-op outside an AppImage.
pub fn use_system_gst_env(cmd: &mut std::process::Command) {
	let Some(appdir) = std::env::var_os("APPDIR").filter(|d| !d.is_empty()) else { return };
	let appdir = appdir.to_string_lossy().into_owned();
	for key in BUNDLED_ENV {
		if std::env::var(key).is_ok_and(|v| v.contains(&appdir) || v.contains(APPIMAGE_REGISTRY_PREFIX)) {
			cmd.env_remove(key);
		}
	}
	// linuxdeploy's hook sets this one to a bare "no" (no path to match): drop it too.
	if std::env::var("GST_REGISTRY_REUSE_PLUGIN_SCANNER").is_ok_and(|v| v == "no") {
		cmd.env_remove("GST_REGISTRY_REUSE_PLUGIN_SCANNER");
	}
	// The AppImage's AppRun puts `$APPDIR/usr/lib…` on LD_LIBRARY_PATH (a system tool would
	// load the bundled libgstreamer 1.20 and die) and `$APPDIR/usr/bin` first on PATH (a bare
	// `gst-launch-1.0` would BE the bundled one — std resolves the program with the PATH set
	// here).
	for key in ["LD_LIBRARY_PATH", "PATH"] {
		let Ok(cur) = std::env::var(key) else { continue };
		let kept: Vec<&str> = cur
			.split(':')
			.filter(|d| !d.is_empty() && !d.starts_with(&appdir))
			.collect();
		if kept.is_empty() {
			cmd.env_remove(key);
		} else {
			cmd.env(key, kept.join(":"));
		}
	}
}

/// Run the pipeline under the system `gst-launch-1.0` (the in-process GStreamer can't).
/// The PipeWire fd is inherited (its CLOEXEC is cleared in `open_portal`). Up once the
/// child is still alive after a short grace period; its stderr goes to the log.
async fn run_child(desc: &str) -> anyhow::Result<std::process::Child> {
	use std::io::BufRead;
	use std::os::unix::process::CommandExt;
	let mut cmd = std::process::Command::new("gst-launch-1.0");
	cmd.arg("-q")
		.args(desc.split_whitespace())
		.stdin(std::process::Stdio::null())
		.stdout(std::process::Stdio::null())
		.stderr(std::process::Stdio::piped());
	use_system_gst_env(&mut cmd);
	// Die with the app instead of streaming on as an orphan.
	unsafe {
		cmd.pre_exec(|| {
			// SAFETY: async-signal-safe libc call only.
			libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0);
			Ok(())
		});
	}
	let mut child = cmd.spawn().map_err(|e| {
		anyhow::anyhow!("gst-launch-1.0 failed to start (is GStreamer installed?): {e}")
	})?;
	if let Some(stderr) = child.stderr.take() {
		std::thread::spawn(move || {
			for line in std::io::BufReader::new(stderr).lines().map_while(Result::ok) {
				tracing::warn!("gst-launch-1.0: {line}");
			}
		});
	}
	tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
	match child.try_wait() {
		Ok(None) => Ok(child),
		Ok(Some(status)) => Err(anyhow::anyhow!(
			"gst-launch-1.0 exited ({status}) — are the pipewire/x264/rtp GStreamer plugins installed?"
		)),
		Err(e) => Err(anyhow::anyhow!("could not read gst-launch-1.0 status: {e}")),
	}
}

/// The portal's answer: session guard, PipeWire node, remote fd, restore token, the
/// monitor's layout rect, and the cast's size (any source type).
type PortalCast = (SessionCloseGuard, u32, OwnedFd, Option<String>, Option<Rect>, Option<(i32, i32)>);

/// `window`: offer windows only (see [`Source::Window`]).
async fn open_portal(
	restore_token: Option<String>,
	window: bool,
	remember: Option<RememberFn>,
) -> anyhow::Result<PortalCast> {
	let persist = persist_mode(remember.is_some());
	let proxy: Screencast = Screencast::with_connection(portal_connection().await?).await?;
	let session: Session<Screencast> = proxy.create_session(Default::default()).await?;
	let guard = SessionCloseGuard(Some(session));
	let sources = if window { SourceType::WINDOW } else { SourceType::MONITOR | SourceType::WINDOW };
	let (node_id, pw_fd, token, rect, size) = async {
		let session = guard.0.as_ref().expect("session present");
		proxy
			.select_sources(
				session,
				SelectSourcesOptions::default()
					.set_cursor_mode(CursorMode::EMBEDDED)
					.set_sources(sources)
					.set_multiple(false)
					.set_restore_token(restore_token.as_deref())
					.set_persist_mode(persist),
			)
			.await?;
		let response = proxy
			.start(session, None, Default::default())
			.await?
			.response()?;
		let stream = response
			.streams()
			.first()
			.ok_or_else(|| anyhow::anyhow!("portal returned no screencast stream"))?;
		let node_id = stream.pipe_wire_node_id();
		// Monitor casts carry the output's place in the compositor's logical layout.
		let rect = match (stream.position(), stream.size()) {
			(Some((x, y)), Some((w, h))) if w > 0 && h > 0 => Some(Rect { x, y, w, h }),
			_ => None,
		};
		let size = stream.size();
		let token = response.restore_token().map(|s| s.to_string());
		// Before anything else can fail: the portal has already replaced the old permission.
		if let Some(remember) = remember {
			remember(token.clone().filter(|_| is_monitor(stream.source_type(), rect.is_some())));
		}

		let pw_fd: OwnedFd = proxy
			.open_pipe_wire_remote(session, Default::default())
			.await?;
		clear_cloexec(pw_fd.as_raw_fd())?;
		Ok::<_, anyhow::Error>((node_id, pw_fd, token, rect, size))
	}
	.await?;
	Ok((guard, node_id, pw_fd, token, rect, size))
}

/// The name of the `.desktop` file the packages install.
const APP_ID: &str = "Pulsar";

/// The process's one connection for screen casts, registered with the portal as [`APP_ID`]. The
/// portal keeps permissions per app and otherwise guesses it from how the process was started, so
/// a share remembered after a start from the menu would be unknown after one from a terminal. One
/// connection for all: the registration, and the tokens that only live while the app runs, belong
/// to it. An older portal (no Registry interface) or a missing `.desktop` file leaves the guess.
async fn portal_connection() -> anyhow::Result<zbus::Connection> {
	static CONN: tokio::sync::OnceCell<zbus::Connection> = tokio::sync::OnceCell::const_new();
	let conn = CONN
		.get_or_try_init(|| async {
			let conn = zbus::Connection::session().await?;
			// Not `ashpd::register_host_app`: it only takes ids with a dot in them.
			let none = std::collections::HashMap::<&str, zbus::Variant<'_>>::new();
			let res = conn
				.call_method(
					Some("org.freedesktop.portal.Desktop"),
					"/org/freedesktop/portal/desktop",
					Some("org.freedesktop.host.portal.Registry"),
					"Register",
					&(APP_ID, none),
				)
				.await;
			match res {
				Ok(_) => tracing::info!("portal: registered as {APP_ID}"),
				Err(e) => tracing::info!("portal: not registered as {APP_ID}: {e}"),
			}
			Ok::<_, zbus::Error>(conn)
		})
		.await?;
	Ok(conn.clone())
}

/// How long the portal keeps the permission of a cast.
fn persist_mode(remember: bool) -> PersistMode {
	if remember {
		PersistMode::ExplicitlyRevoked
	} else {
		PersistMode::Application
	}
}

/// Does the cast show one monitor? Only those have a place in the layout: KDE also calls a region
/// and the whole workspace a monitor, but without one.
fn is_monitor(source: Option<SourceType>, has_place: bool) -> bool {
	has_place && source.is_none_or(|s| s == SourceType::MONITOR)
}

/// A rectangle in the compositor's logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Rect {
	x: i32,
	y: i32,
	w: i32,
	h: i32,
}

/// `r` as fractions of `bounds`; `None` unless `r` lies inside `bounds`.
fn region_in(r: Rect, bounds: Rect) -> Option<PointerRegion> {
	if bounds.w <= 0
		|| bounds.h <= 0
		|| r.x < bounds.x
		|| r.y < bounds.y
		|| r.x + r.w > bounds.x + bounds.w
		|| r.y + r.h > bounds.y + bounds.h
	{
		return None;
	}
	// Pixel centres of the first and last pixel, so 1.0 lands on the monitor's last pixel
	// and not on the first pixel of its right/bottom neighbour.
	let (bw, bh) = (bounds.w as f64, bounds.h as f64);
	Some(PointerRegion {
		x: ((r.x - bounds.x) as f64 + 0.5) / bw,
		y: ((r.y - bounds.y) as f64 + 0.5) / bh,
		w: (r.w - 1).max(0) as f64 / bw,
		h: (r.h - 1).max(0) as f64 / bh,
	})
}

/// The output layout via xdg-output (logical position + size per output, the same space
/// the portal reports the stream in).
mod outputs {
	use super::Rect;
	use wayland_client::protocol::{wl_output, wl_registry};
	use wayland_client::{Connection, Dispatch, QueueHandle};
	use wayland_protocols::xdg::xdg_output::zv1::client::{
		zxdg_output_manager_v1::ZxdgOutputManagerV1, zxdg_output_v1, zxdg_output_v1::ZxdgOutputV1,
	};

	#[derive(Default)]
	struct State {
		outputs: Vec<wl_output::WlOutput>,
		manager: Option<ZxdgOutputManagerV1>,
		rects: Vec<Rect>,
	}

	impl Dispatch<wl_registry::WlRegistry, ()> for State {
		fn event(
			state: &mut Self,
			registry: &wl_registry::WlRegistry,
			event: wl_registry::Event,
			_: &(),
			_: &Connection,
			qh: &QueueHandle<Self>,
		) {
			if let wl_registry::Event::Global { name, interface, version } = event {
				match interface.as_str() {
					"wl_output" => state.outputs.push(registry.bind(name, version.min(4), qh, ())),
					"zxdg_output_manager_v1" => state.manager = Some(registry.bind(name, version.min(3), qh, ())),
					_ => {}
				}
			}
		}
	}

	impl Dispatch<wl_output::WlOutput, ()> for State {
		fn event(_: &mut Self, _: &wl_output::WlOutput, _: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
	}

	impl Dispatch<ZxdgOutputManagerV1, ()> for State {
		fn event(
			_: &mut Self,
			_: &ZxdgOutputManagerV1,
			_: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event,
			_: &(),
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
		}
	}

	impl Dispatch<ZxdgOutputV1, usize> for State {
		fn event(
			state: &mut Self,
			_: &ZxdgOutputV1,
			event: zxdg_output_v1::Event,
			idx: &usize,
			_: &Connection,
			_: &QueueHandle<Self>,
		) {
			let Some(r) = state.rects.get_mut(*idx) else { return };
			match event {
				zxdg_output_v1::Event::LogicalPosition { x, y } => (r.x, r.y) = (x, y),
				zxdg_output_v1::Event::LogicalSize { width, height } => (r.w, r.h) = (width, height),
				_ => {}
			}
		}
	}

	/// Bounding box of all outputs, `None` without a Wayland connection / xdg-output.
	pub(super) fn bounds() -> Option<Rect> {
		let conn = Connection::connect_to_env().ok()?;
		let mut queue = conn.new_event_queue();
		let qh = queue.handle();
		conn.display().get_registry(&qh, ());
		let mut state = State::default();
		queue.roundtrip(&mut state).ok()?;
		let manager = state.manager.clone()?;
		state.rects = vec![Rect { x: 0, y: 0, w: 0, h: 0 }; state.outputs.len()];
		for (i, o) in state.outputs.clone().iter().enumerate() {
			manager.get_xdg_output(o, &qh, i);
		}
		queue.roundtrip(&mut state).ok()?;
		let rects: Vec<Rect> = state.rects.into_iter().filter(|r| r.w > 0 && r.h > 0).collect();
		let x0 = rects.iter().map(|r| r.x).min()?;
		let y0 = rects.iter().map(|r| r.y).min()?;
		let x1 = rects.iter().map(|r| r.x + r.w).max()?;
		let y1 = rects.iter().map(|r| r.y + r.h).max()?;
		Some(Rect { x: x0, y: y0, w: x1 - x0, h: y1 - y0 })
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_a_monitor_share_outlives_the_app_and_only_when_asked() {
		assert_eq!(persist_mode(false), PersistMode::Application);
		assert_eq!(persist_mode(true), PersistMode::ExplicitlyRevoked);
		assert!(is_monitor(Some(SourceType::MONITOR), true));
		assert!(!is_monitor(Some(SourceType::MONITOR), false));
		assert!(!is_monitor(Some(SourceType::WINDOW), true));
		assert!(is_monitor(None, true));
		assert!(!is_monitor(None, false));
	}

	#[test]
	fn region_of_one_monitor_in_a_three_monitor_layout() {
		// 2560x1440 + 2560x1440 side by side, 1920x1200 below the first.
		let bounds = Rect { x: 0, y: 0, w: 5120, h: 2640 };
		let r = region_in(Rect { x: 2560, y: 0, w: 2560, h: 1440 }, bounds).unwrap();
		let px = |f: f64, size: f64| (f * size).floor();
		// 0 → the monitor's first pixel, 1 → its last pixel (never the neighbour's first).
		assert_eq!((px(r.x, 5120.0), px(r.y, 2640.0)), (2560.0, 0.0));
		assert_eq!((px(r.x + r.w, 5120.0), px(r.y + r.h, 2640.0)), (5119.0, 1439.0));
		let left = region_in(Rect { x: 0, y: 0, w: 2560, h: 1440 }, bounds).unwrap();
		assert_eq!(px(left.x + left.w, 5120.0), 2559.0);
		assert!(region_in(Rect { x: 4000, y: 0, w: 2560, h: 1440 }, bounds).is_none());
	}

	#[test]
	fn missing_elements_names_unknown_factories_and_skips_caps() {
		gst::init().unwrap();
		let desc = "videotestsrc ! video/x-raw,format=NV12 ! pulsar-no-such-element name=x ! fakesink sync=false";
		assert_eq!(missing_elements(desc), vec!["pulsar-no-such-element".to_string()]);
		assert!(missing_elements("videotestsrc num-buffers=1 ! fakesink").is_empty());
	}

	/// Needs a live Wayland session: `cargo test -p pulsar-core --lib live_output_bounds -- --ignored --nocapture`.
	#[test]
	#[ignore]
	fn live_output_bounds() {
		println!("output bounds: {:?}", outputs::bounds());
	}
}

/// How long a GPU-conversion pipeline gets to deliver its first frame to the encoder before
/// the CPU convert takes over. PipeWire sends the cast's first frame on connect and
/// `keepalive-time=1000` repeats the last one every second, so a working pipeline is far
/// inside this.
const GPU_CONVERT_VERIFY: std::time::Duration = std::time::Duration::from_secs(3);

/// Set once the GPU colour conversion failed in a way that is not the PipeWire start race:
/// later starts in this process (re-streams, reconnects) go straight to the CPU convert.
static VA_CONVERT_BROKEN: AtomicBool = AtomicBool::new(false);

/// A failed pipeline start. `gpu_path_broken`: the description itself failed (parse) or the
/// failure came after PLAYING (no frame reached the encoder), so not the PipeWire node
/// lagging the portal reply (that fails the state change and is worth a retry).
struct WaylandStartError {
	err: anyhow::Error,
	gpu_path_broken: bool,
}

impl WaylandStartError {
	fn not_playing(err: anyhow::Error) -> Self {
		Self { err, gpu_path_broken: false }
	}
	fn broken(err: anyhow::Error) -> Self {
		Self { err, gpu_path_broken: true }
	}
}

/// Sets a pipeline that is still being started to NULL when it goes out of scope. The start
/// future can be dropped at its await point (the caller cancels during the verify wait), and
/// a PLAYING pipeline dropped without this keeps its streaming threads, VA contexts and
/// PipeWire stream alive for the life of the process.
struct NullOnDrop(Option<gst::Pipeline>);

impl NullOnDrop {
	fn get(&self) -> &gst::Pipeline {
		self.0.as_ref().expect("pipeline present until disarmed")
	}
	fn disarm(mut self) -> gst::Pipeline {
		self.0.take().expect("pipeline present until disarmed")
	}
}

impl Drop for NullOnDrop {
	fn drop(&mut self) {
		if let Some(p) = self.0.take() {
			let _ = p.set_state(gst::State::Null);
		}
	}
}

fn bus_error(pipeline: &gst::Pipeline) -> Option<String> {
	pipeline
		.bus()
		.and_then(|b| b.pop_filtered(&[gst::MessageType::Error]))
		.and_then(|m| match m.view() {
			gst::MessageView::Error(e) => Some(format!("{}", e.error())),
			_ => None,
		})
}

/// Build the pipeline from the same description string the `gst-launch` path used, set it
/// PLAYING and confirm it really got there (a PipeWire node that isn't ready fails the
/// state change instead of streaming). Returns the pipeline + the encoder element.
/// `verify`: also wait (bounded) until a buffer reaches the encoder's sink pad. Caps
/// negotiation only happens once data flows, so a live source reaches PLAYING even when the
/// elements behind it can never agree on a format.
///
/// Cancel-safe: dropping the future at its await point sets the pipeline to NULL.
async fn run_pipeline(
	desc: &str,
	verify: Option<std::time::Duration>,
	on_au: Option<AccessUnitFn>,
) -> Result<(gst::Pipeline, Option<gst::Element>), WaylandStartError> {
	let (pipeline, venc) = parse_pipeline(desc).map_err(WaylandStartError::broken)?;
	au::attach(&pipeline, on_au).map_err(|e| WaylandStartError::broken(anyhow::anyhow!(e)))?;
	let first_buffer = Arc::new(AtomicBool::new(false));
	if verify.is_some() {
		let Some(pad) = venc.as_ref().and_then(|e| e.static_pad("sink")) else {
			return Err(WaylandStartError::broken(anyhow::anyhow!("no encoder sink pad to verify the pipeline on")));
		};
		let seen = first_buffer.clone();
		let _ = pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
			seen.store(true, Ordering::SeqCst);
			gst::PadProbeReturn::Remove
		});
	}
	let pipeline = NullOnDrop(Some(pipeline));
	pipeline
		.get()
		.set_state(gst::State::Playing)
		.map_err(|e| WaylandStartError::not_playing(anyhow::anyhow!("gst pipeline could not start: {e}")))?;
	// The state change is async (PipeWire has to link the node): wait for PLAYING, bounded.
	let (res, cur, _pending) = pipeline.get().state(gst::ClockTime::from_seconds(3));
	if res.is_err() || cur != gst::State::Playing {
		let msg = bus_error(pipeline.get()).unwrap_or_else(|| format!("state {cur:?}"));
		return Err(WaylandStartError::not_playing(anyhow::anyhow!(
			"gst pipeline failed to reach PLAYING (pipewire/portal node not ready?): {msg}"
		)));
	}
	if let Some(limit) = verify {
		let deadline = std::time::Instant::now() + limit;
		while !first_buffer.load(Ordering::SeqCst) {
			let err = bus_error(pipeline.get());
			if err.is_some() || std::time::Instant::now() >= deadline {
				return Err(WaylandStartError::broken(anyhow::anyhow!(
					"no frame reached the encoder: {}",
					err.unwrap_or_else(|| format!("timed out after {limit:?}"))
				)));
			}
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	}
	Ok((pipeline.disarm(), venc))
}

/// Parse a `gst-launch` description into a pipeline (state NULL) + its `venc` encoder.
fn parse_pipeline(desc: &str) -> anyhow::Result<(gst::Pipeline, Option<gst::Element>)> {
	let element = gst::parse::launch(desc)
		.map_err(|e| anyhow::anyhow!("gst pipeline parse failed (gstreamer plugins kurulu mu?): {e}"))?;
	let pipeline = element
		.downcast::<gst::Pipeline>()
		.map_err(|_| anyhow::anyhow!("gst pipeline description did not build a pipeline"))?;
	let venc = pipeline.by_name(ENCODER_NAME);
	if venc.is_none() {
		tracing::warn!("gst pipeline has no `{ENCODER_NAME}` element — live bitrate/keyframe controls disabled");
	}
	Ok((pipeline, venc))
}

/// Change a gst encoder's target bitrate live. Handles the property vocabulary of the
/// elements `pipeline::gst::encoder_fragment` can emit: `bitrate` in kbit/s on x264enc /
/// vaapih26xenc / the `va` and NVENC encoders, `bps` in bit/s on the Rockchip mpp encoders (which
/// apply a changed property on their next frame). `false` when the element has neither.
fn set_encoder_bitrate(enc: &gst::Element, kbps: u32) -> bool {
	if enc.find_property("bitrate").is_some() {
		enc.set_property_from_str("bitrate", &kbps.max(1).to_string());
		true
	} else if enc.find_property("bps").is_some() {
		enc.set_property_from_str("bps", &kbps.max(1).saturating_mul(1000).to_string());
		true
	} else {
		false
	}
}

/// Ask a gst encoder for a keyframe now: an upstream force-key-unit event (with headers),
/// which `GstVideoEncoder` subclasses — mpph26xenc included — turn into an IDR.
fn force_key_unit(enc: &gst::Element) -> bool {
	let ev = gstreamer_video::UpstreamForceKeyUnitEvent::builder()
		.all_headers(true)
		.build();
	enc.send_event(ev)
}

/// The short-GOP timer of a raw-frame capture: a keyframe request to the app's encoder every
/// 500 ms while recovery mode is on (the gst path sends force-key-unit events instead).
fn spawn_frames_short_gop(
	slot: Arc<frames::Slot>,
	dead: Arc<AtomicBool>,
	short_gop: Arc<AtomicBool>,
	stopped: Arc<AtomicBool>,
) {
	let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
	handle.spawn(async move {
		let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
		tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
		while !stopped.load(Ordering::Relaxed) {
			tick.tick().await;
			if short_gop.load(Ordering::Relaxed) && !dead.load(Ordering::Relaxed) {
				slot.with(|e| e.request_keyframe());
			}
		}
	});
}

/// Helper tasks for a running pipeline: (1) drain the bus and flag errors / EOS, (2) the
/// short-GOP timer that forces a key unit every 500 ms while recovery mode is on. Both
/// exit when the capture is stopped.
fn spawn_watchers(
	pipeline: &gst::Pipeline,
	venc: Option<gst::Element>,
	dead: Arc<AtomicBool>,
	short_gop: Arc<AtomicBool>,
	stopped: Arc<AtomicBool>,
) {
	let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
	if let Some(bus) = pipeline.bus() {
		let dead = dead.clone();
		let stopped = stopped.clone();
		handle.spawn(async move {
			while !stopped.load(Ordering::Relaxed) {
				while let Some(msg) = bus.pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos]) {
					match msg.view() {
						gst::MessageView::Error(e) => {
							tracing::error!(
								src = ?e.src().map(|s| s.path_string()),
								"wayland gst pipeline error: {} ({:?})",
								e.error(),
								e.debug()
							);
							dead.store(true, Ordering::Relaxed);
						}
						gst::MessageView::Eos(_) => {
							tracing::warn!("wayland gst pipeline reached EOS");
							dead.store(true, Ordering::Relaxed);
						}
						_ => {}
					}
				}
				tokio::time::sleep(std::time::Duration::from_millis(250)).await;
			}
		});
	}
	if let Some(enc) = venc {
		handle.spawn(async move {
			let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
			tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
			while !stopped.load(Ordering::Relaxed) {
				tick.tick().await;
				if short_gop.load(Ordering::Relaxed) && !dead.load(Ordering::Relaxed) {
					let _ = force_key_unit(&enc);
				}
			}
		});
	}
}
