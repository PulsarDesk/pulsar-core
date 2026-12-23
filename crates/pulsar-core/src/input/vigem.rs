//! Windows host-side virtual gamepad via **ViGEmBus**. Supports Xbox 360 and
//! DualShock 4 emulation targets (ViGEm has no DS3 or DS5 target; those are
//! presented as DS4). Needs the ViGEmBus driver installed; `new_target` errors
//! if it isn't, and the caller falls back to a recording pad.
//!
//! note: unstable_ds4 is an unstable vigem-client feature, pinned via Cargo.lock 0.1.4

use super::{
	ds4_report_fields, xinput_buttons, GamepadKind, GamepadState, ResolvedTarget, RumbleReader,
	VirtualGamepad,
};

enum Backend {
	Xbox360(vigem_client::Xbox360Wired<vigem_client::Client>),
	Ds4(vigem_client::DualShock4Wired<vigem_client::Client>),
}

pub struct ViGEmGamepad {
	kind: GamepadKind,
	backend: Backend,
	/// DS4 report timestamp (5.333µs units) — MUST advance between sends or some apps
	/// (incl. Steam) ignore the DS4 input, notably the PS/guide button (matches Sunshine's
	/// `ds4_update_ts_and_send`). Incremented from real elapsed time on each apply.
	ds4_ts: u16,
	ds4_last: Option<std::time::Instant>,
	/// The XInput slot this pad was found in (`None` = not measured yet; `Some(None)` = not
	/// found). Measured once, on demand — see [`ViGEmGamepad::xinput_slot`].
	slot: Option<Option<u32>>,
	/// The Xbox 360 target's rumble notification request (one per target), taken by
	/// [`VirtualGamepad::rumble_reader`].
	x_notify: std::sync::Mutex<Option<std::pin::Pin<Box<vigem_client::XRequestNotification>>>>,
}

/// `GUID_DEVINTERFACE_BUSENUM_VIGEM`: how every program finds the bus driver.
pub const BUS_INTERFACE: u128 = 0x96E42B22_F5E9_42F8_B043_ED0F932F014F;

/// The oldest driver that takes the full DualShock 4 report. With an older one a virtual
/// DualShock 4 has no PS button.
pub const FULL_DS4_VERSION: &str = "1.17";

/// A ViGEmBus is there and speaks our version of its interface: pads can be created.
pub fn bus_answers() -> bool {
	vigem_client::Client::connect().is_ok()
}

/// The device ids (`ROOT\SYSTEM\0001`) of every running ViGEmBus, whoever installed it.
pub fn buses() -> Vec<String> {
	bus_nodes().into_iter().map(|n| n.0).collect()
}

/// How many virtual pads are plugged into the running buses, from any program. The driver takes
/// a pad away when the program that made it closes or dies, so these are all in use.
pub fn pads_connected() -> usize {
	use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
	bus_nodes()
		.iter()
		.map(|(_, bus)| unsafe {
			let mut child = 0u32;
			let mut n = 0;
			let mut r = CM_Get_Child(&mut child, *bus, 0);
			while r == CR_SUCCESS {
				n += 1;
				let of = child;
				r = CM_Get_Sibling(&mut child, of, 0);
			}
			n
		})
		.sum()
}

/// `(device id, devinst)` of every running bus.
fn bus_nodes() -> Vec<(String, u32)> {
	use windows_sys::Win32::Devices::DeviceAndDriverInstallation::*;
	let guid = windows_sys::core::GUID::from_u128(BUS_INTERFACE);
	let mut out = Vec::new();
	unsafe {
		let set = SetupDiGetClassDevsW(
			&guid,
			std::ptr::null(),
			std::ptr::null_mut(),
			DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
		);
		if set == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE as HDEVINFO {
			return out;
		}
		for i in 0.. {
			let mut dev: SP_DEVINFO_DATA = std::mem::zeroed();
			dev.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
			if SetupDiEnumDeviceInfo(set, i, &mut dev) == 0 {
				break;
			}
			let mut id = [0u16; 512];
			if CM_Get_Device_IDW(dev.DevInst, id.as_mut_ptr(), id.len() as u32, 0) == CR_SUCCESS {
				let n = id.iter().position(|&c| c == 0).unwrap_or(id.len());
				out.push((String::from_utf16_lossy(&id[..n]), dev.DevInst));
			}
		}
		SetupDiDestroyDeviceInfoList(set);
	}
	out
}

impl ViGEmGamepad {
	/// Create a virtual gamepad for `kind` with an explicit emulation target.
	///
	/// - `ResolvedTarget::Xbox360` → ViGEm Xbox 360 Wired target.
	/// - `ResolvedTarget::Ds4` → ViGEm DualShock 4 Wired target (DS3/DS5 are
	///   presented as DS4, the only Sony target ViGEm supports).
	pub fn new_target(
		kind: GamepadKind,
		resolved: ResolvedTarget,
	) -> Result<Self, Box<dyn std::error::Error>> {
		let client = vigem_client::Client::connect()?;
		let mut x_notify = None;
		let backend = match resolved {
			ResolvedTarget::Xbox360 => {
				let mut t = vigem_client::Xbox360Wired::new(
					client,
					vigem_client::TargetId::XBOX360_WIRED,
				);
				t.plugin()?;
				t.wait_ready()?;
				match t.request_notification() {
					Ok(n) => x_notify = Some(Box::pin(n)),
					Err(e) => tracing::warn!(err = ?e, "rumble: Xbox 360 notification request failed"),
				}
				Backend::Xbox360(t)
			}
			ResolvedTarget::Ds4 => {
				let mut t = vigem_client::DualShock4Wired::new(
					client,
					vigem_client::TargetId::DUALSHOCK4_WIRED,
				);
				t.plugin()?;
				t.wait_ready()?;
				Backend::Ds4(t)
			}
		};
		Ok(Self {
			kind,
			backend,
			ds4_ts: 0,
			ds4_last: None,
			slot: None,
			x_notify: std::sync::Mutex::new(x_notify),
		})
	}

	/// Convenience wrapper: create an Xbox 360 target (keeps existing call sites
	/// that predate the multi-target API compiling without changes).
	#[allow(dead_code)]
	pub fn new(kind: GamepadKind) -> Result<Self, Box<dyn std::error::Error>> {
		Self::new_target(kind, ResolvedTarget::Xbox360)
	}
}

/// Find which XInput slot (0..=3) shows this virtual pad. ViGEmBus's own "get user index"
/// answered 0 for every pad on a real host (2026-11-10, two pads in slots 0 and 1), so measure
/// it: report a signature right-stick X for a moment, see which slot echoes it, then report
/// neutral again. The host process itself is never hooked, so it sees the real slots. Takes
/// tens of ms; called once per pad, only when same-host co-op needs it.
fn find_xinput_slot(t: &mut vigem_client::Xbox360Wired<vigem_client::Client>) -> Option<u32> {
	use windows_sys::Win32::UI::Input::XboxController::{XInputGetState, XINPUT_STATE};
	const SIG: i16 = 12345;
	let g = vigem_client::XGamepad { thumb_rx: SIG, ..Default::default() };
	t.update(&g).ok()?;
	let mut found = None;
	for _ in 0..50 {
		std::thread::sleep(std::time::Duration::from_millis(10));
		for i in 0..4u32 {
			let mut st: XINPUT_STATE = unsafe { std::mem::zeroed() };
			if unsafe { XInputGetState(i, &mut st) } == 0 && st.Gamepad.sThumbRX == SIG {
				found = Some(i);
			}
		}
		if found.is_some() {
			break;
		}
	}
	let _ = t.update(&vigem_client::XGamepad::default());
	found
}

impl VirtualGamepad for ViGEmGamepad {
	fn kind(&self) -> GamepadKind {
		self.kind
	}

	fn xinput_slot(&mut self) -> Option<u32> {
		if let Some(s) = self.slot {
			return s;
		}
		// DS4 is not an XInput device (games read it via DirectInput/HID/SDL).
		let Backend::Xbox360(t) = &mut self.backend else {
			self.slot = Some(None);
			return None;
		};
		let found = find_xinput_slot(t);
		self.slot = Some(found);
		found
	}

	fn apply(&mut self, state: &GamepadState) {
		// Advance the DS4 report timestamp from real elapsed time (5.333µs units) so it
		// changes between sends — Steam/others require this to register DS4 input, the PS
		// button especially. play.rs streams gamepad frames ~60Hz, so this ticks steadily.
		let now = std::time::Instant::now();
		let delta_ns = self
			.ds4_last
			.map(|t| now.duration_since(t).as_nanos())
			.unwrap_or(0);
		self.ds4_ts = self.ds4_ts.wrapping_add((delta_ns / 5333) as u16);
		self.ds4_last = Some(now);
		let ds4_ts = self.ds4_ts;
		match &mut self.backend {
			Backend::Xbox360(t) => {
				let pad = vigem_client::XGamepad {
					buttons: vigem_client::XButtons {
						raw: xinput_buttons(state),
					},
					// XInput thumb Y is up-positive, same as our GamepadState — no invert.
					thumb_lx: state.left_x,
					thumb_ly: state.left_y,
					thumb_rx: state.right_x,
					thumb_ry: state.right_y,
					left_trigger: state.left_trigger,
					right_trigger: state.right_trigger,
				};
				let _ = t.update(&pad);
			}
			Backend::Ds4(t) => {
				let (buttons, special, lx, ly, rx, ry) = ds4_report_fields(state);
				// Submit the COMPLETE 63-byte DS4_REPORT_EX: ViGEmBus only surfaces the PS
				// button (special bit 0) + touchpad to Windows/Steam through the extended
				// report — the legacy basic report drops them (matches Sunshine's path).
				let ex = vigem_client::DS4ReportEx {
					thumb_lx: lx,
					thumb_ly: ly,
					thumb_rx: rx,
					thumb_ry: ry,
					buttons,
					special,
					trigger_l: state.left_trigger,
					trigger_r: state.right_trigger,
					timestamp: ds4_ts,
					..Default::default()
				};
				// DEBUG (PS/guide diagnosis): log the FIRST update_ex result so we can tell
				// whether the EX IOCTL path is active or falling back to the legacy report.
				let ex_res = t.update_ex(&ex);
				{
					use std::sync::Once;
					static EX_LOG: Once = Once::new();
					EX_LOG.call_once(|| match &ex_res {
						Ok(()) => tracing::info!("DS4 update_ex OK — extended report path active"),
						Err(e) => tracing::warn!(err = ?e, "DS4 update_ex FAILED — falling back to legacy report (no PS button)"),
					});
				}
				// Fall back to the legacy report if the EX IOCTL is unavailable (ViGEmBus
				// < 1.17), so the pad still works (just without the PS button) — never worse.
				if ex_res.is_err() {
					let report = vigem_client::DS4Report {
						thumb_lx: lx,
						thumb_ly: ly,
						thumb_rx: rx,
						thumb_ry: ry,
						buttons,
						special,
						trigger_l: state.left_trigger,
						trigger_r: state.right_trigger,
					};
					let _ = t.update(&report);
				}
			}
		}
	}

	fn rumble_reader(&self) -> Option<Box<dyn RumbleReader>> {
		match &self.backend {
			Backend::Ds4(t) => Some(Box::new(Ds4Rumble { notifier: t.notifier() })),
			// XInput rumble through the target's notification request (taken once).
			Backend::Xbox360(_) => {
				let req = self.x_notify.lock().unwrap_or_else(|e| e.into_inner()).take()?;
				Some(Box::new(X360Rumble { req }))
			}
		}
	}
}

/// Blocking rumble reader over a ViGEm Xbox 360 notification request.
struct X360Rumble {
	req: std::pin::Pin<Box<vigem_client::XRequestNotification>>,
}
impl RumbleReader for X360Rumble {
	fn next(&mut self) -> Option<(u8, u8)> {
		loop {
			// Blocks until the game sets the motors (or the LED); errors once the pad is
			// unplugged (the request is aborted).
			self.req.as_mut().request();
			match self.req.as_mut().poll(true) {
				Ok(Some(n)) => return Some((n.large_motor, n.small_motor)),
				Ok(None) => continue,
				Err(e) => {
					tracing::debug!(err = ?e, "rumble: Xbox 360 notification ended");
					return None;
				}
			}
		}
	}
}

/// Blocking rumble reader over a ViGEm DS4 notification channel.
struct Ds4Rumble {
	notifier: vigem_client::Ds4Notifier,
}
impl RumbleReader for Ds4Rumble {
	fn next(&mut self) -> Option<(u8, u8)> {
		// Blocks until the game sends rumble; None when the virtual pad is unplugged.
		match self.notifier.await_notification() {
			Ok(n) => Some((n.large_motor, n.small_motor)),
			Err(e) => {
				tracing::warn!(err = ?e, "rumble: DS4 await_notification failed (IOCTL/struct issue?)");
				None
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Reads only, on whatever PC this runs: whoever answers is also listed.
	#[test]
	fn a_bus_that_answers_is_listed() {
		let buses = buses();
		eprintln!("buses {buses:?}, pads {}", pads_connected());
		assert!(!bus_answers() || !buses.is_empty());
		assert!(!buses.is_empty() || pads_connected() == 0);
	}
}
