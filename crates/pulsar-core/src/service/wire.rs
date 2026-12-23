//! Wire data types exchanged over a session: game listings, control input
//! events, stream requests, and the bidirectional side-channel `DataMsg`.

use serde::{Deserialize, Serialize};

use crate::audio::{AudioQuality, ChannelLayout};
use crate::input::{EmulationTarget, GamepadState};

/// A game/app the host exposes to clients.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GameInfo {
	pub id: String,
	pub title: String,
	pub kind: String,
	/// Optional cover image as a `data:` URL (or http URL) the client renders on the game
	/// card: a user-set cover, the bundled Steam logo, or — for the built-in `desktop`
	/// entry — a freshly-grabbed live thumbnail of the host's screen. `#[serde(default)]`
	/// (empty) keeps wire compat: an old host omits it, a new client shows an icon instead.
	#[serde(default)]
	pub image: String,
}

/// One control event a client sends to drive the host (mouse / keyboard / pad).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
	/// Controller state (game streaming).
	///
	/// **Legacy single-pad variant** — kept for cross-version safety. A new client
	/// talking to an OLD host sends only this variant so the old host still drives
	/// Player 1. A new host treats this as `GamepadSlot { slot: 0, kind: Xbox, .. }`.
	/// New-to-new sessions use `GamepadSlot` for multi-controller support.
	Gamepad(GamepadState),
	/// Controller state tagged with a player slot (0-based), the detected pad family,
	/// and the desired emulation target.
	///
	/// Added for multi-controller support (additive new→new variant). Old peers that
	/// receive an unknown JSON variant silently drop it — no wire breakage. The host
	/// maps `slot` to a virtual pad (up to 4 pads) and resolves `(kind, target)` to a
	/// concrete backend via [`EmulationTarget::resolve`]: Auto maps Sony families
	/// (Ds3/Ds4/Ds5) to DS4 and everything else to Xbox 360; explicit `Xbox360`/`Ds4`
	/// override the detected kind. `target` carries `#[serde(default)]` so an omitted
	/// field (older clients) deserializes to `EmulationTarget::Auto`, which makes the
	/// host pick the same backend it would have picked from `kind` alone — full back-compat.
	/// `kind` is still sent unchanged so the host/overlay can display "detected → emulated".
	GamepadSlot {
		slot: u8,
		kind: crate::input::GamepadKind,
		#[serde(default)]
		target: EmulationTarget,
		state: GamepadState,
	},
	/// A controller at `slot` has disconnected — the host should release its virtual pad.
	///
	/// Additive new→new variant; old peers silently drop it. Slot numbering matches
	/// `GamepadSlot`.
	GamepadDisconnect { slot: u8 },
	/// Absolute pointer position, normalized 0..1 within the streamed screen.
	PointerMotion { x: f64, y: f64 },
	/// Relative pointer movement (raw mouse deltas) — used by the native renderer,
	/// where there's no canvas to read absolute positions from (and what games want).
	PointerRelative { dx: f64, dy: f64 },
	/// Mouse button pressed/released: 0=left, 1=right, 2=middle, 3=back (X1), 4=forward (X2)
	/// ([`crate::input::mouse_button`]). 3 / 4 go only to hosts that advertise
	/// [`crate::service::media::FEAT_MOUSE_X`]; hosts ignore ids they do not know.
	PointerButton { button: u8, down: bool },
	/// Scroll delta in BROWSER wheel pixels: 100 = one wheel notch, +dy = down, +dx = right.
	/// Fractions are meaningful and must survive end to end: a precision touchpad, a hi-res
	/// wheel (1/120 notch = 0.833 px) or a Mac trackpad sends many small deltas. Hosts
	/// inject them in their OS's fine unit ([`crate::input::wheel`]) instead of rounding to
	/// notches; a host that still accumulates to whole notches stays correct, only coarser.
	Scroll { dx: f64, dy: f64 },
	/// Keyboard evdev keycode pressed/released.
	Key { code: u32, down: bool },
	/// A resolved Unicode character to type verbatim (layout-independent / WYSIWYG). The
	/// client mapped a keypress through ITS OWN keyboard layout (xkb) to this exact codepoint,
	/// so the host inserts it regardless of the host's active layout (Windows KEYEVENTF_UNICODE).
	/// Sent for printable keys with no Ctrl/Alt/Win held; shortcuts (Ctrl+C) + non-text keys
	/// (Enter, arrows, F-keys, modifiers) still come as `Key` so VK-level semantics are preserved.
	Char(char),
	/// Touchpad pinch (zoom) gesture: `phase` 0 = begin, 1 = update, 2 = end; `scale` is
	/// cumulative since begin (1.0 = fingers where they started, > 1 = spread / zoom in).
	/// Additive new->new variant: sent only to hosts that advertise
	/// [`crate::service::media::FEAT_PINCH`]; every other host gets the Windows-style
	/// Ctrl + wheel the client falls back to.
	Pinch { phase: u8, scale: f64 },
	/// Raw DualSense input state for the pad at `slot` (gyro, touchpad, every button), in
	/// the USB 0x01 layout. Sent instead of `GamepadSlot` for a DualSense whose host
	/// advertises [`FEAT_DS5`](crate::input::ds5::wire::FEAT_DS5); the host replays it on
	/// its virtual wired DualSense. Additive new→new variant; old hosts drop it.
	Ds5Input { slot: u8, report: crate::input::ds5::wire::Ds5Report },
	/// Stylus state (position, pressure, tilt, twist, eraser, barrel button, hover) — the
	/// whole pen, not an edge; re-sent every [`KEEPALIVE`](crate::input::pen_touch::KEEPALIVE)
	/// while in range. Additive new→new variant: sent only to hosts that advertise
	/// [`FEAT_PEN`](crate::service::media::FEAT_PEN) (old hosts drop an unknown variant
	/// anyway); every other host gets the pen as mouse events.
	Pen(crate::input::pen_touch::PenState),
	/// Every finger on the client's screen (empty = all lifted), re-sent while any is down.
	/// Sent only to hosts that advertise [`FEAT_TOUCH`](crate::service::media::FEAT_TOUCH);
	/// others get the touch as mouse events (tap = click, drag, two-finger scroll).
	Touch(crate::input::pen_touch::TouchFrame),
	/// A 3- or 4-finger touchpad gesture the client recognised (swipe or tap). The host does
	/// what ITS user configured for that gesture ([`crate::input::gesture::HostGestures`]):
	/// Windows reads the precision-touchpad settings, macOS the trackpad prefs, Linux the
	/// GNOME / KDE defaults. Additive new->new variant: sent only to hosts that advertise
	/// [`FEAT_GESTURE`](crate::service::media::FEAT_GESTURE) (old hosts drop an unknown
	/// variant anyway); other hosts get nothing.
	Gesture { fingers: u8, kind: crate::input::gesture::GestureKind },
}

/// How the client wants the host to bias the encode: minimize latency, balance,
/// or maximize quality. The UI exposes only `latency`/`quality`; `Balanced` is
/// the serde default so a request built by an older client (which omits the
/// field) folds into the host's existing `game_mode`-driven behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum QualityPref {
	/// Lowest latency (host uses its low-latency encode preset).
	Latency,
	/// Balanced — defers to the host's `game_mode` (no behavior change for old clients).
	#[default]
	Balanced,
	/// Highest quality (host disables the low-latency preset).
	Quality,
}

/// How the host should encode for the **loss the client is measuring** on this path
/// (adaptive-streaming Phase 0, `docs/adaptive-streaming.md`). The client's controller
/// flips this once it sees sustained loss; the host maps it onto what its encoder can do.
///
/// Appended to [`StreamReq`] with a serde default of `Normal`, so an older client (omits
/// it) keeps today's long GOP and an older host ignores it — fully additive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LossRecovery {
	/// Long GOP (remote ≈ 2 s), IDR only on request — the pre-Phase-0 behaviour.
	#[default]
	Normal,
	/// Keyframe every ≤ 0.5 s so a lost reference heals at the next IDR. Universal:
	/// every encoder and every client decoder handles it.
	ShortGop,
	/// Periodic intra refresh (x264 / NVENC / QSV / AMF) — a rolling intra wave instead
	/// of IDRs: loss heals within the refresh period with no bitrate spike. Only a client
	/// that can *resume on a partially-refreshed picture* asks for this (the Linux libav
	/// renderer); a host whose encoder lacks it silently falls back to `ShortGop`.
	IntraRefresh,
}

impl LossRecovery {
	/// `true` for any mode that shortens recovery below the normal GOP — the host's
	/// keyframe-request path then no longer needs to restart capture (Phase 0.4).
	pub fn is_active(self) -> bool {
		!matches!(self, Self::Normal)
	}
}

/// What a host can actually stream — the `QueryStreamCaps` reply. Both lists are
/// validated (one-frame probe) and preference-ordered; vocabularies match the UI/wire
/// strings (`h265`/`h264`/`av1`; `nvenc`/`qsv`/`vaapi`/`videotoolbox`/`amf`/
/// `mediafoundation`/`vulkan`/`software`). The client uses them to resolve its "auto"
/// codec and to disable session-menu options the host can't honor.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StreamCaps {
	pub codecs: Vec<String>,
	pub encoders: Vec<String>,
	/// Transport features this host supports (see [`crate::service::media`]):
	/// `"mos"` = media-over-session (single-socket RTP), `"nack"` = it honors
	/// `MediaNack` retransmit requests. `#[serde(default)]` — an old host omits
	/// the field, so the client sees no features and uses the legacy direct flows.
	#[serde(default)]
	pub features: Vec<String>,
	/// Monitors the host can stream, best-first with the PRIMARY at index 0 (the
	/// default the client streams when it sends `StreamReq::display_idx = 0`). The
	/// session menu lists these so the user can pick another. `#[serde(default)]`
	/// (empty) — an old host omits it; the client then shows no monitor picker and
	/// streams the host default. The `idx` is what travels back in `display_idx`.
	#[serde(default)]
	pub displays: Vec<DisplayInfo>,
}

/// One host monitor advertised in [`StreamCaps::displays`]. `idx` is the selector the
/// client echoes in [`StreamReq::display_idx`] (0 = primary); `name` is human-facing
/// ("DISPLAY1" / "HDMI-1"); `width`/`height` are the monitor's pixel size; `primary`
/// marks the host's main display.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
	pub idx: u32,
	pub name: String,
	pub width: u32,
	pub height: u32,
	#[serde(default)]
	pub primary: bool,
	/// Available display MODES (distinct `(width, height)` resolutions, deduped, largest
	/// first) the host can switch this monitor to — populated on Windows from
	/// `EnumDisplaySettings`. Feeds the session menu's resolution list AND the
	/// "screen adaptation" feature (the host picks the best-fit mode for a split pane).
	/// `#[serde(default)]` (empty) — an old host / non-Windows omits it and the client
	/// shows only its fixed resolution presets, no adaptation. See [`StreamReq::adapt`].
	#[serde(default)]
	pub modes: Vec<(u32, u32)>,
	/// The monitor's current refresh rate (Hz); 0 = unknown (old host / not detected). The
	/// client caps its frame-rate target to it: the host can't capture new frames faster
	/// than its own panel refreshes.
	#[serde(default)]
	pub refresh_hz: u32,
	/// The monitor is in HDR mode right now (Windows "Use HDR": its colour space is BT.2020 /
	/// PQ). A host that advertises [`FEAT_HDR`](crate::service::media::FEAT_HDR) streams real
	/// 10-bit HDR from such a monitor when the client asks ([`StreamReq::hdr10`]); from an SDR
	/// monitor the stream stays SDR whatever was asked. `#[serde(default)]` (false) — an old
	/// host / a host that cannot tell omits it.
	#[serde(default)]
	pub hdr: bool,
}

/// One host top-level WINDOW the client can pick as a per-window capture target
/// (Phase 2b co-op). The host enumerates its visible, titled, non-tool windows and
/// replies with this list to a `QueryWindows` request; the client shows it in a
/// "window" capture picker and echoes the chosen [`hwnd`](Self::hwnd) back in
/// [`StreamReq::window_hwnd`]. Mirrors [`DisplayInfo`] for the window case.
///
/// `hwnd` is an opaque per-host window token (stable for the window's lifetime; the
/// client never interprets it, it only echoes it back). What it is depends on the HOST:
///
/// | Host | `hwnd` | Capture |
/// | --- | --- | --- |
/// | Windows | the raw Win32 `HWND` | WGC (`pulsar-capture`) |
/// | Linux X11 | the X window id (`_NET_CLIENT_LIST`) | `x11grab -window_id` / `ximagesrc xid=` |
/// | Linux Wayland | always [`WindowInfo::PORTAL_PICK`] | ScreenCast portal, source type WINDOW |
/// | macOS | the `CGWindowID` (= `SCWindow.windowID`) | ScreenCaptureKit desktop-independent window |
///
/// `title` is the window caption shown to the user (on macOS the app name when the
/// window has no title). An old host / a host with no visible windows sends `[]`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowInfo {
	pub hwnd: i64,
	pub title: String,
}

impl WindowInfo {
	/// The one entry a Wayland host lists: Wayland gives no client a list of other
	/// programs' windows, and the ScreenCast portal lets only the person at the host pick
	/// the window (in the compositor's own dialog). Requesting this id asks the host to
	/// open that dialog with only windows offered. Never a real window id on any host
	/// (HWNDs, X ids and CGWindowIDs are all positive).
	pub const PORTAL_PICK: i64 = -1;
}

/// A client's request to start receiving a video stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StreamReq {
	/// UDP port the client is listening on for the media stream.
	pub port: u16,
	/// Codec the client prefers (`h264` / `h265` / `av1`).
	pub codec: String,
	/// Encoder hint for the host (`auto` / `nvenc` / `vaapi` / …).
	pub encoder: String,
	/// Desired stream resolution; `0` means "use the host's configured size". Lets
	/// the client pick quality from the session menu and change it live by
	/// re-requesting the stream.
	pub width: u32,
	pub height: u32,
	/// Desired frame rate; `0` means "use the host's configured fps". Like resolution,
	/// the client can pick it from the session menu and change it live.
	#[serde(default)]
	pub fps: u32,
	/// UDP port the client is listening on for the **audio** (Opus RTP) stream.
	/// `0` means the client doesn't want audio. `#[serde(default)]` so a client
	/// built before audio existed still deserializes on a newer host.
	#[serde(default)]
	pub audio_port: u16,
	/// Whether the host should transmit its audio to the client (session-menu toggle).
	/// Defaults true so a client that omits it still gets audio.
	#[serde(default = "default_true")]
	pub transmit_audio: bool,
	/// Whether the host should mute its own local speakers while streaming (session-menu
	/// toggle; game mode defaults this on so the sound moves entirely to the player).
	#[serde(default)]
	pub mute_host: bool,
	/// The client entered **game mode** for this session, which makes the host move
	/// audio entirely to the player (see [`crate::audio::AudioSettings::policy`]).
	#[serde(default)]
	pub game_mode: bool,
	/// Desired bitrate in kbit/s; `0` means "use the host's configured bitrate".
	/// Like resolution/fps, the client can pick it from the session menu and
	/// change it live by re-requesting the stream. Appended (with `#[serde(default)]`)
	/// for additive wire compat — old clients deserialize to `0`.
	#[serde(default)]
	pub bitrate_kbps: u32,
	/// How the host should bias the encode (latency vs. quality). Appended with a
	/// serde default of [`QualityPref::Balanced`], so an older client that omits it
	/// keeps today's `game_mode`-driven behavior on the host.
	#[serde(default)]
	pub quality: QualityPref,
	/// LEGACY HDR request bit. Old desktop clients and the mobile app set it straight from a
	/// user setting, with no capability check, so a host must NOT stream real 10-bit HDR on it
	/// (an old client that cannot decode / show 10-bit would get a black or washed-out
	/// picture). Real HDR is [`hdr10`](Self::hdr10). The ffmpeg plans read this bit, but they
	/// stream SDR anyway (`StreamPlan::effective_hdr_yuv444`: every ffmpeg capture is 8-bit).
	/// New clients send `false`. `#[serde(default)]` (false) for wire compat.
	#[serde(default)]
	pub hdr: bool,
	/// Request real **HDR10** (BT.2020 primaries, SMPTE ST 2084 PQ, HEVC Main10 / AV1 10-bit).
	/// A client sets it only when the host advertises
	/// [`FEAT_HDR`](crate::service::media::FEAT_HDR) and the client's renderer really
	/// decodes and shows the current codec's 10-bit stream (on an HDR display, or tone-mapped
	/// to SDR); it is recomputed whenever the client changes the codec. The host honours it
	/// only when the captured monitor is in HDR mode and the codec is HEVC / AV1 on an encoder
	/// that does 10-bit; otherwise the stream is SDR (never an 8-bit picture tagged as PQ).
	/// `#[serde(default)]` (false): an old client never gets 10-bit, an old host ignores it.
	#[serde(default)]
	pub hdr10: bool,
	/// Request **4:4:4** chroma (no subsampling; sharper text for remote desktop). Honored only
	/// for a codec the client lists in [`decode_yuv444`](Self::decode_yuv444) — see
	/// [`StreamReq::wants_yuv444`].
	#[serde(default)]
	pub yuv444: bool,
	/// Codecs this CLIENT decodes AND presents in 4:4:4 (its startup probe really decoded a
	/// 4:4:4 keyframe of each, e.g. `["h265"]` on a Windows GPU whose DXVA has HEVC RExt). The
	/// host encodes 4:4:4 only for a listed codec, so a client that cannot show 4:4:4 never
	/// gets it (the Windows NV12-only decode was a black screen). `#[serde(default)]` (empty):
	/// an old client — and every client that cannot decode 4:4:4 — gets 4:2:0.
	#[serde(default)]
	pub decode_yuv444: Vec<String>,
	/// Codecs this CLIENT can decode (startup-probe result, best-first), already
	/// PRUNED of any codec whose decoder is incompatible with an encoder family the
	/// host actually has (e.g. rkmpp-HEVC × native-NVENC). The host clamps its codec
	/// fallback to this set so it never streams something the client can't show — its
	/// auto-degradation can't land on a codec the client deliberately excluded.
	/// `#[serde(default)]` (empty = unknown/old client → no clamping).
	#[serde(default)]
	pub decode_codecs: Vec<String>,
	/// Carry the RTP media INSIDE this session (single external socket) instead of
	/// separate plain-UDP flows to `port`/`audio_port` — see [`crate::service::media`].
	/// Only set when the host advertised the `mos` feature; `#[serde(default)]`
	/// (false) keeps the legacy direct flows for old peers.
	#[serde(default)]
	pub media_over_session: bool,
	/// The client can draw the host pointer ITSELF from the cursor side-channel
	/// ([`DataMsg::CursorPos`]/[`CursorShape`]) — so the host may capture without a
	/// hardware cursor in the frame (the KMS zero-copy path) and stream the pointer
	/// out-of-band. Only the native renderer sets this; the webview client leaves it
	/// false (its host bakes the cursor into the video). `#[serde(default)]` (false)
	/// keeps the embedded-cursor behavior for old peers.
	#[serde(default)]
	pub cursor_external: bool,
	/// Which host monitor to capture, as an index into [`StreamCaps::displays`]
	/// (`0` = the host's primary/default monitor). The client picks it from the
	/// session menu and changes it live by re-requesting the stream — exactly like
	/// resolution/fps. `#[serde(default)]` (0) keeps the primary for old clients.
	///
	/// Ignored when [`window_hwnd`](Self::window_hwnd) is `Some` (per-window capture
	/// targets a window, not a monitor).
	#[serde(default)]
	pub display_idx: u32,
	/// Per-WINDOW capture target (Phase 2b co-op): when `Some(hwnd)`, the host
	/// captures that single top-level window instead of a whole monitor — letting two
	/// panes share one monitor or target two different app windows (the same-monitor
	/// couch-co-op case). The value is the opaque host window token of
	/// [`WindowInfo::hwnd`] (per-OS meaning and capture source documented there: WGC on
	/// Windows, x11grab/ximagesrc on X11, the ScreenCast portal on Wayland,
	/// ScreenCaptureKit on macOS); the client gets it from the host's window list
	/// (`QueryWindows`) or — in game mode — the host resolves it itself from the
	/// launched app's process. `None` (default) ⇒ the full-monitor `display_idx` path.
	///
	/// `#[serde(default)]` (None) keeps full back-compat: an old client omits it and
	/// the host streams the selected monitor exactly as before. An old host that has
	/// no window source for its OS ignores a `Some` and streams its display.
	#[serde(default)]
	pub window_hwnd: Option<i64>,
	/// **Screen adaptation** (Parsec-style): when `Some((w, h))`, ask the host to switch
	/// the captured monitor ([`display_idx`](Self::display_idx)) to the available display
	/// mode that best fits a `w × h` pane (closest aspect ratio, preferring ≥ 1080 lines),
	/// so a split pane gets a host resolution matching its shape instead of a stretched/
	/// letterboxed full-screen capture. The host records the monitor's ORIGINAL mode and
	/// **reverts it on session teardown** (or when a later `StreamReq` sends `None`). `None`
	/// (default) ⇒ no mode change; an old/non-Windows host ignores it. The `w × h` is the
	/// client pane's pixel size (the renderer's own window). Ignored when
	/// [`window_hwnd`](Self::window_hwnd) is `Some` (per-window capture has no monitor mode).
	#[serde(default)]
	pub adapt: Option<(u32, u32)>,
	/// The audio **channel layout** the client requests (Stereo / 5.1 / 7.1). The host
	/// negotiates it against its own configured/capturable layout (it never emits more
	/// channels than it actually captures) and echoes the resolved layout back via the
	/// encode stats. On Windows host-silent this also drives the virtual sink's device
	/// format (so the redirected loopback opens at the right channel count). Appended
	/// with a serde default of [`ChannelLayout::Stereo`] for additive wire compat — an
	/// older client that omits it negotiates stereo, the universally-decodable default.
	#[serde(default)]
	pub audio_layout: ChannelLayout,
	/// Loss-recovery encode mode the client's adaptive controller asks for (see
	/// [`LossRecovery`]). `#[serde(default)]` (`Normal`) keeps the long-GOP behaviour for
	/// old clients; old hosts ignore the field. Changing it restarts capture on the ffmpeg
	/// / gst paths (like any other encode-parameter change) — the client flips it once per
	/// session, on the first sustained loss, and never back.
	#[serde(default)]
	pub loss_recovery: LossRecovery,
	/// The client understands XOR parity frames (`media::TAG_FEC`) on the media-over-session
	/// path and asks the host to send them (adaptive streaming Phase 2.1). The host sizes the
	/// parity from the loss the client reports (`ClientStats`) and sends none while the path
	/// is clean. `#[serde(default)]` (false): old clients never get parity, old hosts ignore it.
	#[serde(default)]
	pub fec: bool,
	/// The client also decodes **Reed-Solomon** parity (`media::TAG_FEC_RS`: per video frame,
	/// `m` parity packets rebuild up to `m` losses — the Sunshine/Moonlight/Parsec model). A
	/// host that has it prefers it over the single-loss XOR parity. `#[serde(default)]`.
	#[serde(default)]
	pub fec_rs: bool,
	/// The client recovers a lost frame by reference-frame invalidation: it reports the lost
	/// packets ([`DataMsg::MediaRfi`]) and resumes at the host's tagged recovery frame. The
	/// host then keeps a deeper reference buffer, so an older intact frame is still there to
	/// predict from. Ask only a host advertising [`FEAT_RFI`](crate::service::media::FEAT_RFI).
	/// `#[serde(default)]` (false): old clients keep the single-reference stream.
	#[serde(default)]
	pub rfi: bool,
	/// How to encode the audio ([`AudioQuality`]; the client resolved its "auto"). `Raw`
	/// only to a host advertising [`FEAT_AUDIO_RAW`](crate::service::media::FEAT_AUDIO_RAW).
	/// `#[serde(default)]` (`Standard`): an old client gets the same Opus stream as before,
	/// and an old host ignores the field.
	#[serde(default)]
	pub audio_quality: AudioQuality,
	/// The client rebuilds lost audio from Reed-Solomon parity
	/// ([`TAG_AUDIO_FEC`](crate::service::media::TAG_AUDIO_FEC), media-over-session only): the
	/// host sends it next to the audio. `#[serde(default)]` (false): an old client never gets
	/// a parity datagram, and an old host ignores the field.
	#[serde(default)]
	pub audio_fec: bool,
	/// The client moves its decoder to the codec the host names in its stats line when that is
	/// not the requested one (`H.265 (requested AV1) · …`), so a host without an encoder for
	/// [`codec`](Self::codec) may stream another. `#[serde(default)]` (false): the decoder of
	/// any other client is fixed before the stream starts and would stay black, so it gets the
	/// host's error instead.
	#[serde(default)]
	pub follows_codec: bool,
}

/// Client → host feedback the adaptive controller sends every window as
/// [`DataMsg::Stats`] JSON (Phase 0.3 / 2.4 of `docs/adaptive-streaming.md`): what the
/// client measured on the path plus the operating point it settled on. A host may act on it
/// (a host-side controller) or just log it next to its own encode stats.
///
/// Wire: the same `DataMsg::Stats(String)` variant the host already uses host→client for
/// its free-form encode label — the client's payload is a JSON object (`{…}`), the host's
/// label never is, so [`ClientStats::parse`] tells them apart and an old host (which
/// ignores inbound `Stats`) is unaffected. Every field carries `#[serde(default)]` so
/// either side can append fields later.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ClientStats {
	/// Payload version (1).
	#[serde(default)]
	pub v: u32,
	/// Video RTP loss ratio over the window (0..1), after NACK repairs.
	#[serde(default)]
	pub loss: f32,
	/// Latest keepalive round-trip (ms); 0 = no sample.
	#[serde(default)]
	pub rtt_ms: f32,
	/// RTT jitter over the window (mean |Δrtt|, ms).
	#[serde(default)]
	pub jitter_ms: f32,
	/// Bitrate the client is currently asking for (kbit/s).
	#[serde(default)]
	pub kbps: u32,
	/// Loss-recovery mode the client currently requests.
	#[serde(default)]
	pub recovery: LossRecovery,
	/// NACKs sent / NACKs answered in time over the window.
	#[serde(default)]
	pub nack_sent: u32,
	#[serde(default)]
	pub nack_ok: u32,
	/// Packets rebuilt from FEC parity over the window.
	#[serde(default)]
	pub fec_ok: u32,
	/// Operating point the client settled on (`"720p30"`), empty when the ladder is off.
	#[serde(default)]
	pub point: String,
}

impl ClientStats {
	pub const VERSION: u32 = 1;

	/// Parse a [`DataMsg::Stats`] payload as client feedback. `None` for anything that isn't
	/// a JSON object (the host→client encode label, or a future unknown shape).
	pub fn parse(payload: &str) -> Option<Self> {
		let t = payload.trim_start();
		if !t.starts_with('{') {
			return None;
		}
		serde_json::from_str(t).ok()
	}

	/// Serialize for the wire (`DataMsg::Stats`).
	pub fn to_json(&self) -> String {
		serde_json::to_string(self).expect("ClientStats serializes")
	}
}

impl StreamReq {
	/// Should the host encode `codec` (`h264` / `h265` / `av1`; `hevc` is taken for `h265`)
	/// in 4:4:4? Only when the client asked for it AND said it decodes 4:4:4 for that codec —
	/// the codec the host finally streams, which can differ from the one asked for.
	pub fn wants_yuv444(&self, codec: &str) -> bool {
		fn norm(c: &str) -> String {
			let c = c.trim().to_ascii_lowercase();
			if c == "hevc" {
				"h265".into()
			} else {
				c
			}
		}
		let codec = norm(codec);
		self.yuv444 && self.decode_yuv444.iter().any(|c| norm(c) == codec)
	}
}

fn default_true() -> bool {
	true
}

/// `skip_serializing_if` helper: skip a `bool` field when it is `false`.
fn is_false(v: &bool) -> bool {
	!v
}

/// One entry of a host directory listing (the `FsEntries` reply): name only (no
/// path components), whether it's a directory, and the byte size for files
/// (0 for directories). Listings are sorted dirs-first, then alphabetically.
///
/// `sentinel` is `true` only for the trailing truncation marker injected by
/// `cap_for_wire` ("… N daha") when a large directory is cut to fit the wire
/// budget.  `#[serde(default)]` makes it wire-compatible: an old host that
/// does not emit this field deserializes as `false` on a new client, and the
/// field is skipped entirely when false (same as absent) to keep the wire size
/// the same as before for every normal entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FsEntry {
	pub name: String,
	pub dir: bool,
	pub size: u64,
	#[serde(default, skip_serializing_if = "is_false")]
	pub sentinel: bool,
}

// ---------------------------------------------------------------------------
// FileEnd cross-version compatibility helper
// ---------------------------------------------------------------------------
// `FileEnd` was originally a UNIT variant (`"FileEnd"` on the wire).  The
// round-1 multi-transfer patch promoted it to a STRUCT variant
// (`{"FileEnd":{"id":0}}`).  serde_json cannot decode the bare-string form
// into a struct variant and vice-versa, so a new peer receiving an old
// `"FileEnd"` silently drops it (dec() → None) and the transfer never
// completes.
//
// Fix: keep the struct variant for Serialize (so new→new transfers carry the
// id), but implement a custom Deserialize on DataMsg (via the shadow enum
// DataMsgWire + From conversion) that handles the FileEnd variant to accept
// BOTH the legacy unit form ("FileEnd") and the new struct form
// ({"FileEnd":{"id":N}}).
//
// serde_json's UnitVariantAccess (for bare-string variants) returns an error
// from every method except unit_variant().  So we cannot use the standard
// EnumAccess / VariantAccess visitor approach to handle both forms in one
// visitor -- the unit and struct paths are driven by serde_json before we can
// inspect them.  Instead the DataMsg::Deserialize impl captures the raw JSON
// token cheaply via serde_json::value::RawValue, checks whether it is the
// bare string "FileEnd", and short-circuits that to DataMsg::FileEnd{id:0}
// directly.  For every other variant it forwards to DataMsgWire which is
// deserialized in a single pass (no intermediate Value, no per-byte allocation
// for Vec<u8> fields — critical for the hot mic-Audio path at ~50 fps).

/// Internal shadow used only for deserialization.  Identical to `DataMsg`
/// except `FileEnd` is also a struct variant with `id` defaulting to 0
/// (no special compat needed here -- compat is handled in DataMsg::Deserialize
/// before the shadow enum is deserialized).
///
/// # IMPORTANT — keep in sync with [`DataMsg`]
///
/// This enum and the [`From`]`<DataMsgWire> for DataMsg` impl below are the
/// ONLY place that governs which variants are actually decodable at runtime.
/// They are NOT checked by the compiler against [`DataMsg`]: adding a new
/// [`DataMsg`] variant without mirroring it here compiles cleanly but
/// silently drops that variant on every receiver (the `serde_json::from_str`
/// below returns an error which `dec()` swallows as `None`).
///
/// After adding a variant here, also add a case to the
/// `data_msg_all_variants_roundtrip` test in `wire.rs` so CI catches any
/// future drift.
#[derive(Deserialize)]
enum DataMsgWire {
	Clipboard(String),
	Chat(String),
	FileBegin {
		#[serde(default)]
		id: u32,
		name: String,
		size: u64,
		chunks: u32,
	},
	FileChunk {
		#[serde(default)]
		id: u32,
		index: u32,
		data: Vec<u8>,
	},
	/// Carries the resolved id (0 when the legacy unit form was decoded).
	FileEnd {
		#[serde(default)]
		id: u32,
	},
	Audio(Vec<u8>),
	AudioEnd,
	Stats(String),
	ReverseRequest(String),
	DisplayRotation(u32),
	MediaNack(Vec<u16>),
	Avatar(Vec<u8>),
	FsList { path: String },
	FsEntries { path: String, entries: Vec<FsEntry> },
	FsGet { path: String },
	PeerName(String),
	PeerId(String),
	CursorPos { x: f32, y: f32 },
	CursorShape {
		w: u32,
		h: u32,
		hot_x: u32,
		hot_y: u32,
		rgba_png: Vec<u8>,
	},
	CursorHidden,
	Rumble { slot: u8, large: u8, small: u8 },
	CursorLabel(bool),
	MediaRfi { first: u16, last: u16 },
	ProbeReq { rates_kbps: Vec<u32>, train_ms: u16 },
	PointerLock(bool),
	Ds5Output { slot: u8, report: Vec<u8> },
	Ds5Caps { slot: u8, transport: crate::input::ds5::wire::Ds5Transport, features: crate::input::ds5::Ds5Features },
	Ds5Feature { slot: u8, id: u8, data: Vec<u8> },
	Ds5Mic { slot: u8, on: bool },
	PairRequest {
		#[serde(default)]
		name: String,
	},
	Unpair,
	PairResult {
		paired: bool,
		#[serde(default)]
		reason: String,
	},
	HostPointer { active: bool, x: f32, y: f32 },
	Displays(Vec<DisplayInfo>),
	StreamedDisplay(u32),
	PadUnavailable {
		slot: u8,
		#[serde(default)]
		reason: String,
	},
	HdrMeta {
		#[serde(default)]
		sdr_white_nits: u16,
		#[serde(default)]
		peak_nits: u16,
	},
	InputUnavailable {
		#[serde(default)]
		reason: String,
	},
	Call(CallSignal),
	AudioApps(Vec<AudioAppInfo>),
	AudioAppMute { key: String, muted: bool },
	WakeInfo {
		#[serde(default)]
		mac: String,
		#[serde(default)]
		credential: u64,
		#[serde(default)]
		port: u16,
	},
}

impl From<DataMsgWire> for DataMsg {
	fn from(w: DataMsgWire) -> Self {
		match w {
			DataMsgWire::Clipboard(s) => DataMsg::Clipboard(s),
			DataMsgWire::Chat(s) => DataMsg::Chat(s),
			DataMsgWire::FileBegin { id, name, size, chunks } => {
				DataMsg::FileBegin { id, name, size, chunks }
			}
			DataMsgWire::FileChunk { id, index, data } => DataMsg::FileChunk { id, index, data },
			DataMsgWire::FileEnd { id } => DataMsg::FileEnd { id },
			DataMsgWire::Audio(v) => DataMsg::Audio(v),
			DataMsgWire::AudioEnd => DataMsg::AudioEnd,
			DataMsgWire::Stats(s) => DataMsg::Stats(s),
			DataMsgWire::ReverseRequest(s) => DataMsg::ReverseRequest(s),
			DataMsgWire::DisplayRotation(n) => DataMsg::DisplayRotation(n),
			DataMsgWire::MediaNack(v) => DataMsg::MediaNack(v),
			DataMsgWire::Avatar(v) => DataMsg::Avatar(v),
			DataMsgWire::FsList { path } => DataMsg::FsList { path },
			DataMsgWire::FsEntries { path, entries } => DataMsg::FsEntries { path, entries },
			DataMsgWire::FsGet { path } => DataMsg::FsGet { path },
			DataMsgWire::PeerName(s) => DataMsg::PeerName(s),
			DataMsgWire::PeerId(s) => DataMsg::PeerId(s),
			DataMsgWire::CursorPos { x, y } => DataMsg::CursorPos { x, y },
			DataMsgWire::CursorShape { w, h, hot_x, hot_y, rgba_png } => {
				DataMsg::CursorShape { w, h, hot_x, hot_y, rgba_png }
			}
			DataMsgWire::CursorHidden => DataMsg::CursorHidden,
			DataMsgWire::Rumble { slot, large, small } => DataMsg::Rumble { slot, large, small },
			DataMsgWire::CursorLabel(on) => DataMsg::CursorLabel(on),
			DataMsgWire::MediaRfi { first, last } => DataMsg::MediaRfi { first, last },
			DataMsgWire::ProbeReq { rates_kbps, train_ms } => DataMsg::ProbeReq { rates_kbps, train_ms },
			DataMsgWire::PointerLock(on) => DataMsg::PointerLock(on),
			DataMsgWire::Ds5Output { slot, report } => DataMsg::Ds5Output { slot, report },
			DataMsgWire::Ds5Caps { slot, transport, features } => {
				DataMsg::Ds5Caps { slot, transport, features }
			}
			DataMsgWire::Ds5Feature { slot, id, data } => DataMsg::Ds5Feature { slot, id, data },
			DataMsgWire::Ds5Mic { slot, on } => DataMsg::Ds5Mic { slot, on },
			DataMsgWire::PairRequest { name } => DataMsg::PairRequest { name },
			DataMsgWire::Unpair => DataMsg::Unpair,
			DataMsgWire::PairResult { paired, reason } => DataMsg::PairResult { paired, reason },
			DataMsgWire::HostPointer { active, x, y } => DataMsg::HostPointer { active, x, y },
			DataMsgWire::Displays(d) => DataMsg::Displays(d),
			DataMsgWire::StreamedDisplay(i) => DataMsg::StreamedDisplay(i),
			DataMsgWire::PadUnavailable { slot, reason } => DataMsg::PadUnavailable { slot, reason },
			DataMsgWire::HdrMeta { sdr_white_nits, peak_nits } => DataMsg::HdrMeta { sdr_white_nits, peak_nits },
			DataMsgWire::InputUnavailable { reason } => DataMsg::InputUnavailable { reason },
			DataMsgWire::Call(c) => DataMsg::Call(c),
			DataMsgWire::AudioApps(a) => DataMsg::AudioApps(a),
			DataMsgWire::AudioAppMute { key, muted } => DataMsg::AudioAppMute { key, muted },
			DataMsgWire::WakeInfo { mac, credential, port } => DataMsg::WakeInfo { mac, credential, port },
		}
	}
}

/// Return true if the raw JSON token is the bare string `"FileEnd"` — the
/// legacy unit-variant form emitted by pre-patch peers.  Checked on the raw
/// JSON bytes so no allocation is needed.
fn is_legacy_file_end(raw: &str) -> bool {
	raw == "\"FileEnd\""
}

/// A bidirectional data-channel message exchanged over a live session for the
/// session "side channels": clipboard sync, text chat, file transfer, and mic
/// audio. Either peer can send any of these. NOTE: the session transport is UDP
/// (unordered, lossy) — fine on LAN/loopback; file transfer tags chunks so the
/// receiver can detect a gap and report an incomplete transfer rather than
/// silently corrupting.
///
/// `Serialize` is derived normally (produces the struct-variant form for
/// `FileEnd`).  `Deserialize` is implemented manually: it captures the raw JSON
/// token via `serde_json::value::RawValue` (zero allocation), detects the legacy
/// bare-string `"FileEnd"` unit-variant form, and for all other variants forwards
/// directly to the derived `DataMsgWire` deserializer (one parse pass, no
/// `Value` intermediate and no per-byte allocation for `Vec<u8>` fields).
///
/// # IMPORTANT — shadow enum must stay in sync
///
/// Deserialization goes through the **private [`DataMsgWire`] shadow enum**
/// (defined just above in `wire.rs`) plus a hand-written
/// [`From`]`<DataMsgWire>` conversion.  Adding a new variant here WITHOUT also
/// adding it to `DataMsgWire` + its `From` impl compiles cleanly but **silently
/// drops** that variant at runtime (the receiver's `dec()` returns `None`).
/// Guard against this by adding the new variant to the
/// `data_msg_all_variants_roundtrip` test — CI will then catch any future drift.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum DataMsg {
	/// Clipboard text pushed to the peer (peer sets its system clipboard).
	Clipboard(String),
	/// A chat line.
	Chat(String),
	/// Start of a file: a per-transfer `id` (lets concurrent transfers on the same
	/// session interleave on the wire without their reassembly state colliding),
	/// name + total byte length + number of chunks to expect. `id` defaults to 0 so
	/// an old peer that omits it still decodes (its single-transfer behavior).
	FileBegin {
		#[serde(default)]
		id: u32,
		name: String,
		size: u64,
		chunks: u32,
	},
	/// One file chunk: the transfer `id` it belongs to + its 0-based index (for gap
	/// detection / index-keyed reassembly).
	FileChunk {
		#[serde(default)]
		id: u32,
		index: u32,
		data: Vec<u8>,
	},
	/// All chunks for the transfer `id` have been sent.  Serializes as the new
	/// struct-variant form `{"FileEnd":{"id":N}}`.  Deserialized via
	/// [`DataMsgWire`] which also accepts the legacy unit-variant form `"FileEnd"`
	/// (id defaults to 0) so new ↔ old peer file transfers still complete even
	/// when PROTOCOL_VERSION was not bumped.
	FileEnd {
		#[serde(default)]
		id: u32,
	},
	/// One frame of raw PCM mic audio (s16le, 48kHz mono).
	Audio(Vec<u8>),
	/// The mic stream stopped.
	AudioEnd,
	/// Host → client: a short encode summary for the perf tooltip (e.g.
	/// "NVENC · 1080p · 60fps").
	Stats(String),
	/// Client → host: "reverse the direction" — the controlled peer should connect
	/// back to us (the payload is the requester's connect id) so roles swap. The
	/// requester must be online/serving for the reverse connect to land.
	ReverseRequest(String),
	/// Host → client: the host's display orientation in degrees (0/90/180/270). The
	/// captured framebuffer carries this rotation, so the client un-rotates the rendered
	/// video by the inverse → it shows upright regardless of how the host screen is mounted
	/// (e.g. a laptop configured upside-down sends 180). Sent once at stream start.
	DisplayRotation(u32),
	/// Client → host: RTP **video** sequence numbers the client detected as missing
	/// (media-over-session only). The host re-sends them from its retransmit ring if
	/// they're still buffered — cheap loss recovery on LAN/Wi-Fi without waiting for
	/// the next keyframe. An old host fails to decode the unknown variant and ignores it.
	MediaNack(Vec<u16>),
	/// The sender's identity image (PNG bytes, **≤ 64 KB** — a small center-cropped
	/// avatar), pushed once right after a session is up, in both directions: client →
	/// host so the host's connections list can show *who* connected, host → client for
	/// the session UI. Best-effort decoration: the session transport is one datagram
	/// per message, so senders must keep it small; an old peer fails to decode the
	/// unknown (appended) variant and ignores it.
	Avatar(Vec<u8>),
	/// Client → host: list a directory of the host's filesystem (the file-manager
	/// panel). `path` is **relative to the host user's HOME** with `/` separators
	/// ("" = HOME itself) — the host canonicalizes and refuses anything that
	/// escapes HOME. Appended for additive wire compat (old hosts ignore it).
	FsList { path: String },
	/// Host → client: the `FsList` reply — the echoed request path + its entries
	/// (dirs first, alphabetical). A rejected/unreadable path replies with an
	/// empty `entries` so the client always gets an answer.
	FsEntries { path: String, entries: Vec<FsEntry> },
	/// Client → host: stream the file at this HOME-relative path back to the
	/// client through the existing `FileBegin`/`FileChunk`/`FileEnd` flow (the
	/// file-manager "indir" action). Same HOME jail as `FsList`.
	FsGet { path: String },
	/// The sender's display NAME (the device/OS-user name), pushed once right after
	/// a session is up alongside [`DataMsg::Avatar`] — the receiving side shows it in
	/// its connections list / session UI and caches it for recents. Appended for
	/// additive wire compat (old peers ignore it).
	PeerName(String),
	/// The sender's own relay-assigned device ID, grouped ("641 724 395"), pushed once
	/// right after a session is up (client → host). Lets the host's connections list show
	/// the connecting client's ID even on a DIRECT (relay-less / same-LAN fast-path)
	/// connect, where the host otherwise only knows the peer's `ip:port`. Appended for
	/// additive wire compat (old peers ignore the unknown variant; absent = show ip:port).
	PeerId(String),
	/// Host → client: the host pointer position, normalized 0..1 within the streamed
	/// screen (Moonlight-style cursor side-channel). Sent at ~60 Hz when the host's
	/// captured framebuffer does NOT carry the hardware cursor (the KMS zero-copy path
	/// scans out without the X cursor plane) so the client can draw it over the video
	/// itself. Tiny (two f32) — well within the datagram budget. Appended for additive
	/// wire compat (an old peer ignores the unknown variant).
	CursorPos { x: f32, y: f32 },
	/// Host → client: the host pointer SHAPE, sent only when the cursor image changes
	/// (rarely — text-caret / resize-arrow transitions). RGBA pixels are PNG-encoded
	/// to stay small (cursors are 32–64 px → well under the avatar budget); `hot_x`/
	/// `hot_y` are the click hotspot in pixels so the client offsets the drawn bitmap
	/// exactly like the host. Pairs with [`DataMsg::CursorPos`]. Appended for wire compat.
	CursorShape {
		w: u32,
		h: u32,
		hot_x: u32,
		hot_y: u32,
		rgba_png: Vec<u8>,
	},
	/// Host → client: the host pointer is currently HIDDEN (e.g. a full-screen game
	/// hid it, or it left the captured screen). The client stops drawing the
	/// side-channel cursor until the next [`DataMsg::CursorPos`]. Appended for wire compat.
	CursorHidden,
	/// Host → client: a rumble (force-feedback) command the game sent to the emulated
	/// gamepad — `slot` is the player index, `large`/`small` are the heavy/light motor
	/// magnitudes (0–255). The client replays it on the physical controller at that slot
	/// via gilrs force-feedback. Appended for additive wire compat (old peers ignore it).
	Rumble { slot: u8, large: u8, small: u8 },
	/// Client → host: whether the client wants its pointer shown on the host screen with
	/// its name while it can't control the host (remote-desktop sessions only). Sent once after the session
	/// is up and again whenever the user flips it; the host may still have it turned off
	/// for every client. Appended for additive wire compat (an old host ignores it → no label).
	CursorLabel(bool),
	/// Client → host: the RTP **video** sequence range `first..=last` was lost for good (the
	/// NACK repair window ran out) — recover WITHOUT a keyframe if you can: invalidate the
	/// frames those packets carried as references and encode the next frame from an older,
	/// intact one, tagged as the recovery point (reference-frame invalidation). A host that
	/// cannot treats it as a keyframe request. Sent only to hosts advertising
	/// [`FEAT_RFI`](crate::service::media::FEAT_RFI); appended for additive wire compat.
	MediaRfi { first: u16, last: u16 },
	/// Client → host, before the stream starts: send bandwidth-probe packet trains at these
	/// rates, `train_ms` each (`adapt::probe`), as [`TAG_PROBE`](crate::service::media::TAG_PROBE)
	/// media datagrams. Sent only to hosts advertising
	/// [`FEAT_PROBE`](crate::service::media::FEAT_PROBE); appended for additive wire compat.
	ProbeReq { rates_kbps: Vec<u32>, train_ms: u16 },
	/// Host → client: the host's mouse cursor is hidden (`true` — a game captured the mouse and
	/// reads RELATIVE motion) or shown again (`false`). A client that positions the host pointer
	/// absolutely switches to relative deltas while it is on, as Parsec does: absolute moves
	/// spin a raw-input game's camera without end. Appended for additive wire compat (an old
	/// client ignores it).
	PointerLock(bool),
	/// Host → client: the game's DualSense output state (SetStateData, the 63 bytes after
	/// USB report id 0x02: adaptive triggers, lightbar, player/mic LEDs, rumble, audio
	/// routing) for the pad at `slot`. Sent on change plus a 500 ms refresh, because
	/// session datagrams can be lost and this is state. The client masks what its user
	/// turned off (`SetState::mask`) and writes it as USB 0x02 or BT 0x31.
	Ds5Output { slot: u8, report: Vec<u8> },
	/// Client → host: how the DualSense at `slot` is connected and which features the
	/// client lets through, so the host can skip work (e.g. no haptics resampling when
	/// haptics are off). Sent when the pad appears and whenever a setting changes.
	Ds5Caps {
		slot: u8,
		transport: crate::input::ds5::wire::Ds5Transport,
		features: crate::input::ds5::Ds5Features,
	},
	/// Client → host: one of the physical pad's feature reports (0x05 calibration,
	/// 0x09 pairing/MAC, 0x20 firmware), so the host's virtual pad answers a game's
	/// GET_REPORT with the real values instead of synthesized defaults.
	Ds5Feature { slot: u8, id: u8, data: Vec<u8> },
	/// Host → client: a game opened (`on = true`) or closed the virtual DualSense's mic at
	/// `slot`. While it is on, the client streams the pad's mic as `TAG_DS5`
	/// [`Ds5Media::Mic`](crate::input::ds5::wire::Ds5Media::Mic) datagrams (a BT pad only
	/// sends mic packets while asked to, and that costs input rate). The host repeats `on`
	/// every [`MIC_REFRESH`](crate::input::ds5::mic::MIC_REFRESH) because datagrams can
	/// drop; a client that hears nothing for
	/// [`MIC_TIMEOUT`](crate::input::ds5::mic::MIC_TIMEOUT) turns the mic off. Appended for
	/// additive wire compat (sent only to clients that sent `Ds5Caps`).
	Ds5Mic { slot: u8, on: bool },
	/// Client → host: pair this client — the host trusts the client's STATIC X25519 public key
	/// (`Session::peer_pubkey`, the same no-MITM-safe identity as same-device pre-auth), so a
	/// later connection from that key skips the password and the Allow/Deny popup (the host's
	/// 2FA still applies). Sent only on an ACCEPTED session. The host authorizes it once: a
	/// session that proved a password / one-time password pairs at once; any other (approved on
	/// the popup, pre-authorized, unattended) gets a pairing-specific Allow/Deny popup first.
	/// `name` labels the host's paired-devices list. Repeating it is safe (one decision per
	/// session; a repeat re-sends it). Answered with [`DataMsg::PairResult`]. Appended for
	/// additive wire compat: an old host ignores it, so the client times out ("unsupported").
	PairRequest {
		#[serde(default)]
		name: String,
	},
	/// Client → host: forget this client's pairing (only the key of THIS session). Answered with
	/// `PairResult { paired: false }`. An old host ignores it.
	Unpair,
	/// Host → client: the pairing state after a `PairRequest` / `Unpair`. `paired` = the host now
	/// trusts this client's key. `reason` is a short token when a request was refused
	/// (`"denied"` on the popup, `"timeout"`, `"unsupported"`); empty otherwise.
	PairResult {
		paired: bool,
		#[serde(default)]
		reason: String,
	},
	/// Host → client: the person AT the host is using their own mouse (remote-desktop
	/// sessions; the host's takeover detection), with the host pointer at `x`,`y` normalized
	/// 0..1 within the streamed screen. Sent ~30 Hz while `active`, then once with
	/// `active: false` when the host mouse goes idle (remote input is held back meanwhile).
	/// The client draws that pointer labelled "Host" next to its own one. Appended for
	/// additive wire compat (an old client ignores the unknown variant).
	HostPointer { active: bool, x: f32, y: f32 },
	/// Host → client: the host's monitor list changed mid-session (a monitor plugged in or
	/// removed, a resolution / refresh / primary change) — the same list as
	/// [`StreamCaps::displays`], which the client otherwise only gets once at connect. The
	/// client refreshes its monitor picker; the streamed monitor is unaffected (capture
	/// handles its own monitor going away). Sent on each change (event-driven on Windows).
	/// Appended for additive wire compat (an old client ignores the unknown variant).
	Displays(Vec<DisplayInfo>),
	/// Host -> client: the stream shows host monitor `idx` (a [`DisplayInfo::idx`]) although
	/// the client asked for another one. Linux Wayland only today: the ScreenCast portal
	/// dialog, not the request, decides which monitor is shared, so the person at the host can
	/// pick a different one. The client moves its monitor-picker selection (and its next
	/// requests) to `idx`. Appended for additive wire compat (an old client ignores it).
	StreamedDisplay(u32),
	/// Host → client: the host could not create a real virtual controller for the pad at
	/// `slot` (macOS: the build lacks the virtual-HID entitlement; Windows: no ViGEmBus;
	/// Linux: `/dev/uinput` not writable), so that pad's input goes nowhere this session.
	/// `reason` is a [`PadFailure`](crate::input::PadFailure) wire token
	/// ([`PadFailure::as_wire`](crate::input::PadFailure::as_wire)); the client shows a
	/// localized notice for it. Sent once per failed creation. Appended for additive wire
	/// compat (an old client ignores the unknown variant).
	PadUnavailable {
		slot: u8,
		#[serde(default)]
		reason: String,
	},
	/// Host -> client: the HDR10 stream's brightness reference. `sdr_white_nits` is where the
	/// host's SDR content sits on its HDR monitor (Windows Settings -> HDR -> "SDR content
	/// brightness", about 80-480 nits): most of a remote desktop is SDR content at that level, so
	/// a client that tone-maps the PQ picture to an SDR display uses it as its reference white
	/// (instead of a fixed 203 nits) and the desktop looks as bright as it does on an SDR stream.
	/// `peak_nits` is the host monitor's peak (the mastering-display maximum): the highlight
	/// roll-off ends there. 0 = unknown (the client keeps its defaults). Sent while the native
	/// capture streams HDR10, on start and every few seconds (the session transport is lossy and
	/// the user can move the slider mid-stream). Appended for additive wire compat (an old
	/// client ignores the unknown variant).
	HdrMeta {
		#[serde(default)]
		sdr_white_nits: u16,
		#[serde(default)]
		peak_nits: u16,
	},
	/// Host → client: the client's keyboard / mouse / pen / touch does not reach the host's
	/// desktop (Linux: `/dev/uinput` not writable; macOS: no Accessibility grant; Android: the
	/// control service is off) or the window in front (Windows: an elevated window while the
	/// host is not elevated — UIPI). `reason` is an
	/// [`InputFailure`](crate::input::InputFailure) wire token
	/// ([`InputFailure::as_wire`](crate::input::InputFailure::as_wire)); the client shows a
	/// localized notice for it. Sent at session start and when the condition first shows,
	/// rate-limited by the host. Appended for additive wire compat (an old client ignores it).
	InputUnavailable {
		#[serde(default)]
		reason: String,
	},
	/// Either way: voice-call signalling for this session (see [`CallSignal`]). The call's
	/// audio itself is the mic side channel ([`DataMsg::Audio`] / [`DataMsg::AudioEnd`]),
	/// sent by BOTH peers while the call is up. Appended for additive wire compat: an old
	/// peer ignores it, so a ring to it is never answered and the caller times out.
	Call(CallSignal),
	/// Host → client: the applications playing sound on the host now (and any the client left
	/// out), for the session menu's Audio → App sounds. Sent when the list changes. A host that
	/// never sends it cannot leave apps out (the client offers nothing). Appended for additive
	/// wire compat.
	AudioApps(Vec<AudioAppInfo>),
	/// Client → host: leave the app `key` ([`AudioAppInfo::key`]) out of this session's audio
	/// (`muted`), or put it back. The host answers with a fresh [`DataMsg::AudioApps`].
	AudioAppMute { key: String, muted: bool },
	/// Host → a client it trusts (paired or let in by password): how to wake this host from rest on
	/// its LAN. A PS5 host sends its Remote Play wake credential: the client sends a DDP `WAKEUP`
	/// (UDP `port`, 9302 on a PS5) with `user-credential:<credential>` to the console's address,
	/// and to the broadcast address while it is asleep. `mac` is the console's Ethernet / Wi-Fi
	/// address (for a client that also sends a classic magic packet). Appended for additive wire
	/// compat: an old client ignores it.
	WakeInfo {
		#[serde(default)]
		mac: String,
		#[serde(default)]
		credential: u64,
		#[serde(default)]
		port: u16,
	},
}

/// One application playing sound on the host ([`DataMsg::AudioApps`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioAppInfo {
	/// What the host matches it by: the executable's file name (`Discord.exe`).
	pub key: String,
	/// What the menu shows.
	#[serde(default)]
	pub name: String,
	/// Left out of this session's audio.
	#[serde(default)]
	pub muted: bool,
	/// A voice-chat app (Discord, Teams, …): the menu lists it first with an echo note.
	#[serde(default)]
	pub voice: bool,
}

/// Voice-call signalling between the two peers of a session ([`DataMsg::Call`]). Either peer
/// may ring. Flow: `Ring` → the callee rings → `Accept` (both start sending their mic) or
/// `Decline`; the caller may `Cancel` while it rings; either side `End`s an accepted call.
/// Both sides time a ring out on their own (the transport is lossy, so a lost `Cancel` or
/// `Decline` must not leave a phone ringing). A `Ring` that crosses the peer's own `Ring`
/// counts as an `Accept` (both wanted to talk).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallSignal {
	/// "I am calling you."
	Ring,
	/// The callee answered.
	Accept,
	/// The callee refused (or it rang out on the callee's side).
	Decline,
	/// The caller hung up before an answer.
	Cancel,
	/// An answered call ended (either side).
	End,
	/// "I can take voice calls": sent by both peers when the session comes up, so a UI offers
	/// calling only to a peer that would answer (an older one never says it, and ignores a
	/// ring). Answered once with `Hello` (in case ours were lost).
	Hello,
}

impl<'de> Deserialize<'de> for DataMsg {
	fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
		// Capture the raw JSON token without materialising a serde_json::Value
		// tree.  This avoids the hot-path overhead of the previous approach, which
		// decoded every DataMsg through Value::deserialize — for byte-array
		// variants (Audio, Avatar, FileChunk.data, CursorShape.rgba_png) that
		// allocates one Value::Number per byte (~3 840 boxed numbers per 20 ms mic
		// frame at 50 fps, megabytes/sec of transient allocation on the host's
		// single session-driving task).
		//
		// We only need the Value round-trip to handle the ONE legacy compat case:
		// a pre-patch peer that sent `"FileEnd"` as a bare unit-variant string
		// (serde_json cannot decode a bare string into a struct variant).  We
		// detect that case cheaply by comparing the raw token, short-circuit it,
		// and for every other variant forward directly to the derived DataMsgWire
		// deserializer which parses Vec<u8> in one pass (no intermediate Value).
		let raw = Box::<serde_json::value::RawValue>::deserialize(de)
			.map_err(serde::de::Error::custom)?;
		if is_legacy_file_end(raw.get()) {
			// Legacy unit form `"FileEnd"` from a pre-patch peer: treat as id=0.
			return Ok(DataMsg::FileEnd { id: 0 });
		}
		serde_json::from_str::<DataMsgWire>(raw.get())
			.map(DataMsg::from)
			.map_err(serde::de::Error::custom)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn streamreq_missing_audio_quality_defaults_to_standard() {
		let json = r#"{"port":5000,"codec":"h264","encoder":"auto","width":0,"height":0}"#;
		let req: StreamReq = serde_json::from_str(json).expect("old StreamReq must deserialize");
		assert_eq!(req.audio_quality, AudioQuality::Standard);
		for (q, s) in [(AudioQuality::Standard, "\"standard\""), (AudioQuality::High, "\"high\""), (AudioQuality::Raw, "\"raw\"")] {
			assert_eq!(serde_json::to_string(&q).unwrap(), s);
		}
	}

	#[test]
	fn legacy_hdr_bit_is_not_an_hdr10_request() {
		// Old desktop clients / the mobile app send only the legacy bit: no 10-bit for them.
		let json = r#"{"port":5000,"codec":"h265","encoder":"auto","width":0,"height":0,"hdr":true}"#;
		let req: StreamReq = serde_json::from_str(json).unwrap();
		assert!(req.hdr && !req.hdr10);
		let json = r#"{"port":5000,"codec":"h265","encoder":"auto","width":0,"height":0,"hdr10":true}"#;
		assert!(serde_json::from_str::<StreamReq>(json).unwrap().hdr10);
		// WakeInfo round-trips (an old client ignores it as an unknown variant).
		let w = DataMsg::WakeInfo { mac: "aa:bb:cc:dd:ee:ff".into(), credential: 305419896, port: 9302 };
		assert_eq!(serde_json::from_str::<DataMsg>(&serde_json::to_string(&w).unwrap()).unwrap(), w);
		// An old client ignores an unknown HdrMeta: it must still be a decodable variant here.
		let m = DataMsg::HdrMeta { sdr_white_nits: 203, peak_nits: 1000 };
		let back: DataMsg = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
		assert_eq!(back, m);
	}
	#[test]
	fn streamreq_missing_loss_recovery_defaults_to_normal() {
		// Phase 0 appended `loss_recovery`; an old client omits it → Normal (long GOP).
		let json = r#"{"port":5000,"codec":"h264","encoder":"auto","width":0,"height":0}"#;
		let req: StreamReq = serde_json::from_str(json).expect("old StreamReq must deserialize");
		assert_eq!(req.loss_recovery, LossRecovery::Normal);
		assert!(!req.loss_recovery.is_active());
		// And the wire spelling is snake_case, stable across versions.
		let s = serde_json::to_string(&LossRecovery::IntraRefresh).unwrap();
		assert_eq!(s, "\"intra_refresh\"");
		let s = serde_json::to_string(&LossRecovery::ShortGop).unwrap();
		assert_eq!(s, "\"short_gop\"");
	}

	#[test]
	fn client_stats_roundtrip_and_label_rejection() {
		let cs = ClientStats {
			v: ClientStats::VERSION,
			loss: 0.031,
			rtt_ms: 121.5,
			jitter_ms: 8.25,
			kbps: 2000,
			recovery: LossRecovery::IntraRefresh,
			nack_sent: 12,
			nack_ok: 9,
			fec_ok: 3,
			point: "720p30".into(),
		};
		let back = ClientStats::parse(&cs.to_json()).expect("json parses");
		assert_eq!(back, cs);
		// The host's own encode label must never parse as client feedback.
		assert!(ClientStats::parse("NVENC · 1080p · 60fps").is_none());
		assert!(ClientStats::parse("!encoder failed").is_none());
		// Unknown/extra fields and missing fields are tolerated (additive).
		let old = ClientStats::parse(r#"{"v":1,"loss":0.5,"future_field":true}"#).unwrap();
		assert_eq!(old.loss, 0.5);
		assert_eq!(old.recovery, LossRecovery::Normal);
	}

	#[test]
	fn streamreq_missing_bitrate_and_quality_defaults() {
		// A request built before the bitrate/quality fields existed omits both. The
		// `#[serde(default)]` fields (appended at the end) must still deserialize:
		// bitrate falls back to 0 ("use host default") and quality to Balanced ("defer
		// to game_mode"). This locks the additive wire contract.
		let json = r#"{
			"port": 5000,
			"codec": "h265",
			"encoder": "auto",
			"width": 0,
			"height": 0,
			"fps": 60,
			"game_mode": true
		}"#;
		let req: StreamReq = serde_json::from_str(json).expect("old StreamReq must deserialize");
		assert_eq!(req.bitrate_kbps, 0, "missing bitrate_kbps defaults to 0");
		assert_eq!(
			req.quality,
			QualityPref::Balanced,
			"missing quality defaults to Balanced"
		);
		assert!(
			req.decode_codecs.is_empty(),
			"missing decode_codecs defaults to empty (= unknown → host doesn't clamp)"
		);
		assert!(!req.follows_codec, "a client that does not say so gets the host's error, not another codec");
		assert!(req.decode_yuv444.is_empty(), "missing decode_yuv444 → empty (4:2:0 only)");
		assert!(
			!req.media_over_session,
			"missing media_over_session defaults to false (legacy direct flows)"
		);
		assert_eq!(req.display_idx, 0, "missing display_idx defaults to 0 (host primary)");
		assert_eq!(
			req.window_hwnd, None,
			"missing window_hwnd defaults to None (full-monitor DXGI path)"
		);
		assert_eq!(
			req.audio_layout,
			ChannelLayout::Stereo,
			"missing audio_layout defaults to Stereo (the universally-decodable layout)"
		);
	}

	#[test]
	fn yuv444_only_for_a_codec_the_client_decodes_in_444() {
		let mut req: StreamReq = serde_json::from_str(
			r#"{"port":5000,"codec":"h265","encoder":"auto","width":0,"height":0,"yuv444":true}"#,
		)
		.unwrap();
		// An old client (or one whose probe decoded no 4:4:4) lists nothing: 4:2:0.
		assert!(!req.wants_yuv444("h265"));
		req.decode_yuv444 = vec!["h265".into()];
		assert!(req.wants_yuv444("h265"));
		assert!(req.wants_yuv444("HEVC"), "hevc is h265");
		// The host fell back to a codec the client cannot show in 4:4:4: 4:2:0.
		assert!(!req.wants_yuv444("h264"));
		assert!(!req.wants_yuv444("av1"));
		// Not asked for: never, whatever the client can decode.
		req.yuv444 = false;
		assert!(!req.wants_yuv444("h265"));
		let back: StreamReq = serde_json::from_str(&serde_json::to_string(&req).unwrap()).unwrap();
		assert_eq!(back.decode_yuv444, vec!["h265".to_string()]);
	}

	#[test]
	fn streamreq_window_hwnd_roundtrips() {
		// Locks the additive wire contract for the per-window capture target: a request
		// with a window HWND serializes and deserializes intact, and a request without
		// it (old client) decodes to None (full-monitor path).
		let mut req: StreamReq = serde_json::from_str(
			r#"{"port":5000,"codec":"h265","encoder":"auto","width":0,"height":0}"#,
		)
		.expect("base StreamReq must deserialize");
		assert_eq!(req.window_hwnd, None, "omitted window_hwnd → None");
		req.window_hwnd = Some(0x000A_BCDE);
		let json = serde_json::to_string(&req).unwrap();
		let back: StreamReq = serde_json::from_str(&json).unwrap();
		assert_eq!(back.window_hwnd, Some(0x000A_BCDE), "window_hwnd must roundtrip");
	}

	#[test]
	fn stream_caps_roundtrip_and_features_default() {
		let caps = StreamCaps {
			codecs: vec!["av1".into(), "h265".into(), "h264".into()],
			encoders: vec!["rkmpp".into(), "software".into()],
			features: vec!["mos".into(), "nack".into()],
			displays: vec![DisplayInfo {
				idx: 0,
				name: "DISPLAY1".into(),
				width: 2560,
				height: 1440,
				primary: true,
				modes: vec![(2560, 1440), (1920, 1080)],
				refresh_hz: 144,
				hdr: true,
			}],
		};
		let json = serde_json::to_string(&caps).unwrap();
		let back: StreamCaps = serde_json::from_str(&json).unwrap();
		assert_eq!(caps, back);
		// An old host's display entry has no `hdr` flag: SDR.
		let old_disp = r#"{"idx":0,"name":"D","width":1920,"height":1080}"#;
		assert!(!serde_json::from_str::<DisplayInfo>(old_disp).unwrap().hdr);
		// An OLD host's reply has no `features`/`displays` — must deserialize to empty.
		let old = r#"{"codecs":["h264"],"encoders":["software"]}"#;
		let caps: StreamCaps = serde_json::from_str(old).unwrap();
		assert!(caps.features.is_empty());
		assert!(caps.displays.is_empty());
	}

	#[test]
	fn window_info_roundtrip() {
		// The per-window capture-target list entry survives the JSON roundtrip (Unicode
		// title + raw HWND token).
		let w = WindowInfo {
			hwnd: 0x0001_2345,
			title: "Not Defteri — günlük.txt".into(),
		};
		let json = serde_json::to_string(&w).unwrap();
		assert_eq!(serde_json::from_str::<WindowInfo>(&json).unwrap(), w);
	}

	#[test]
	fn media_nack_roundtrip() {
		let m = DataMsg::MediaNack(vec![1, 65535, 42]);
		let json = serde_json::to_string(&m).unwrap();
		assert_eq!(serde_json::from_str::<DataMsg>(&json).unwrap(), m);
	}

	#[test]
	fn avatar_roundtrip() {
		// Locks the additive wire contract for the appended Avatar variant: raw PNG
		// bytes (incl. the 0x89 signature byte) survive the JSON roundtrip intact.
		let m = DataMsg::Avatar(vec![0x89, b'P', b'N', b'G', 0, 255, 13, 10]);
		let json = serde_json::to_string(&m).unwrap();
		assert_eq!(serde_json::from_str::<DataMsg>(&json).unwrap(), m);
	}

	#[test]
	fn peer_name_roundtrip() {
		// The pushed display name (Unicode-safe) survives the JSON roundtrip.
		let m = DataMsg::PeerName("Jane Döe".into());
		let json = serde_json::to_string(&m).unwrap();
		assert_eq!(serde_json::from_str::<DataMsg>(&json).unwrap(), m);
	}

	#[test]
	fn fs_list_and_get_roundtrip() {
		// Locks the additive wire contract for the file-manager request variants:
		// HOME-relative paths (incl. "" = HOME and non-ASCII names) survive intact.
		for m in [
			DataMsg::FsList {
				path: String::new(),
			},
			DataMsg::FsList {
				path: "Belgeler/Çalışma".into(),
			},
			DataMsg::FsGet {
				path: "Belgeler/rapor.pdf".into(),
			},
		] {
			let json = serde_json::to_string(&m).unwrap();
			assert_eq!(serde_json::from_str::<DataMsg>(&json).unwrap(), m);
		}
	}

	#[test]
	fn fs_entries_roundtrip() {
		// The listing reply: echoed path + entries (dirs first, alphabetical — the
		// producer sorts; the wire just carries the order through).
		let m = DataMsg::FsEntries {
			path: "Belgeler".into(),
			entries: vec![
				FsEntry {
					name: "Projeler".into(),
					dir: true,
					size: 0,
					sentinel: false,
				},
				FsEntry {
					name: "not.txt".into(),
					dir: false,
					size: 1234,
					sentinel: false,
				},
			],
		};
		let json = serde_json::to_string(&m).unwrap();
		assert_eq!(serde_json::from_str::<DataMsg>(&json).unwrap(), m);
		// A rejected path replies with empty entries — must roundtrip too.
		let empty = DataMsg::FsEntries {
			path: "../etc".into(),
			entries: Vec::new(),
		};
		let json = serde_json::to_string(&empty).unwrap();
		assert_eq!(serde_json::from_str::<DataMsg>(&json).unwrap(), empty);
	}

	#[test]
	fn cursor_side_channel_roundtrip() {
		// Locks the additive wire contract for the cursor side-channel variants:
		// position (two f32), a PNG shape (incl. the 0x89 signature byte + hotspot),
		// and the hidden marker all survive the JSON roundtrip intact.
		for m in [
			DataMsg::CursorPos { x: 0.5, y: 0.25 },
			DataMsg::CursorShape {
				w: 32,
				h: 32,
				hot_x: 4,
				hot_y: 2,
				rgba_png: vec![0x89, b'P', b'N', b'G', 0, 255, 13, 10],
			},
			DataMsg::CursorHidden,
		] {
			let json = serde_json::to_string(&m).unwrap();
			assert_eq!(serde_json::from_str::<DataMsg>(&json).unwrap(), m);
		}
	}

	#[test]
	fn streamreq_missing_cursor_external_defaults_false() {
		// A request built before the cursor side-channel existed omits the field; the
		// appended `#[serde(default)]` must deserialize it to false (host bakes the
		// cursor into the video, as before).
		let json = r#"{
			"port": 5000,
			"codec": "h265",
			"encoder": "auto",
			"width": 0,
			"height": 0
		}"#;
		let req: StreamReq = serde_json::from_str(json).expect("old StreamReq must deserialize");
		assert!(
			!req.cursor_external,
			"missing cursor_external defaults to false (embedded cursor)"
		);
	}

	/// Regression test for C2: `FileEnd` unit→struct variant shape change breaks
	/// cross-version file transfer.  Decodes the LITERAL old-form bytes produced
	/// by a pre-patch peer (bare string `"FileEnd"` wrapped in a `DataMsg`
	/// envelope), NOT just a fresh roundtrip — a same-build roundtrip can never
	/// catch a unit↔struct mismatch.
	#[test]
	fn file_end_legacy_unit_form_decodes() {
		// Old peers wrap the DataMsg in a Msg::Data envelope; the service layer
		// calls dec(bytes) which runs serde_json::from_slice.  The relevant inner
		// JSON for a bare FileEnd as emitted by an old build is:
		//   {"Data":"FileEnd"}
		// But what we test here is the DataMsg layer in isolation:
		let old_form = r#""FileEnd""#;
		let got: DataMsg = serde_json::from_str(old_form)
			.expect("legacy unit-form \"FileEnd\" must decode (C2 regression)");
		assert_eq!(
			got,
			DataMsg::FileEnd { id: 0 },
			"legacy FileEnd must decode with id=0"
		);
	}

	#[test]
	fn file_end_new_struct_form_roundtrips() {
		// New peers produce {"FileEnd":{"id":N}}; must survive roundtrip AND
		// decode from a hardcoded literal (guards against a future regression
		// where we accidentally re-emit the old unit form).
		let m = DataMsg::FileEnd { id: 7 };
		let json = serde_json::to_string(&m).unwrap();
		// Verify the serialized form is the new struct shape, not the legacy
		// bare string.  An old peer (unit form) would produce `"FileEnd"`;
		// if we see that here the Serialize impl regressed.
		assert!(
			json.contains(r#"{"FileEnd":"#),
			"FileEnd must serialize as struct variant {{\"FileEnd\":...}}, got: {json}"
		);
		let back: DataMsg = serde_json::from_str(&json)
			.expect("new struct-form FileEnd must decode");
		assert_eq!(back, m, "FileEnd id=7 must roundtrip");
	}

	#[test]
	fn file_end_new_struct_form_literal_decodes() {
		// Literal bytes a new peer produces — ensures new↔new still works.
		let new_form = r#"{"FileEnd":{"id":3}}"#;
		let got: DataMsg = serde_json::from_str(new_form)
			.expect("new struct-form FileEnd literal must decode");
		assert_eq!(got, DataMsg::FileEnd { id: 3 });
	}

	#[test]
	fn file_end_new_struct_form_missing_id_defaults_zero() {
		// New peer omits id (e.g. a single-transfer build that doesn't set it).
		let new_form_no_id = r#"{"FileEnd":{}}"#;
		let got: DataMsg = serde_json::from_str(new_form_no_id)
			.expect("FileEnd with empty map must decode with id=0");
		assert_eq!(got, DataMsg::FileEnd { id: 0 });
	}

	#[test]
	fn quality_pref_serde_is_lowercase() {
		// The wire form is lowercase so the JS/Rust string mapping stays in sync.
		assert_eq!(
			serde_json::to_string(&QualityPref::Latency).unwrap(),
			"\"latency\""
		);
		assert_eq!(
			serde_json::to_string(&QualityPref::Quality).unwrap(),
			"\"quality\""
		);
		assert_eq!(
			serde_json::from_str::<QualityPref>("\"balanced\"").unwrap(),
			QualityPref::Balanced
		);
		assert_eq!(QualityPref::default(), QualityPref::Balanced);
	}

	#[test]
	fn input_unavailable_decodes_without_reason_and_wire_shape_is_stable() {
		let m: DataMsg = serde_json::from_str(r#"{"InputUnavailable":{}}"#).unwrap();
		assert_eq!(m, DataMsg::InputUnavailable { reason: String::new() });
		let json = serde_json::to_string(&DataMsg::InputUnavailable { reason: "win_elevated".into() }).unwrap();
		assert_eq!(json, r#"{"InputUnavailable":{"reason":"win_elevated"}}"#);
	}

	/// Guard against the DataMsgWire shadow-enum drift trap (bug C21).
	///
	/// Every `DataMsg` variant must survive a serialize→deserialize roundtrip
	/// through the custom `Deserialize` impl (which delegates to `DataMsgWire`).
	/// If a variant is present in `DataMsg` but missing from `DataMsgWire` / its
	/// `From` impl, the `from_str` inside `DataMsg::deserialize` returns an error
	/// and the assertion here panics — catching the omission in CI before it
	/// silently drops messages at runtime.
	///
	/// When you add a new `DataMsg` variant you MUST add a corresponding entry to
	/// this test (and mirror the variant in `DataMsgWire` + its `From` impl).
	#[test]
	fn data_msg_all_variants_roundtrip() {
		let cases: &[DataMsg] = &[
			DataMsg::Clipboard("hello".into()),
			DataMsg::Chat("world".into()),
			DataMsg::FileBegin { id: 1, name: "foo.bin".into(), size: 1024, chunks: 4 },
			DataMsg::FileChunk { id: 1, index: 2, data: vec![0xDE, 0xAD, 0xBE, 0xEF] },
			DataMsg::FileEnd { id: 1 },
			DataMsg::Audio(vec![0x01, 0x02, 0x03]),
			DataMsg::AudioEnd,
			DataMsg::Stats("NVENC · 1080p · 60fps".into()),
			DataMsg::ReverseRequest("123456789".into()),
			DataMsg::DisplayRotation(180),
			DataMsg::MediaNack(vec![1, 2, 65535]),
			DataMsg::Avatar(vec![0x89, b'P', b'N', b'G']),
			DataMsg::FsList { path: "Belgeler".into() },
			DataMsg::FsEntries {
				path: "Belgeler".into(),
				entries: vec![FsEntry { name: "a.txt".into(), dir: false, size: 42, sentinel: false }],
			},
			DataMsg::FsGet { path: "Belgeler/a.txt".into() },
			DataMsg::PeerName("Jane".into()),
			DataMsg::PeerId("641 724 395".into()),
			DataMsg::CursorPos { x: 0.5, y: 0.25 },
			DataMsg::CursorShape {
				w: 32,
				h: 32,
				hot_x: 1,
				hot_y: 1,
				rgba_png: vec![0x89, b'P', b'N', b'G'],
			},
			DataMsg::CursorHidden,
			DataMsg::Rumble { slot: 0, large: 200, small: 80 },
			DataMsg::CursorLabel(false),
			DataMsg::MediaRfi { first: 65530, last: 4 },
			DataMsg::ProbeReq { rates_kbps: vec![2_500, 5_000, 10_000], train_ms: 150 },
			DataMsg::PointerLock(true),
			DataMsg::Ds5Output { slot: 1, report: vec![0x0C, 0x14, 0, 0, 0, 0, 0, 0, 0, 0, 0x21] },
			DataMsg::Ds5Caps {
				slot: 0,
				transport: crate::input::ds5::wire::Ds5Transport::Bt,
				features: crate::input::ds5::Ds5Features { speaker: false, ..Default::default() },
			},
			DataMsg::Ds5Feature { slot: 0, id: 0x09, data: vec![0x09, 1, 2, 3, 4, 5, 6] },
			DataMsg::Ds5Mic { slot: 2, on: true },
			DataMsg::Ds5Mic { slot: 0, on: false },
			DataMsg::PairRequest { name: "Salon PC'si".into() },
			DataMsg::Unpair,
			DataMsg::PairResult { paired: true, reason: String::new() },
			DataMsg::PairResult { paired: false, reason: "denied".into() },
			DataMsg::HostPointer { active: true, x: 0.25, y: 0.75 },
			DataMsg::HostPointer { active: false, x: 0.0, y: 0.0 },
			DataMsg::Displays(vec![DisplayInfo {
				idx: 1,
				name: "DISPLAY2".into(),
				width: 2560,
				height: 1440,
				primary: false,
				modes: vec![(2560, 1440), (1920, 1080)],
				refresh_hz: 144,
				hdr: false,
			}]),
			DataMsg::Displays(vec![]),
			DataMsg::StreamedDisplay(1),
			DataMsg::PadUnavailable { slot: 1, reason: "mac_entitlement".into() },
			DataMsg::HdrMeta { sdr_white_nits: 240, peak_nits: 1000 },
			DataMsg::InputUnavailable { reason: "uinput_denied".into() },
			DataMsg::InputUnavailable { reason: String::new() },
			DataMsg::Call(CallSignal::Ring),
			DataMsg::Call(CallSignal::Accept),
			DataMsg::Call(CallSignal::Decline),
			DataMsg::Call(CallSignal::Cancel),
			DataMsg::Call(CallSignal::End),
			DataMsg::Call(CallSignal::Hello),
			DataMsg::AudioApps(vec![AudioAppInfo {
				key: "Discord.exe".into(),
				name: "Discord".into(),
				muted: true,
				voice: true,
			}]),
			DataMsg::AudioApps(Vec::new()),
			DataMsg::AudioAppMute { key: "Discord.exe".into(), muted: true },
		];

		for msg in cases {
			let json = serde_json::to_string(msg)
				.unwrap_or_else(|e| panic!("DataMsg::{msg:?} failed to serialize: {e}"));
			let back: DataMsg = serde_json::from_str(&json).unwrap_or_else(|e| {
				panic!(
					"DataMsg::{msg:?} failed to deserialize (missing from DataMsgWire?): {e}\n  json={json}"
				)
			});
			assert_eq!(
				&back, msg,
				"DataMsg::{msg:?} roundtrip mismatch (From<DataMsgWire> bug?)"
			);
		}
	}

	/// Pairing messages tolerate missing optional fields (a minimal / future peer).
	#[test]
	fn pair_messages_missing_fields_default() {
		let m: DataMsg = serde_json::from_str(r#"{"PairRequest":{}}"#).unwrap();
		assert_eq!(m, DataMsg::PairRequest { name: String::new() });
		let m: DataMsg = serde_json::from_str(r#"{"PairResult":{"paired":true}}"#).unwrap();
		assert_eq!(m, DataMsg::PairResult { paired: true, reason: String::new() });
		let m: DataMsg = serde_json::from_str(r#""Unpair""#).unwrap();
		assert_eq!(m, DataMsg::Unpair);
	}

	/// Locks the additive wire contract for the new `target` field in `GamepadSlot`:
	/// a slot with an explicit target serializes and deserializes intact.
	#[test]
	fn gamepad_slot_roundtrips_target() {
		use crate::input::{EmulationTarget, GamepadKind, GamepadState};
		let ev = InputEvent::GamepadSlot {
			slot: 1,
			kind: GamepadKind::Ds5,
			target: EmulationTarget::Ds4,
			state: GamepadState {
				buttons: 0x0080,   // START pressed
				left_x: -10000,
				left_y: 5000,
				right_x: 0,
				right_y: 0,
				left_trigger: 128,
				right_trigger: 0,
			},
		};
		let json = serde_json::to_string(&ev).unwrap();
		let back: InputEvent = serde_json::from_str(&json).unwrap();
		assert_eq!(ev, back, "GamepadSlot with explicit target must roundtrip");
	}

	/// Locks back-compat: an old client that omits `target` deserializes with
	/// `EmulationTarget::Auto` (aa27077 compatibility guarantee).
	#[test]
	fn gamepad_slot_missing_target_defaults_auto() {
		use crate::input::{EmulationTarget, GamepadKind, GamepadState};
		// Literal JSON produced by a pre-T6 client (no `target` field).
		let json = r#"{"GamepadSlot":{"slot":0,"kind":"Ds4","state":{"buttons":0,"left_x":0,"left_y":0,"right_x":0,"right_y":0,"left_trigger":0,"right_trigger":0}}}"#;
		let ev: InputEvent = serde_json::from_str(json).expect("old GamepadSlot must deserialize");
		match ev {
			InputEvent::GamepadSlot { slot, kind, target, state } => {
				assert_eq!(slot, 0);
				assert_eq!(kind, GamepadKind::Ds4);
				assert_eq!(
					target,
					EmulationTarget::Auto,
					"missing target must default to Auto (back-compat)"
				);
				assert_eq!(state, GamepadState::default());
			}
			other => panic!("expected GamepadSlot, got {other:?}"),
		}
	}

	/// Pen / touch travel as plain JSON (literal form locked so a future change stays
	/// additive), and an OLD host's `InputEvent` (no such variants) fails to parse them —
	/// the service's `dec` then drops the message instead of misreading it.
	#[test]
	fn pen_and_touch_wire_form() {
		use crate::input::pen_touch::{PenState, TouchFrame, TouchPoint};
		let pen = InputEvent::Pen(PenState {
			x: 0.5,
			y: 0.25,
			pressure: 0.75,
			in_range: true,
			contact: true,
			..Default::default()
		});
		let json = serde_json::to_string(&pen).unwrap();
		assert!(json.starts_with(r#"{"Pen":{"x":0.5,"y":0.25,"pressure":0.75"#), "{json}");
		assert_eq!(serde_json::from_str::<InputEvent>(&json).unwrap(), pen);
		let touch = InputEvent::Touch(TouchFrame::new(&[TouchPoint { id: 3, x: 0.5, y: 0.5, pressure: 0.0 }]));
		let json = serde_json::to_string(&touch).unwrap();
		assert_eq!(json, r#"{"Touch":[{"id":3,"x":0.5,"y":0.5,"pressure":0.0}]}"#);
		assert_eq!(serde_json::from_str::<InputEvent>(&json).unwrap(), touch);
		// A newer client may add pen fields; this host ignores them.
		let ev: InputEvent =
			serde_json::from_str(r#"{"Pen":{"x":0.1,"y":0.2,"in_range":true,"future":1}}"#).unwrap();
		assert!(matches!(ev, InputEvent::Pen(p) if p.in_range && !p.contact));
		// What an old host sees: an enum without these variants rejects the message.
		#[derive(serde::Deserialize)]
		#[allow(dead_code)]
		enum OldInputEvent {
			PointerMotion { x: f64, y: f64 },
		}
		assert!(serde_json::from_str::<OldInputEvent>(&json).is_err());
	}

	/// Touchpad gestures: literal JSON form locked; an old host rejects (drops) them.
	#[test]
	fn gesture_wire_form() {
		use crate::input::gesture::GestureKind;
		let ev = InputEvent::Gesture { fingers: 3, kind: GestureKind::SwipeDown };
		let json = serde_json::to_string(&ev).unwrap();
		assert_eq!(json, r#"{"Gesture":{"fingers":3,"kind":"SwipeDown"}}"#);
		assert_eq!(serde_json::from_str::<InputEvent>(&json).unwrap(), ev);
		let tap: InputEvent = serde_json::from_str(r#"{"Gesture":{"fingers":4,"kind":"Tap"}}"#).unwrap();
		assert_eq!(tap, InputEvent::Gesture { fingers: 4, kind: GestureKind::Tap });
		#[derive(serde::Deserialize)]
		#[allow(dead_code)]
		enum OldInputEvent {
			PointerMotion { x: f64, y: f64 },
			Pinch { phase: u8, scale: f64 },
		}
		assert!(serde_json::from_str::<OldInputEvent>(&json).is_err());
	}
}
