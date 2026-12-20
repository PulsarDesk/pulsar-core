//! Adaptive streaming — the shared client-side controller (`docs/adaptive-streaming.md`).
//!
//! * [`Controller`] — one pure decision per 2 s window: target wire rate, operating point
//!   (resolution × fps from the codec's [`ladder`]), encoder bitrate (net of FEC), and the
//!   host's loss-recovery mode. Fed with loss / keepalive RTT / per-frame arrival times.
//! * [`delay`] — the one-way delay-gradient estimator (trendline + over-use detector).
//! * [`fec_policy`] — how many packets one XOR parity covers for a measured loss.
//! * [`hdr`] — HDR10 negotiation (end-to-end possible? re-decided per codec) and the HDR card.
//! * [`probe`] — the session-start bandwidth probe (packet trains → the start rate).
//! * [`recovery`] — RFI reach and the controller's loss-recovery flip per codec.
//! * [`repair`] — the client's video repair loop (seq gaps → reorder / FEC waits → NACK,
//!   re-NACK, write-off; window counters incl. goodput; FEC share; keyframe pacing).
//! * [`codec_pick`] — the client's session codec pick (hardware-decoded first, 4:4:4 first).
//! * [`caps`] — the automatic ceiling (`auto_cap_kbps`) and the live path's cap.
//! * [`memory`] — the per-peer, per-path-class memory of the last clean rate.
//! * [`pacer`] — the host's wire pacer (one token bucket for video, parity, retransmits).
//! * [`pong`] — keepalive RTT: the uneven Ping cadence and the Pong matcher.
//!
//! No I/O anywhere in here (except `memory`'s best-effort JSON file at a path the app gives):
//! the apps measure, call, and actuate (`StreamReq`).

pub mod caps;
pub mod codec_pick;
pub mod delay;
pub mod fec_policy;
pub mod hdr;
pub mod ladder;
pub mod memory;
pub mod pacer;
pub mod pong;
pub mod probe;
pub mod recovery;
pub mod repair;

mod controller;

pub use controller::{
	codec_from_wire, point_key, rate_floor_for_fps, shortfall_due, Config, Controller, Decision, PointKey, Sample,
	ShortfallNotice, Signals, FLOOR_KBPS, KBPS_PER_FPS_FLOOR, SHORTFALL_NOTICE_GAP, START_KBPS_NO_MEMORY,
};
pub use delay::DelayState;
pub use ladder::Point;
