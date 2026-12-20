//! Host → client audio streaming.
//!
//! Two user toggles drive this (persisted in [`crate::config::Config`]):
//!
//! * **transmit** — send the host's audio to the client.
//! * **mute_host** — silence the host's *local* speakers while streaming.
//!
//! **Game mode** forces **transmit ON** (the player must hear the game) but does
//! **NOT** force-mute the host. Muting the host means muting the very render
//! endpoint whose WASAPI loopback we capture, and on common codecs that tap is
//! *post-mute / post-master-volume*, so a capture opened while the endpoint is muted
//! (or at volume 0) streams **pure silence** to the client. [`AudioSettings::policy`]
//! is the single source of truth and is unit-tested. To keep a remote game from
//! blasting out of the host machine we instead **redirect** the default render
//! endpoint to a sinkless virtual sink (the Sunshine model — see [`sink`]) and
//! capture *that*, leaving the real speakers silent without ever muting the capture.
//! `mute_host` is still honored if the user asks, ideally mid-session once the
//! capture is live (muting an already-running loopback is safe; opening *into* a mute
//! is not).
//!
//! On Windows the host's whole-desktop audio now comes from
//! [`run_process_loopback_capture_mode`] in [`ProcessLoopbackMode::Exclude`] mode (everything but
//! Pulsar's own tree). That taps the app streams before the endpoint volume and mute, so the
//! caveats above only apply to the endpoint loopback, which remains the fallback.
//!
//! On macOS the whole-desktop audio comes from ScreenCaptureKit ([`run_system_audio_capture`],
//! macOS 13+): the mix of every app except Pulsar, with no virtual audio device needed. The
//! ffmpeg AVFoundation input stays the fallback (an older macOS, a user-named device).
//!
//! Transport mirrors video: a dedicated ffmpeg captures the OS audio, encodes
//! **Opus** (multistream for 5.1/7.1 — see [`ChannelLayout`]), and ships **RTP over
//! UDP** to the client (a second flow alongside the H.264 video). The command
//! builders here are pure (argument vectors) so they're testable; process spawning,
//! the sink redirect, and the OS mute call live in the Tauri layer / behind
//! [`sink::SinkRedirectGuard`] and `set_host_muted`.

pub mod aec;
mod command;
// DualSense-aware host capture: source decision + endpoint-loopback PCM work (pure), and the
// Windows default-endpoint volume/mute watch it reads.
mod endpoint_route;
// Jitter buffer + drift-correcting resampler for the host-silent virtual sink's loopback.
mod jitter;
// Host side: keep captured audio under full scale before it is encoded.
mod limiter;
pub use limiter::Limiter;
// Client side: sequence order, Reed-Solomon audio parity, then loss reports for the decoder.
mod repair;
pub use repair::{AudioRepair, RepairStats, Repaired};
#[cfg(windows)]
mod endpoint_watch;
#[cfg(windows)]
mod loopback;
// Per-process WASAPI loopback (Phase 4 same-host co-op): capture ONLY one app's render
// audio (and its child processes) so two sessions to the same host don't each get the whole
// system mix (doubled/echoed). Win10 20H1+ only; the host falls back to `loopback` otherwise.
#[cfg(windows)]
mod process_loopback;
// The apps with an audio session (Windows): what a per-app mute of the session audio picks from.
#[cfg(windows)]
mod app_sessions;
// Several captures summed into one stream (the per-app mute's capture of every other app).
mod mixer;
pub use mixer::{Mixer, MIX_CHANNELS};
#[cfg(windows)]
pub use app_sessions::{audio_session_apps, descends_from, exe_name, parent_pids, AudioSessionApp};
// macOS system mix via ScreenCaptureKit (macOS 13+): every app but Pulsar, no virtual device.
#[cfg(target_os = "macos")]
mod sck_loopback;
mod mute;
mod settings;
// Client side: what to ask the host for ("Auto" and a Settings pick).
mod quality;
pub use quality::{auto_quality, quality_for, raw_guard};
// Client side: what a lost packet plays as, and the players' PCM helpers.
mod conceal;
pub use conceal::{fade, halve_f32, halve_l16, l16_to_f32, ConcealPlan, FADE_FRAMES, MAX_CONCEAL};
// Host side: steady wall-clock blocks for a pacer thread.
mod block_pacer;
pub use block_pacer::BlockClock;
// Client side: the volume curve, gain ramp and soft limiter of Pulsar's level controls.
mod gain;
pub use gain::{ramp_gain, soft_limit, volume_gain, LIMIT_KNEE, MAX_BOOST_VOLUME, RANGE_DB as VOLUME_RANGE_DB};
mod sink;
// Host-silent on Linux/macOS: the non-Windows analog of `sink`'s default-endpoint
// redirect (a PulseAudio null sink on Linux, a virtual-output switch on macOS).
// Compiled only off Windows — muting silences the monitor there too (see the module
// docs), so host-silent must redirect capture to a sinkless device, never mute.
#[cfg(not(windows))]
mod sink_unix;

pub use command::{
	audio_command, audio_command_layout, audio_command_quality, opus_bitrate, opus_bitrate_for, opus_rtp_output,
	opus_rtp_output_layout, opus_rtp_output_quality,
};
pub use endpoint_route::{
	compensation_gain, downmix_frame, is_dualsense_name, Action as RouteAction, Capture as RouteCapture,
	Decision as RouteDecision, EndpointObservation, GainSmoother, RouteInput, Router as SourceRouter,
	Source as AudioSource, StereoConverter, SwitchFader, MAX_COMPENSATION_DB,
};
pub use jitter::{DriftResampler, JitterStats};
#[cfg(windows)]
pub use endpoint_watch::DefaultRenderWatch;
#[cfg(windows)]
pub use loopback::{
	loopback_format, run_device_loopback_capture, run_loopback_capture, run_loopback_capture_pinned,
	run_loopback_capture_tracking, LoopbackFormat,
};
#[cfg(windows)]
pub use process_loopback::{
	process_loopback_format, process_loopback_supported, run_process_loopback_capture,
	run_process_loopback_capture_mode, ProcessLoopbackMode,
};
#[cfg(target_os = "macos")]
pub use sck_loopback::{run_system_audio_capture, system_audio_format, system_audio_supported, SystemAudioFormat};
pub use mute::{mute_fallback_marker_path, restore_stale_mute_fallback, set_host_muted};
pub use settings::{
	AudioInput, AudioPolicy, AudioQuality, AudioSettings, ChannelLayout, CHANNELS, L16_PAYLOAD_TYPE,
	OPUS_PAYLOAD_TYPE, SAMPLE_RATE,
};
pub use sink::{
	default_render_device_id, find_render_device_by_name, find_render_devices_by_name,
	restore_stale_redirect,
	set_default_render_device, set_render_device_format, SinkDevice, SinkRedirectGuard,
};
// Linux/macOS host-silent: `arm()` redirects program audio to a sinkless device and
// returns the capture source name + an RAII teardown guard (Windows uses `sink`).
// `restore_stale_host_silent()` is the crash-recovery entry point called at startup.
#[cfg(not(windows))]
pub use sink_unix::{arm as arm_host_silent, restore_stale_host_silent, HostSilent, HostSilentGuard};
