//! Raw-frame capture: the portal's PipeWire stream (Wayland) or `ximagesrc` (X11,
//! [`start_frames`]) converted to NV12 in GStreamer and
//! handed, frame by frame, to an encoder the APP supplies ([`FrameEncoder`]) instead of a gst
//! encoder element.
//!
//! Why: the gst encoders (`nvh264enc`, `vah264enc`, `x264enc`, …) cannot invalidate a reference
//! frame. The desktop app's NVENC SDK encoder can (reference-frame invalidation heals a
//! client-reported loss without a keyframe), so on an NVIDIA host the app plugs that in here
//! and packetizes the stream itself. Pipeline:
//!
//! ```text
//! pipewiresrc | ximagesrc ! queue leaky ! videoconvert n-threads=0 [! videoscale] ! video/x-raw,format=NV12,colorimetry=bt709 ! fakesink (handoff)
//! ```
//!
//! The encoder is built on the first frame (its size is the cast's, known only then) by the
//! app's [`FrameEncoderFactory`], and rebuilt when the size changes (a resolution change of the
//! streamed monitor; a window cast is scaled to a fixed size). `start` waits for that first build: when it fails the caller falls back to
//! the gst-encoder pipeline on the same portal session, so the client never sees the attempt.
//!
//! Untested on real hardware (no Linux + NVIDIA test host yet).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;

use super::live::{EncodeMsFn, StartError};
use super::{missing_elements, Backend, WaylandCapture};
use crate::pipeline::gst::FRAME_SINK_NAME as SINK_NAME;

/// One NV12 picture in system memory (GStreamer's mapped buffer, valid for the call only).
pub struct RawFrame<'a> {
	pub width: u32,
	pub height: u32,
	/// Luma plane and its row stride in bytes.
	pub y: &'a [u8],
	pub y_stride: usize,
	/// Interleaved CbCr plane (half height) and its row stride in bytes.
	pub uv: &'a [u8],
	pub uv_stride: usize,
}

/// An encoder that takes raw NV12 frames and sends the stream itself (RTP to the session's
/// video port). Called from GStreamer's streaming thread for the frames and from the session
/// handlers for the controls — never at the same time (one mutex around it).
pub trait FrameEncoder: Send {
	/// Encode and send one frame. An `Err` drops that frame (logged, rate-limited).
	fn encode(&mut self, frame: &RawFrame<'_>) -> Result<(), String>;
	/// Live target bitrate (kbit/s); `false` when refused.
	fn set_bitrate(&mut self, kbps: u32) -> bool;
	/// The next frame is a keyframe (with parameter sets).
	fn request_keyframe(&mut self);
	/// Reference-frame invalidation for the lost RTP packets `first..=last`; `false` when the
	/// encoder declined (out of reach, no RFI) — the client then asks for a keyframe itself.
	fn request_rfi(&mut self, first: u16, last: u16) -> bool;
}

/// Builds the encoder for a `width × height` stream (called on the streaming thread).
pub type FrameEncoderFactory = Box<dyn FnMut(u32, u32) -> Result<Box<dyn FrameEncoder>, String> + Send>;

/// The encoder slot the streaming thread and the controls share.
pub(crate) struct Slot {
	enc: Mutex<SlotState>,
	/// The first encoder was built (start may return).
	ready: AtomicBool,
	/// A build failed (start falls back; mid-stream it marks the capture dead).
	failed: Mutex<Option<String>>,
	dead: Arc<AtomicBool>,
	/// Frames the encoder took ([`WaylandCapture::frames_encoded`]).
	encoded: Arc<AtomicU64>,
}

struct SlotState {
	factory: FrameEncoderFactory,
	enc: Option<Box<dyn FrameEncoder>>,
	size: (u32, u32),
	last_err_log: Option<Instant>,
	meter: Meter,
}

/// The smoothed time one `encode` call takes, reported about once a second.
struct Meter {
	report: Option<EncodeMsFn>,
	ema_ms: f32,
	last: Instant,
}

impl Meter {
	fn new(report: Option<EncodeMsFn>) -> Self {
		Self { report, ema_ms: 0.0, last: Instant::now() }
	}

	fn add(&mut self, took: Duration) {
		let Some(report) = &self.report else { return };
		let ms = took.as_secs_f32() * 1000.0;
		self.ema_ms = if self.ema_ms == 0.0 { ms } else { self.ema_ms * 0.9 + ms * 0.1 };
		if self.last.elapsed() >= Duration::from_secs(1) {
			self.last = Instant::now();
			report(self.ema_ms);
		}
	}
}

impl Slot {
	fn new(factory: FrameEncoderFactory, dead: Arc<AtomicBool>, on_encode_ms: Option<EncodeMsFn>) -> Arc<Self> {
		Arc::new(Self {
			enc: Mutex::new(SlotState {
				factory,
				enc: None,
				size: (0, 0),
				last_err_log: None,
				meter: Meter::new(on_encode_ms),
			}),
			ready: AtomicBool::new(false),
			failed: Mutex::new(None),
			dead,
			encoded: Arc::default(),
		})
	}

	pub(crate) fn encoded(&self) -> Arc<AtomicU64> {
		self.encoded.clone()
	}

	/// Run `f` on the live encoder (no-op `None` before the first frame).
	pub(crate) fn with<R>(&self, f: impl FnOnce(&mut (dyn FrameEncoder + 'static)) -> R) -> Option<R> {
		let mut st = self.enc.lock().unwrap_or_else(|e| e.into_inner());
		st.enc.as_mut().map(|e| f(e.as_mut()))
	}

	fn on_frame(&self, frame: &RawFrame<'_>) {
		if self.dead.load(Ordering::Relaxed) {
			return;
		}
		let mut st = self.enc.lock().unwrap_or_else(|e| e.into_inner());
		let size = (frame.width, frame.height);
		if st.enc.is_none() || st.size != size {
			// Drop the old one first (frees its NVENC session before a new one opens).
			st.enc = None;
			match (st.factory)(size.0, size.1) {
				Ok(e) => {
					tracing::info!(w = size.0, h = size.1, "raw-frame encoder built");
					st.enc = Some(e);
					st.size = size;
					self.ready.store(true, Ordering::SeqCst);
				}
				Err(e) => {
					tracing::warn!(w = size.0, h = size.1, "raw-frame encoder build failed: {e}");
					*self.failed.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
					if self.ready.load(Ordering::SeqCst) {
						// Mid-stream (a resize): nothing encodes any more.
						self.dead.store(true, Ordering::Relaxed);
					}
					return;
				}
			}
		}
		let t0 = Instant::now();
		let r = st.enc.as_deref_mut().map(|e| e.encode(frame));
		if let Some(Ok(())) = r {
			self.encoded.fetch_add(1, Ordering::Relaxed);
			st.meter.add(t0.elapsed());
		}
		if let Some(Err(e)) = r {
			let due = st.last_err_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
			if due {
				tracing::warn!("raw-frame encode failed: {e}");
				st.last_err_log = Some(Instant::now());
			}
		}
	}
}

/// The NV12 planes of a mapped frame, if the layout is the packed two-plane one.
fn planes<'a>(f: &'a gst_video::VideoFrameRef<&gst::BufferRef>) -> Option<RawFrame<'a>> {
	if f.format() != gst_video::VideoFormat::Nv12 || f.n_planes() < 2 {
		return None;
	}
	let strides = f.plane_stride();
	let (sy, suv) = (*strides.first()?, *strides.get(1)?);
	if sy <= 0 || suv <= 0 {
		return None;
	}
	Some(RawFrame {
		width: f.width(),
		height: f.height(),
		y: f.plane_data(0).ok()?,
		y_stride: sy as usize,
		uv: f.plane_data(1).ok()?,
		uv_stride: suv as usize,
	})
}

/// Parse a raw-frame description (state NULL) and connect its sink to the encoder slot.
fn build(
	desc: &str,
	factory: FrameEncoderFactory,
	dead: Arc<AtomicBool>,
	on_encode_ms: Option<EncodeMsFn>,
) -> anyhow::Result<(gst::Pipeline, Arc<Slot>)> {
	let pipeline = gst::parse::launch(desc)
		.map_err(|e| anyhow::anyhow!("raw-frame pipeline parse failed: {e}"))?
		.downcast::<gst::Pipeline>()
		.map_err(|_| anyhow::anyhow!("raw-frame description did not build a pipeline"))?;
	let sink = pipeline
		.by_name(SINK_NAME)
		.ok_or_else(|| anyhow::anyhow!("raw-frame pipeline has no sink"))?;
	let slot = Slot::new(factory, dead, on_encode_ms);
	let s = slot.clone();
	// The caps of the sink pad, parsed once per change.
	let info: Mutex<Option<(gst::Caps, gst_video::VideoInfo)>> = Mutex::new(None);
	sink.connect("handoff", false, move |vals| {
		let buf = vals.get(1).and_then(|v| v.get::<gst::Buffer>().ok())?;
		let pad = vals.get(2).and_then(|v| v.get::<gst::Pad>().ok())?;
		let caps = pad.current_caps()?;
		let mut cached = info.lock().unwrap_or_else(|e| e.into_inner());
		if cached.as_ref().is_none_or(|(c, _)| *c != caps) {
			let vi = gst_video::VideoInfo::from_caps(&caps).ok()?;
			*cached = Some((caps, vi));
		}
		let (_, vi) = cached.as_ref()?;
		let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf.as_ref(), vi).ok()?;
		if let Some(raw) = planes(&frame) {
			s.on_frame(&raw);
		}
		None
	});
	Ok((pipeline, slot))
}

/// The X11 twin of the portal's raw-frame capture: run `desc`
/// (`pipeline::gst::x11_frames_pipeline`) in this process and encode its frames with the app's
/// encoder. Same handle and rules as [`super::start_pipeline`] (blocking, no tokio runtime
/// needed, returns after the first encoded frame), and [`WaylandCapture::request_rfi`] works.
pub fn start_frames(
	desc: &str,
	factory: FrameEncoderFactory,
	on_encode_ms: Option<EncodeMsFn>,
	first_frame_within: Duration,
) -> Result<WaylandCapture, StartError> {
	gst::init().map_err(|e| StartError::Unavailable(format!("init failed: {e}")))?;
	let missing = missing_elements(desc);
	if !missing.is_empty() {
		return Err(StartError::Unavailable(format!("lacks elements: {}", missing.join(", "))));
	}
	let dead = Arc::new(AtomicBool::new(false));
	let (pipeline, slot) =
		build(desc, factory, dead.clone(), on_encode_ms).map_err(|e| StartError::Unavailable(e.to_string()))?;
	let (short_gop, stopped) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
	let error: Arc<Mutex<Option<String>>> = Arc::default();
	// Owns the pipeline from here on: an early return drops it, which stops everything.
	let cap = WaylandCapture {
		backend: Backend::Frames { pipeline: pipeline.clone(), slot: slot.clone() },
		session: None,
		_pw_fd: None,
		encoded: slot.encoded(),
		dead: dead.clone(),
		short_gop: short_gop.clone(),
		stopped: stopped.clone(),
		pointer_region: None,
		stream_rect: None,
	};
	let key = slot.clone();
	let force_key = move || {
		key.with(|e| e.request_keyframe());
	};
	super::live::spawn_watch_thread(&pipeline, force_key, dead.clone(), short_gop, stopped, error.clone());
	let bus_error = || error.lock().unwrap_or_else(|e| e.into_inner()).take();
	if let Err(e) = pipeline.set_state(gst::State::Playing) {
		std::thread::sleep(Duration::from_millis(150));
		return Err(StartError::Failed(bus_error().unwrap_or_else(|| e.to_string())));
	}
	let t0 = Instant::now();
	loop {
		if cap.frames_encoded() > 0 {
			tracing::info!("raw-frame capture running, first frame encoded");
			return Ok(cap);
		}
		if let Some(e) = slot.failed.lock().unwrap_or_else(|e| e.into_inner()).take() {
			return Err(StartError::Failed(e));
		}
		if dead.load(Ordering::Relaxed) {
			return Err(StartError::Failed(bus_error().unwrap_or_else(|| "bus error / EOS".into())));
		}
		if t0.elapsed() >= first_frame_within {
			return Err(StartError::NoFirstFrame);
		}
		std::thread::sleep(Duration::from_millis(10));
	}
}

/// Build the raw-frame pipeline on the portal's node (`desc`), set it PLAYING and wait (bounded)
/// until the first frame built the encoder. Err (pipeline torn down) = the caller uses the gst
/// encoders.
pub(crate) async fn run(
	desc: &str,
	factory: FrameEncoderFactory,
	dead: Arc<AtomicBool>,
) -> anyhow::Result<(gst::Pipeline, Arc<Slot>)> {
	let (pipeline, slot) = build(desc, factory, dead, None)?;
	pipeline
		.set_state(gst::State::Playing)
		.map_err(|e| anyhow::anyhow!("raw-frame pipeline could not start: {e}"))?;
	// Wait for the first frame's encoder (PipeWire links the node, the first buffer arrives).
	let t0 = Instant::now();
	let err = loop {
		if slot.ready.load(Ordering::SeqCst) {
			return Ok((pipeline, slot));
		}
		if let Some(e) = slot.failed.lock().unwrap_or_else(|e| e.into_inner()).take() {
			break e;
		}
		if let Some(msg) = pipeline.bus().and_then(|b| b.pop_filtered(&[gst::MessageType::Error])) {
			if let gst::MessageView::Error(e) = msg.view() {
				break format!("raw-frame pipeline error: {}", e.error());
			}
		}
		if t0.elapsed() > Duration::from_secs(4) {
			break "no frame from PipeWire within 4 s".to_string();
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	};
	let _ = pipeline.set_state(gst::State::Null);
	Err(anyhow::anyhow!(err))
}

#[cfg(test)]
mod tests {
	use super::*;

	struct Counting {
		frames: Arc<Mutex<Vec<(u32, u32, usize)>>>,
	}

	impl FrameEncoder for Counting {
		fn encode(&mut self, f: &RawFrame<'_>) -> Result<(), String> {
			self.frames.lock().unwrap().push((f.width, f.height, f.y_stride));
			Ok(())
		}
		fn set_bitrate(&mut self, _: u32) -> bool {
			true
		}
		fn request_keyframe(&mut self) {}
		fn request_rfi(&mut self, _: u16, _: u16) -> bool {
			false
		}
	}

	#[test]
	fn pipeline_desc_ends_in_a_handoff_sink() {
		let d = crate::pipeline::gst::wayland_frames_pipeline(7, 42, None);
		assert!(d.starts_with("pipewiresrc fd=7 path=42 min-buffers=1 "));
		assert!(d.contains("video/x-raw,format=NV12"));
		assert!(!d.contains("videoscale"));
		assert!(d.ends_with("fakesink name=psink sync=false signal-handoffs=true"));
		// A window cast is scaled into its box, so a resize never rebuilds the encoder.
		let w = crate::pipeline::gst::wayland_frames_pipeline(7, 42, Some((1281, 720)));
		assert!(w.contains("videoscale n-threads=0 add-borders=true ! video/x-raw,width=1280,height=720,"));
	}

	/// `start_frames` with `videotestsrc` for the screen: it returns after the first encoded
	/// frame, counts frames, reports the encode time, hands controls to the encoder and stops.
	#[test]
	fn start_frames_runs_the_apps_encoder() {
		let frames = Arc::new(Mutex::new(Vec::new()));
		let reports = Arc::new(AtomicU64::new(0));
		let (f2, r2) = (frames.clone(), reports.clone());
		let factory: FrameEncoderFactory =
			Box::new(move |_, _| Ok(Box::new(Counting { frames: f2.clone() }) as Box<dyn FrameEncoder>));
		let source = "videotestsrc is-live=true ! video/x-raw,format=BGRx,width=640,height=361,framerate=30/1";
		let x11 = crate::pipeline::gst::x11_frames_pipeline(":0", 30, None, None, Some((320, 180)));
		// The real description from the queue on: convert, scale, sink.
		let tail = &x11[x11.find("! queue").unwrap()..];
		let cap = start_frames(
			&format!("{source} {tail}"),
			factory,
			Some(Box::new(move |_| {
				r2.fetch_add(1, Ordering::Relaxed);
			})),
			Duration::from_secs(5),
		)
		.expect("starts");
		assert!(cap.is_raw_frames() && cap.is_alive() && cap.frames_encoded() > 0);
		assert!(cap.set_bitrate(5000) && cap.request_keyframe() && !cap.request_rfi(1, 2));
		std::thread::sleep(Duration::from_millis(1600));
		assert!(cap.frames_encoded() > 20 && reports.load(Ordering::Relaxed) > 0);
		drop(cap);
		assert!(frames.lock().unwrap().iter().all(|&(w, h, _)| (w, h) == (320, 180)));
	}

	#[test]
	fn start_frames_reports_a_refused_encoder() {
		let factory: FrameEncoderFactory = Box::new(|_, _| Err("no NVENC".into()));
		let desc = format!(
			"videotestsrc is-live=true ! videoconvert ! video/x-raw,format=NV12 \
			 ! fakesink name={SINK_NAME} sync=false signal-handoffs=true"
		);
		let err = start_frames(&desc, factory, None, Duration::from_secs(5)).err().expect("refused");
		assert_eq!(err, StartError::Failed("no NVENC".into()));
	}

	/// The same sink + handoff plumbing with `videotestsrc` in place of PipeWire: the factory
	/// is called once with the stream size and every frame reaches the encoder.
	#[test]
	fn handoff_frames_reach_the_encoder() {
		gst::init().unwrap();
		let frames = Arc::new(Mutex::new(Vec::new()));
		let built = Arc::new(Mutex::new(Vec::new()));
		let (f2, b2) = (frames.clone(), built.clone());
		let factory: FrameEncoderFactory = Box::new(move |w, h| {
			b2.lock().unwrap().push((w, h));
			Ok(Box::new(Counting { frames: f2.clone() }) as Box<dyn FrameEncoder>)
		});
		let slot = Slot::new(factory, Arc::default(), None);
		let desc = format!(
			"videotestsrc num-buffers=5 ! video/x-raw,width=322,height=180 ! videoconvert \
			 ! video/x-raw,format=NV12 ! fakesink name={SINK_NAME} sync=false signal-handoffs=true"
		);
		let pipeline = gst::parse::launch(&desc).unwrap().downcast::<gst::Pipeline>().unwrap();
		let sink = pipeline.by_name(SINK_NAME).unwrap();
		let s = slot.clone();
		sink.connect("handoff", false, move |vals| {
			let buf = vals[1].get::<gst::Buffer>().ok()?;
			let pad = vals[2].get::<gst::Pad>().ok()?;
			let caps = pad.current_caps()?;
			let vi = gst_video::VideoInfo::from_caps(&caps).ok()?;
			let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buf.as_ref(), &vi).ok()?;
			s.on_frame(&planes(&frame)?);
			None
		});
		pipeline.set_state(gst::State::Playing).unwrap();
		let bus = pipeline.bus().unwrap();
		let _ = bus.timed_pop_filtered(gst::ClockTime::from_seconds(5), &[gst::MessageType::Eos, gst::MessageType::Error]);
		let _ = pipeline.set_state(gst::State::Null);
		assert_eq!(*built.lock().unwrap(), vec![(322, 180)]);
		let got = frames.lock().unwrap();
		assert_eq!(got.len(), 5);
		assert!(got.iter().all(|&(w, h, stride)| w == 322 && h == 180 && stride >= 322));
		assert!(slot.ready.load(Ordering::SeqCst));
		assert_eq!(slot.with(|e| e.request_rfi(1, 2)), Some(false));
	}
}
