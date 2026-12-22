//! Checks the way a virtual DualSense gets plugged into this PC, without any real controller.
//!
//! ```text
//! cargo run -p pulsar-core --example usbip_check -- <command>
//!   status          how a pad would be plugged in, and what is attached now (reads only)
//!   check           plug a pad in, read its buttons back through HID, send it a trigger report,
//!                   play a tone on its sound device, unplug it, look for leftovers
//!   cycles [n=50]   plug in and unplug n times
//!   crash           plug in, then die without unplugging
//!   cleanup         what Pulsar does at start: remove what a dead Pulsar left (elevated)
//! ```
//!
//! Exit code 0 = everything passed. `PULSAR_USBIP_RECEIVE=zero-copy` uses the driver's default
//! receive mode instead of low latency; `PULSAR_DS5_TRACE=1` prints the wire trace.

use std::time::{Duration, Instant};

use pulsar_core::input::ds5::attach;
use pulsar_core::input::ds5::virtual_pad::{VirtualDs5, VirtualDs5Config};

type Fail = Box<dyn std::error::Error>;

fn main() {
	let mut args = std::env::args().skip(1);
	let r = match args.next().as_deref() {
		Some("status") => status().map(|_| ()),
		Some("check") => check(),
		Some("cycles") => cycles(args.next().and_then(|n| n.parse().ok()).unwrap_or(50)),
		Some("crash") => crash(),
		Some("cleanup") => {
			pulsar_core::input::pad_cleanup::startup();
			status().map(|_| ())
		}
		_ => Err("usage: usbip_check status | check | cycles [n] | crash | cleanup".into()),
	};
	if let Err(e) = r {
		eprintln!("FAILED: {e}");
		std::process::exit(1);
	}
	println!("OK");
}

/// How many local imports there are now.
fn status() -> Result<usize, Fail> {
	let method = attach::method(None)?;
	println!("method: {method:?}");
	let list = attach::local_imports(&method)?;
	println!("attached from 127.0.0.1 (vhci port, tcp port): {list:?}");
	Ok(list.len())
}

fn plug_in() -> Result<
	(
		VirtualDs5,
		std::sync::mpsc::Receiver<pulsar_core::input::ds5::virtual_pad::Ds5HostEvent>,
	),
	Fail,
> {
	let t = Instant::now();
	let r = VirtualDs5::start(VirtualDs5Config::default())?;
	println!("plugged in after {} ms", t.elapsed().as_millis());
	Ok(r)
}

fn cycles(n: u32) -> Result<(), Fail> {
	let before = status()?;
	let mut worst = (Duration::ZERO, Duration::ZERO);
	for i in 1..=n {
		let t = Instant::now();
		let (pad, _rx) = VirtualDs5::start(VirtualDs5Config::default())
			.map_err(|e| format!("cycle {i}: {e}"))?;
		let plug = t.elapsed();
		std::thread::sleep(Duration::from_millis(300));
		let t = Instant::now();
		drop(pad);
		let unplug = t.elapsed();
		println!(
			"{i}/{n}: in {} ms, out {} ms",
			plug.as_millis(),
			unplug.as_millis()
		);
		worst = (worst.0.max(plug), worst.1.max(unplug));
	}
	println!("slowest: in {:?}, out {:?}", worst.0, worst.1);
	left_over(before)
}

fn left_over(before: usize) -> Result<(), Fail> {
	let now = status()?;
	if now != before {
		return Err(format!("{now} attached devices, {before} before").into());
	}
	Ok(())
}

fn crash() -> Result<(), Fail> {
	let (pad, _rx) = plug_in()?;
	std::thread::sleep(Duration::from_secs(3));
	status()?;
	println!("dying with the pad on TCP port {} plugged in", pad.port());
	std::process::abort()
}

#[cfg(not(windows))]
fn check() -> Result<(), Fail> {
	let before = status()?;
	let (pad, _rx) = plug_in()?;
	std::thread::sleep(Duration::from_secs(2));
	drop(pad);
	left_over(before)
}

#[cfg(windows)]
fn check() -> Result<(), Fail> {
	use pulsar_core::input::ds5::virtual_pad::{idle_input, Ds5HostEvent};

	let before = status()?;
	if win::hid_path().is_some() {
		return Err(
			"a DualSense is already connected; unplug it, this test could not tell them apart"
				.into(),
		);
	}
	let (pad, rx) = plug_in()?;
	let path = win::wait(Duration::from_secs(20), win::hid_path)
		.ok_or("Windows did not show the pad as a game controller within 20 s")?;
	println!("game controller: {path}");
	let hid = win::Hid::open(&path)?;

	let mut failed = Vec::new();
	// Byte offsets in USB report 0x01: 8 = d-pad + face buttons, 9 = shoulders and sticks.
	for (name, at, value) in [
		("cross", 8, 0x28u8),
		("circle", 8, 0x48),
		("square", 8, 0x18),
		("triangle", 8, 0x88),
		("d-pad up", 8, 0x00),
		("L1", 9, 0x01),
		("R1", 9, 0x02),
		("left stick right", 1, 0xFF),
	] {
		let mut r = idle_input();
		r[at] = value;
		let ok = hid.sees(at, value, || pad.set_input(&r), Duration::from_secs(3));
		println!("  {name}: {}", if ok { "ok" } else { "NOT SEEN" });
		if !ok {
			failed.push(name);
		}
		pad.set_input(&idle_input());
	}

	// Rumble plus a "weapon" adaptive trigger, like a game sends it.
	while rx.try_recv().is_ok() {}
	let mut out = [0u8; 48];
	out[..5].copy_from_slice(&[0x02, 0xFF, 0xF7, 0x40, 0x80]);
	out[11..14].copy_from_slice(&[0x25, 0x04, 0x07]);
	hid.write(&out)?;
	let deadline = Instant::now() + Duration::from_secs(3);
	let mut triggers = false;
	while !triggers && Instant::now() < deadline {
		if let Ok(Ds5HostEvent::Output(s)) = rx.recv_timeout(Duration::from_millis(100)) {
			triggers = s.0[2] == 0x40 && s.0[3] == 0x80 && s.0[10] == 0x25;
		}
	}
	println!(
		"  rumble + trigger report: {}",
		if triggers { "ok" } else { "NOT SEEN" }
	);
	if !triggers {
		failed.push("rumble + trigger report");
	}
	drop(hid);

	match win::wait(Duration::from_secs(20), win::render_endpoint) {
		None => failed.push("sound device"),
		Some((id, name)) => {
			println!("sound device: {name}");
			while rx.try_recv().is_ok() {}
			let channels = std::thread::spawn(move || win::tone(&id, Duration::from_secs(2)))
				.join()
				.map_err(|_| "the tone thread panicked")??;
			let (mut haptics, mut speaker) = (0i32, 0f32);
			while let Ok(e) = rx.recv_timeout(Duration::from_millis(200)) {
				match e {
					Ds5HostEvent::Haptics(f) => {
						for b in f {
							haptics = haptics.max((b as i8 as i32).abs());
						}
					}
					Ds5HostEvent::Speaker(p) => {
						speaker = p.iter().fold(speaker, |m, v| m.max(v.abs()))
					}
					_ => {}
				}
			}
			println!(
				"  tone on {channels} channels: speaker peak {speaker:.3}, haptics peak {haptics}/127"
			);
			if speaker < 0.01 {
				failed.push("speaker");
			}
			if channels >= 4 && haptics < 3 {
				failed.push("haptics");
			}
		}
	}

	let t = Instant::now();
	drop(pad);
	println!("unplugged after {} ms", t.elapsed().as_millis());
	if win::wait(Duration::from_secs(10), || {
		win::hid_path().is_none().then_some(())
	})
	.is_none()
	{
		failed.push("the controller is still there after unplugging");
	}
	left_over(before)?;
	if failed.is_empty() {
		Ok(())
	} else {
		Err(failed.join(", ").into())
	}
}

#[cfg(windows)]
mod win {
	use super::Fail;
	use std::fs::File;
	use std::io::{Read, Write};
	use std::os::windows::fs::OpenOptionsExt;
	use std::time::{Duration, Instant};

	use windows::core::{GUID, PCWSTR};
	use windows::Win32::Media::Audio::*;
	use windows::Win32::System::Com::*;
	use windows_sys::Win32::Devices::DeviceAndDriverInstallation as cm;
	use windows_sys::Win32::System::Registry as reg;

	pub fn wait<T>(limit: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
		let deadline = Instant::now() + limit;
		loop {
			if let Some(v) = f() {
				return Some(v);
			}
			if Instant::now() >= deadline {
				return None;
			}
			std::thread::sleep(Duration::from_millis(100));
		}
	}

	/// The HID interface of a wired DualSense.
	pub fn hid_path() -> Option<String> {
		let guid = windows_sys::core::GUID::from_u128(0x4D1E55B2_F16F_11CF_88CB_001111000030);
		let mut len = 0u32;
		let flags = cm::CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
		let buf = unsafe {
			if cm::CM_Get_Device_Interface_List_SizeW(&mut len, &guid, std::ptr::null(), flags) != 0
			{
				return None;
			}
			let mut buf = vec![0u16; len as usize];
			if cm::CM_Get_Device_Interface_ListW(
				&guid,
				std::ptr::null(),
				buf.as_mut_ptr(),
				len,
				flags,
			) != 0
			{
				return None;
			}
			buf
		};
		buf.split(|&c| c == 0)
			.map(String::from_utf16_lossy)
			.find(|p| p.to_ascii_lowercase().contains("vid_054c&pid_0ce6"))
	}

	pub struct Hid(File);

	impl Hid {
		pub fn open(path: &str) -> Result<Self, Fail> {
			let open = || {
				std::fs::OpenOptions::new()
					.read(true)
					.write(true)
					.share_mode(3)
					.open(path)
			};
			match wait(Duration::from_secs(5), || open().ok()) {
				Some(f) => Ok(Self(f)),
				None => Err(format!("opening the controller: {}", open().unwrap_err()).into()),
			}
		}

		/// Send reports with `send` until one arrives with `value` at `at`. The pad answers
		/// every poll, so a read never waits for long.
		pub fn sees(&self, at: usize, value: u8, send: impl Fn(), limit: Duration) -> bool {
			let deadline = Instant::now() + limit;
			let mut b = [0u8; 64];
			while Instant::now() < deadline {
				send();
				match (&self.0).read(&mut b) {
					Ok(n) if n > at && b[0] == 1 && b[at] == value => return true,
					Ok(_) => {}
					Err(e) => {
						println!("  reading: {e}");
						return false;
					}
				}
			}
			false
		}

		pub fn write(&self, report: &[u8]) -> Result<(), Fail> {
			(&self.0)
				.write_all(report)
				.map_err(|e| format!("sending a report to the controller: {e}").into())
		}
	}

	/// `(endpoint id, device name)` of the pad's active render endpoint.
	pub fn render_endpoint() -> Option<(String, String)> {
		std::thread::spawn(|| unsafe {
			let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
			let en: IMMDeviceEnumerator =
				CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
			let all = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).ok()?;
			for i in 0..all.GetCount().ok()? {
				let id = all.Item(i).ok()?.GetId().ok()?;
				let s = id.to_string().ok()?;
				CoTaskMemFree(Some(id.0 as *const _));
				let name = device_name(&s).unwrap_or_default();
				let l = name.to_lowercase();
				if l.contains("dualsense") || l.contains("wireless controller") {
					return Some((s, name));
				}
			}
			None
		})
		.join()
		.ok()?
	}

	/// The endpoint's device name (`PKEY_DeviceInterface_FriendlyName`).
	fn device_name(id: &str) -> Option<String> {
		let guid = id.rsplit('.').next()?;
		let w = |s: &str| {
			s.encode_utf16()
				.chain(std::iter::once(0))
				.collect::<Vec<u16>>()
		};
		let key = format!(
			r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\{guid}\Properties"
		);
		let mut buf = [0u16; 256];
		let mut len = std::mem::size_of_val(&buf) as u32;
		let ok = unsafe {
			reg::RegGetValueW(
				reg::HKEY_LOCAL_MACHINE,
				w(&key).as_ptr(),
				w("{b3f8fa53-0004-438e-9003-51a46e139bfc},6").as_ptr(),
				reg::RRF_RT_REG_SZ,
				std::ptr::null_mut(),
				buf.as_mut_ptr() as *mut _,
				&mut len,
			) == 0
		};
		let n = buf.iter().position(|&c| c == 0)?;
		ok.then(|| String::from_utf16_lossy(&buf[..n]))
	}

	/// Play a 100 Hz tone on every channel of an endpoint; how many channels it has.
	pub fn tone(id: &str, length: Duration) -> Result<u16, String> {
		let e = |what: &str| {
			let what = what.to_string();
			move |e: windows::core::Error| format!("{what}: {e}")
		};
		let id: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
		unsafe {
			let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
			let en: IMMDeviceEnumerator =
				CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(e("audio"))?;
			let dev = en
				.GetDevice(PCWSTR(id.as_ptr()))
				.map_err(e("the pad's sound device"))?;
			let client: IAudioClient = dev
				.Activate(CLSCTX_ALL, None)
				.map_err(e("opening the pad's sound device"))?;
			let fmt = client.GetMixFormat().map_err(e("mix format"))?;
			let f = *fmt;
			let (channels, rate, bits) = (f.nChannels, f.nSamplesPerSec, f.wBitsPerSample);
			let r = client.Initialize(
				AUDCLNT_SHAREMODE_SHARED,
				0,
				2_000_000,
				0,
				fmt,
				None::<*const GUID>,
			);
			CoTaskMemFree(Some(fmt as *const _));
			r.map_err(e("starting a stream"))?;
			if bits != 32 {
				return Err(format!(
					"a mix format of {bits} bits, expected 32-bit float"
				));
			}
			let size = client.GetBufferSize().map_err(e("buffer size"))?;
			let render: IAudioRenderClient = client.GetService().map_err(e("render service"))?;
			client.Start().map_err(e("start"))?;
			let end = Instant::now() + length;
			let mut n = 0u64;
			while Instant::now() < end {
				let free = size - client.GetCurrentPadding().map_err(e("padding"))?;
				if free > 0 {
					let p = render.GetBuffer(free).map_err(e("buffer"))? as *mut f32;
					for i in 0..free as usize {
						let v =
							(n as f32 * 100.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5;
						n += 1;
						for c in 0..channels as usize {
							p.add(i * channels as usize + c).write(v);
						}
					}
					render.ReleaseBuffer(free, 0).map_err(e("buffer"))?;
				}
				std::thread::sleep(Duration::from_millis(10));
			}
			let _ = client.Stop();
			Ok(channels)
		}
	}
}
