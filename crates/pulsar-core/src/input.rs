//! Game controller support.
//!
//! Physical controllers are read on the **client** by the desktop app via SDL3
//! (`gilrs` was removed; this crate only holds the shared types/normalization
//! and the virtual-pad backends). The app normalizes them into a
//! transport-friendly [`GamepadState`], and the **host** replays them through a
//! [`VirtualGamepad`] backend (ViGEm on Windows, uinput on Linux, an
//! `IOHIDUserDevice` virtual HID pad on macOS).
//!
//! DualShock 3/4, DualSense, Xbox and generic pads are all supported; the
//! controller *kind* is detected from its USB vendor/product id so the host can
//! present a matching virtual device.

mod types;

/// DualSense passthrough (triggers, HD haptics, speaker/mic) — see `docs/dualsense.md`.
pub mod ds5;

/// Pen (stylus) and multi-touch: wire state types, the host injectors (Windows synthetic
/// pointer devices, Linux uinput tablet + multitouch, macOS CGEvent tablet / touch-as-mouse)
/// and the client-side gate + mouse fallback.
pub mod pen_touch;

/// Multi-finger touchpad gestures: the wire kind and the host's per-OS action (what the host
/// user configured for the gesture — Windows registry, macOS trackpad prefs, GNOME / KDE).
pub mod gesture;

/// High-resolution scroll: wire browser pixels → each host OS's fine wheel unit
/// (Windows WHEEL_DELTA fractions, Linux REL_WHEEL_HI_RES, macOS pixel scroll).
pub mod wheel;

/// Client-side batching of high-rate pointer motion / scroll (≤ one packet per ~1 ms per
/// kind, no delay for the event that starts a burst, edges keep their order).
pub mod coalesce;

/// Client: the keys, buttons and pads it holds down on the host, to let go of them when it stops sending input.
pub mod held;

/// macOS host: the display behind an avfoundation capture device (pointer / pen geometry).
pub mod avf_screens;

/// Mouse button ids on the wire (left / right / middle / back / forward) and their per-OS
/// codes, shared by every capture and injection path.
pub mod mouse_button;

/// Host keyboard tables that must compile (and be tested) on every target: the Linux host's
/// character → key lookup over its own layout, and the macOS host's evdev → virtual key table.
pub mod keytables;

/// Host-side input permission checks (Linux uinput, macOS Accessibility, Windows UIPI) and
/// the [`InputFailure`] wire token the host sends the client as `DataMsg::InputUnavailable`.
pub mod permission;
pub use permission::InputFailure;

/// When the host tells the client its input does not reach it, and when it retries the
/// failed injector or the preflight (per-session gate).
pub mod notice;

/// Per-controller vibration strength (off / weak / medium / strong) on the client.
pub mod rumble_strength;

pub use types::{
	axis_to_i16, button, create_virtual_pad, create_virtual_pad_checked, create_virtual_pad_target,
	ds4_report_fields, model_name, touch_to_delta, trigger_to_u8, vid_pid_from_sdl_guid, xinput_buttons,
	ControllerInfo, EmulationTarget, GamepadKind, GamepadState, PadFailure, RecordingPad,
	ResolvedTarget, RumbleReader, VirtualGamepad,
};

/// Pure virtual-HID gamepad building blocks (report descriptors, input/feature reports,
/// rumble decoding) for the macOS `IOHIDUserDevice` backend; platform-independent so the
/// layouts are unit-tested everywhere.
pub mod virtual_hid;

/// macOS host-side virtual gamepad via `IOHIDUserDevice` — see [`mac_hid::MacHidGamepad`].
#[cfg(target_os = "macos")]
mod mac_hid;

/// Leftover virtual pads of a dead Pulsar: the pad record + pure cleanup decisions.
pub mod pad_registry;
/// Removing those leftovers (Windows SetupAPI/CfgMgr32) and recording live pads.
pub mod pad_cleanup;

/// Windows host-side virtual gamepad via **ViGEmBus** — see [`vigem::ViGEmGamepad`].
#[cfg(windows)]
pub mod vigem;

/// Windows host-side virtual gamepad via Duo's own controller driver (inside a Duo
/// multi-seat session) — see [`duo::DuoGamepad`].
#[cfg(windows)]
mod duo;
/// DualSense through Duo's driver (DualSense passthrough host inside a Duo seat).
#[cfg(windows)]
pub use duo::{duo_available, duo_ds5_interfaces, duo_pads_wanted, DuoDs5};

/// Linux host-side uinput backends (virtual gamepad + desktop input).
#[cfg(target_os = "linux")]
mod uinput;

/// Linux host: the host layout's character → key table for typing `InputEvent::Char`.
#[cfg(target_os = "linux")]
mod host_keymap_linux;

/// DS4/DS5 touchpad-as-mouse gesture logic (one finger = pointer, two = scroll, press =
/// click), shared by every client reader: Linux evdev below, and the desktop app's SDL3 /
/// DualSense raw-HID readers on Windows and macOS.
pub mod touchpad_mouse;

/// Which client session a controller's input goes to (tabs, split-screen panes, pad
/// locks, split "press to join"). Shared by the desktop app's gamepad forward loop and
/// its touchpad-as-mouse readers so both route a pad the same way.
pub mod pad_route;

/// DS4/DS5 touchpad-as-mouse reader via evdev (Linux client-side).
///
/// Enumerates `/dev/input/event*` for a Sony touchpad device and feeds its two
/// multitouch slots + pad click into [`touchpad_mouse::TouchpadMouse`].
#[cfg(target_os = "linux")]
pub mod touchpad_linux;

/// Windows host-side mouse + keyboard injection via `SendInput`.
#[cfg(windows)]
mod windows;

/// Windows host-side per-WINDOW mouse + keyboard injection via `PostMessage`
/// (same-host co-op: route a window-captured session's input to THAT window's
/// message pump instead of the global desktop). See [`window_win::WindowInput`]
/// for the honest ceiling (message-pump apps only, NOT DirectInput/RawInput games).
#[cfg(windows)]
mod window_win;

/// Pure helpers of the Linux/macOS per-window injectors (pointer mapping, X11
/// keysym lookup, scroll accumulation) — compiled everywhere so they are tested.
mod window_common;

/// Linux per-WINDOW injection for X11 / XWayland windows (`SendEvent`, XTest when
/// the window is in front). See [`window_x11::WindowInput`] for the ceiling (XI2
/// clients ignore synthetic core events; native Wayland windows are impossible).
#[cfg(target_os = "linux")]
mod window_x11;

/// macOS per-WINDOW injection (`CGEventPostToPid` to the window's owning process).
/// See [`window_mac::WindowInput`] for the ceiling.
#[cfg(target_os = "macos")]
mod window_mac;

/// macOS host-side mouse + keyboard injection via CoreGraphics `CGEvent`.
#[cfg(target_os = "macos")]
mod macos;

/// No-op desktop-input stub for platforms without a real backend.
#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
mod desktop_stub;

/// Host-side mouse + keyboard injection for remote control. Linux uses uinput
/// (works on Wayland and X11), Windows uses the Win32 `SendInput` API, and macOS
/// uses CoreGraphics `CGEvent` (the same user-mode approach Parsec uses for desktop
/// control on each OS); any remaining platform is a no-op stub.
#[cfg(target_os = "linux")]
pub use uinput::DesktopInput;

#[cfg(windows)]
pub use windows::{evdev_to_raw_key, DesktopInput, MonitorRect};

/// Per-window input injector, same API on every desktop OS: Windows = PostMessage
/// (HWND), Linux = X11 SendEvent/XTest (XID), macOS = CGEventPostToPid (CGWindowID).
/// Selected per-session by the host when the session's capture target is a specific
/// window (a launched game / picked app). Each backend documents its ceiling.
#[cfg(windows)]
pub use window_win::WindowInput;
#[cfg(target_os = "linux")]
pub use window_x11::WindowInput;
#[cfg(target_os = "macos")]
pub use window_mac::WindowInput;

#[cfg(target_os = "macos")]
pub use macos::DesktopInput;

/// macOS host: notice the local user's own mouse (listen-only CGEventTap that skips Pulsar's
/// tagged injected events) — the desktop app's "host takes the mouse back" detection.
#[cfg(target_os = "macos")]
pub mod local_pointer_macos;

#[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
pub use desktop_stub::DesktopInput;

// Controller reading + rumble now live in the app crate via SDL3 (sdl3-sys) —
// see desktop-app/src-tauri/src/controllers.rs. gilrs is gone (one library, the
// Moonlight model, and it rumbles pads with no evdev EV_FF). pulsar-core keeps only
// the shared data types (GamepadState/Kind, the VirtualGamepad host trait, helpers).
