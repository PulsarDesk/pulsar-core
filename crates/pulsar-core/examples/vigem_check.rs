//! Checks the virtual Xbox 360 and DualShock 4 pads of this PC, without any real controller.
//!
//! ```text
//! cargo run -p pulsar-core --example vigem_check -- <command>
//!   status          the ViGEmBus drivers that run and the pads plugged in now (reads only)
//!   check           plug in each kind of pad, read its buttons, sticks and triggers back
//!                   through Windows, send it a rumble, unplug it, look for leftovers
//!   cycles [n=50]   plug in and unplug each kind n times
//!   crash           a second process plugs both in and dies; nothing may be left behind
//! ```
//!
//! Exit code 0 = everything passed. Unplug real DualShock 4 pads first, and close games:
//! they would see the test pads.

type Fail = Box<dyn std::error::Error>;

fn main() {
	#[cfg(windows)]
	let r = win::run();
	#[cfg(not(windows))]
	let r: Result<(), Fail> = Err("ViGEmBus exists on Windows only".into());
	if let Err(e) = r {
		eprintln!("FAILED: {e}");
		std::process::exit(1);
	}
	println!("OK");
}

#[cfg(windows)]
mod win {
	use super::Fail;
	use std::fs::File;
	use std::io::{Read, Write};
	use std::os::windows::fs::OpenOptionsExt;
	use std::sync::mpsc::{Receiver, RecvTimeoutError};
	use std::time::{Duration, Instant};

	use pulsar_core::input::vigem::{self, ViGEmGamepad};
	use pulsar_core::input::{
		button, ds4_report_fields, xinput_buttons, GamepadKind, GamepadState, ResolvedTarget,
		VirtualGamepad,
	};
	use windows_sys::Win32::Devices::DeviceAndDriverInstallation as cm;
	use windows_sys::Win32::UI::Input::XboxController::*;

	const SEEN: Duration = Duration::from_secs(3);
	const PLUG: Duration = Duration::from_secs(20);
	/// The large and the small motor.
	const RUMBLE: (u8, u8) = (0xC8, 0x64);
	const KINDS: [ResolvedTarget; 2] = [ResolvedTarget::Xbox360, ResolvedTarget::Ds4];

	pub fn run() -> Result<(), Fail> {
		let mut args = std::env::args().skip(1);
		match args.next().as_deref() {
			Some("status") => status().map(|_| ()),
			Some("check") => check(),
			Some("cycles") => cycles(args.next().and_then(|n| n.parse().ok()).unwrap_or(50)),
			Some("crash") => crash(),
			Some("crash-child") => crash_child(),
			_ => Err("usage: vigem_check status | check | cycles [n] | crash".into()),
		}
	}

	/// How many pads there are now.
	fn status() -> Result<usize, Fail> {
		let pads = vigem::pads_connected();
		println!("drivers that run: {:?}, pads plugged in: {pads}", vigem::buses());
		if !vigem::bus_answers() {
			return Err("no ViGEmBus driver answers".into());
		}
		Ok(pads)
	}

	fn wait<T>(limit: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
		let deadline = Instant::now() + limit;
		loop {
			if let Some(v) = f() {
				return Some(v);
			}
			if Instant::now() >= deadline {
				return None;
			}
			std::thread::sleep(Duration::from_millis(20));
		}
	}

	fn plug_in(target: ResolvedTarget) -> Result<ViGEmGamepad, Fail> {
		ViGEmGamepad::new_target(GamepadKind::Standard, target)
	}

	fn left_over(before: usize) -> Result<(), Fail> {
		match wait(Duration::from_secs(10), || (vigem::pads_connected() <= before).then_some(())) {
			Some(()) => status().map(|_| ()),
			None => Err(format!("{} pads, {before} before", vigem::pads_connected()).into()),
		}
	}

	/// Every input the engine can send, one at a time.
	fn inputs() -> Vec<(&'static str, GamepadState)> {
		let mut v: Vec<(&str, GamepadState)> = [
			("A / cross", button::A),
			("B / circle", button::B),
			("X / square", button::X),
			("Y / triangle", button::Y),
			("LB / L1", button::LB),
			("RB / R1", button::RB),
			("back / share", button::BACK),
			("start / options", button::START),
			("L3", button::L3),
			("R3", button::R3),
			("d-pad up", button::DPAD_UP),
			("d-pad down", button::DPAD_DOWN),
			("d-pad left", button::DPAD_LEFT),
			("d-pad right", button::DPAD_RIGHT),
		]
		.into_iter()
		.map(|(n, buttons)| (n, GamepadState { buttons, ..Default::default() }))
		.collect();
		let d = GamepadState::default;
		v.extend([
			("left stick right", GamepadState { left_x: 32767, ..d() }),
			("left stick up", GamepadState { left_y: 32767, ..d() }),
			("right stick left", GamepadState { right_x: -32768, ..d() }),
			("right stick down", GamepadState { right_y: -32768, ..d() }),
			("left trigger", GamepadState { left_trigger: 200, ..d() }),
			("right trigger", GamepadState { right_trigger: 200, ..d() }),
		]);
		v
	}

	fn check() -> Result<(), Fail> {
		let before = status()?;
		let mut failed = Vec::new();
		for target in KINDS {
			println!("{target:?}");
			let t = Instant::now();
			let mut pad = plug_in(target)?;
			println!("  plugged in after {} ms", t.elapsed().as_millis());
			let rumble = rumble_events(&pad)?;
			match target {
				ResolvedTarget::Xbox360 => check_x360(&mut pad, &rumble, &mut failed)?,
				ResolvedTarget::Ds4 => check_ds4(&mut pad, &rumble, &mut failed)?,
			}
			let t = Instant::now();
			drop(pad);
			println!("  unplugged after {} ms", t.elapsed().as_millis());
			// The reader's blocking call must end with the pad.
			let gone = wait(Duration::from_secs(5), || {
				matches!(rumble.try_recv(), Err(std::sync::mpsc::TryRecvError::Disconnected))
					.then_some(())
			});
			if gone.is_none() {
				failed.push(format!("{target:?}: the rumble reader did not end"));
			}
			left_over(before)?;
		}
		if failed.is_empty() {
			Ok(())
		} else {
			Err(failed.join(", ").into())
		}
	}

	fn rumble_events(pad: &ViGEmGamepad) -> Result<Receiver<(u8, u8)>, Fail> {
		let mut reader = pad.rumble_reader().ok_or("this pad has no rumble reader")?;
		let (tx, rx) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			while let Some(m) = reader.next() {
				if tx.send(m).is_err() {
					break;
				}
			}
		});
		Ok(rx)
	}

	/// The motors arrive as sent (Windows also sends "off" and light changes in between).
	fn rumble_arrives(rx: &Receiver<(u8, u8)>) -> bool {
		let deadline = Instant::now() + SEEN;
		while Instant::now() < deadline {
			match rx.recv_timeout(Duration::from_millis(100)) {
				Ok(RUMBLE) => return true,
				Ok(_) | Err(RecvTimeoutError::Timeout) => {}
				Err(RecvTimeoutError::Disconnected) => return false,
			}
		}
		false
	}

	fn report(failed: &mut Vec<String>, kind: &str, name: &str, ok: bool) {
		println!("  {name}: {}", if ok { "ok" } else { "NOT SEEN" });
		if !ok {
			failed.push(format!("{kind} {name}"));
		}
	}

	fn check_x360(
		pad: &mut ViGEmGamepad,
		rumble: &Receiver<(u8, u8)>,
		failed: &mut Vec<String>,
	) -> Result<(), Fail> {
		let slot = pad.xinput_slot().ok_or("Windows does not show the Xbox 360 pad (XInput)")?;
		println!("  XInput slot {slot}");
		for (name, state) in inputs() {
			pad.apply(&state);
			let ok = wait(SEEN, || {
				let mut s: XINPUT_STATE = unsafe { std::mem::zeroed() };
				if unsafe { XInputGetState(slot, &mut s) } != 0 {
					return None;
				}
				let g = s.Gamepad;
				(g.wButtons == xinput_buttons(&state)
					&& (g.sThumbLX, g.sThumbLY) == (state.left_x, state.left_y)
					&& (g.sThumbRX, g.sThumbRY) == (state.right_x, state.right_y)
					&& (g.bLeftTrigger, g.bRightTrigger)
						== (state.left_trigger, state.right_trigger))
					.then_some(())
			});
			report(failed, "Xbox 360", name, ok.is_some());
		}
		pad.apply(&GamepadState::default());
		// XInput has 16 bits per motor, the pad gets the upper 8.
		let v = XINPUT_VIBRATION {
			wLeftMotorSpeed: (RUMBLE.0 as u16) << 8,
			wRightMotorSpeed: (RUMBLE.1 as u16) << 8,
		};
		let sent = unsafe { XInputSetState(slot, &v) } == 0;
		report(failed, "Xbox 360", "rumble", sent && rumble_arrives(rumble));
		unsafe { XInputSetState(slot, &XINPUT_VIBRATION::default()) };
		Ok(())
	}

	fn check_ds4(
		pad: &mut ViGEmGamepad,
		rumble: &Receiver<(u8, u8)>,
		failed: &mut Vec<String>,
	) -> Result<(), Fail> {
		let paths = wait(PLUG, || Some(ds4_paths()).filter(|p| !p.is_empty()))
			.ok_or("Windows did not show the DualShock 4 as a game controller within 20 s")?;
		let [path] = &paths[..] else {
			return Err("a real DualShock 4 is connected; unplug it, this test could not tell them apart".into());
		};
		println!("  game controller {path}");
		let open = || {
			std::fs::OpenOptions::new().read(true).write(true).share_mode(3).open(path)
		};
		let file: File = wait(Duration::from_secs(5), || open().ok())
			.ok_or_else(|| format!("opening the controller: {:?}", open().err()))?;
		// Reads can wait without end, so they get a thread; it ends when the pad goes.
		let (tx, reports) = std::sync::mpsc::channel::<[u8; 64]>();
		let mut reading = file.try_clone()?;
		std::thread::spawn(move || {
			let mut b = [0u8; 64];
			while reading.read(&mut b).is_ok_and(|n| n >= 10) {
				if tx.send(b).is_err() {
					break;
				}
			}
		});
		let mut all = inputs();
		all.push(("PS", GamepadState { buttons: button::GUIDE, ..Default::default() }));
		for (name, state) in all {
			let (buttons, special, lx, ly, rx, ry) = ds4_report_fields(&state);
			let [b0, b1] = buttons.to_le_bytes();
			// USB report 0x01. The upper bits of byte 7 are a counter.
			let want = [1, lx, ly, rx, ry, b0, b1, special, state.left_trigger, state.right_trigger];
			let deadline = Instant::now() + SEEN;
			let mut ok = false;
			while !ok && Instant::now() < deadline {
				pad.apply(&state);
				while let Ok(mut r) = reports.recv_timeout(Duration::from_millis(20)) {
					r[7] &= 3;
					if r[..10] == want {
						ok = true;
						break;
					}
				}
			}
			report(failed, "DualShock 4", name, ok);
		}
		pad.apply(&GamepadState::default());
		// USB output report 0x05: which parts are valid, then small and large motor.
		let mut out = [0u8; 32];
		out[..6].copy_from_slice(&[0x05, 0x07, 0x04, 0, RUMBLE.1, RUMBLE.0]);
		let sent = (&file).write_all(&out);
		if let Err(e) = &sent {
			println!("  sending the rumble: {e}");
		}
		report(failed, "DualShock 4", "rumble", sent.is_ok() && rumble_arrives(rumble));
		Ok(())
	}

	/// The HID interfaces of every present wired DualShock 4 (first model, which ViGEm shows).
	fn ds4_paths() -> Vec<String> {
		let guid = windows_sys::core::GUID::from_u128(0x4D1E55B2_F16F_11CF_88CB_001111000030);
		let flags = cm::CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
		let mut len = 0u32;
		let buf = unsafe {
			if cm::CM_Get_Device_Interface_List_SizeW(&mut len, &guid, std::ptr::null(), flags) != 0
			{
				return Vec::new();
			}
			let mut buf = vec![0u16; len as usize];
			let p = buf.as_mut_ptr();
			if cm::CM_Get_Device_Interface_ListW(&guid, std::ptr::null(), p, len, flags) != 0 {
				return Vec::new();
			}
			buf
		};
		buf.split(|&c| c == 0)
			.map(String::from_utf16_lossy)
			.filter(|p| p.to_ascii_lowercase().contains("vid_054c&pid_05c4"))
			.collect()
	}

	fn cycles(n: u32) -> Result<(), Fail> {
		let before = status()?;
		for target in KINDS {
			let mut worst = (Duration::ZERO, Duration::ZERO);
			for i in 1..=n {
				let t = Instant::now();
				let mut pad = plug_in(target).map_err(|e| format!("{target:?} cycle {i}: {e}"))?;
				let plug = t.elapsed();
				pad.apply(&GamepadState { buttons: button::A, ..Default::default() });
				std::thread::sleep(Duration::from_millis(300));
				let t = Instant::now();
				drop(pad);
				let unplug = t.elapsed();
				println!(
					"{target:?} {i}/{n}: in {} ms, out {} ms",
					plug.as_millis(),
					unplug.as_millis()
				);
				worst = (worst.0.max(plug), worst.1.max(unplug));
			}
			println!("{target:?} slowest: in {:?}, out {:?}", worst.0, worst.1);
		}
		left_over(before)
	}

	fn crash() -> Result<(), Fail> {
		let before = status()?;
		let r = std::process::Command::new(std::env::current_exe()?).arg("crash-child").status()?;
		println!("the other process ended with {r}");
		if r.code() == Some(1) {
			return Err("the other process could not plug the pads in".into());
		}
		left_over(before)
	}

	fn crash_child() -> Result<(), Fail> {
		let pads = [plug_in(KINDS[0])?, plug_in(KINDS[1])?];
		std::thread::sleep(Duration::from_secs(2));
		status()?;
		println!("dying with {} pads plugged in", pads.len());
		std::process::abort()
	}
}
