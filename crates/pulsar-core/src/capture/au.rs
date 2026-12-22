//! Access units out of an in-process pipeline: the codecs GStreamer cannot payload the way
//! Pulsar's clients expect (AV1, see `pipeline::gst::needs_packetizer`) leave the encoder as
//! bare temporal units, and the app packetizes them (the desktop's `pulsar_capture::RtpEgress`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use gstreamer as gst;
use gstreamer::prelude::*;

use super::live::running_time;
use crate::pipeline::gst::AU_SINK_NAME;

/// One encoded picture (an AV1 temporal unit: low-overhead OBUs with their size fields).
pub struct AccessUnit<'a> {
	/// The encoder's output, valid for the call only.
	pub data: &'a [u8],
	/// Its capture time, as pipeline running time.
	pub pts: Duration,
	/// A keyframe (the encoder starts it with its sequence header).
	pub key: bool,
}

impl AccessUnit<'_> {
	/// [`Self::pts`] on the 90 kHz RTP clock (wrapping, as RTP timestamps do).
	pub fn rtp_ts_90k(&self) -> u32 {
		(self.pts.as_micros() * 9 / 100) as u32
	}
}

/// Receives every access unit, in order, on a GStreamer streaming thread: keep it short (hand the
/// bytes to a sender thread). `Arc` because a pipeline start may be retried.
pub type AccessUnitFn = Arc<dyn Fn(&AccessUnit<'_>) + Send + Sync + 'static>;

/// Connect the pipeline's access-unit sink to `on_au`. A pipeline without that sink (it sends
/// its own RTP) needs none; one with it and no handler is refused: it would stream nothing.
pub(super) fn attach(pipeline: &gst::Pipeline, on_au: Option<AccessUnitFn>) -> Result<(), String> {
	let Some(sink) = pipeline.by_name(AU_SINK_NAME) else { return Ok(()) };
	let on_au = on_au.ok_or("the pipeline puts out bare access units and no handler was given")?;
	let t0 = Instant::now();
	sink.connect("handoff", false, move |vals| {
		let buf = vals.get(1).and_then(|v| v.get::<gst::Buffer>().ok())?;
		let at = vals.get(2).and_then(|v| v.get::<gst::Pad>().ok()).and_then(|pad| running_time(&pad, &buf));
		let map = buf.map_readable().ok()?;
		if !map.is_empty() {
			on_au(&AccessUnit {
				data: map.as_slice(),
				pts: at.map_or_else(|| t0.elapsed(), |p| Duration::from_nanos(p.nseconds())),
				key: !buf.flags().contains(gst::BufferFlags::DELTA_UNIT),
			});
		}
		None
	});
	Ok(())
}
