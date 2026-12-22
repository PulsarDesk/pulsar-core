//! Pulsar desktop core.
//!
//! This crate holds the performance-sensitive, UI-agnostic logic that the Tauri
//! app drives: connection orchestration (register with a relay, get an ID, try
//! P2P, fall back to relay), end-to-end crypto, controller input, configuration,
//! and the streaming pipeline. Keeping it as a plain Rust library means it's
//! fully unit-testable without a webview.

#[doc(inline)]
pub use pulsar_proto as proto;

pub mod adapt;
pub mod audio;
pub mod call;
#[cfg(target_os = "linux")]
pub mod capture;
pub mod config;
pub mod connection;
pub mod crypto;
pub mod discovery;
pub mod displays;
pub mod input;
pub mod macos_capture;
pub mod media;
pub mod netpath;
pub mod netwatch;
#[cfg(target_os = "macos")]
pub mod overlay_macos;
pub mod pipeline;
pub mod pq;
mod secret_file;
pub mod service;
pub mod totp;
pub mod transfer;
pub mod wake;
pub mod window_capture;
/// X11 window enumeration + launched-game window lookup (per-window capture target, Linux).
pub mod x11win;

pub use config::{Config, Language, NetworkMode};
pub use connection::{ConnError, Node, RelayCreds, Session, SessionSender, Transport};
pub use crypto::{Identity, Role};
pub use discovery::{DiscoveredPeer, Discovery};
pub use input::{GamepadKind, GamepadState, VirtualGamepad};
pub use media::{Codec, EncodedPacket, RawFrame, StreamStats};
pub use pipeline::{HwEncoder, StreamPlan, VCodec};
pub use service::{GameInfo, QualityPref};
