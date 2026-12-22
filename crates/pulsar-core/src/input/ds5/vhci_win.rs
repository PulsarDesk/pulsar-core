//! Windows: plug the USB/IP-exported device into usbip-win2's virtual host controller with
//! the driver's own device interface, without `usbip.exe`.
//!
//! The two usbip-win2 drivers are the whole USB/IP client: the command line tool only sends
//! the control codes below. The driver opens the TCP connection to our server itself, so a
//! plug-in is "connect to 127.0.0.1:<port>, bus id 1-1".
//!
//! **The control codes are stable, the structures are not:** they changed in almost every
//! usbip-win2 release. This module knows exactly one layout, 0.9.8.1 ([`KNOWN_VERSION`]). The
//! driver compares the size field before it does anything, so [`probe`] asks for the device
//! list with our size: accepted means the layout fits, [`ERROR_ABI`] means another version,
//! and then [`super::attach::method`] uses the `usbip.exe` that came with that driver.
//!
//! The device's ACL lets every user open it; no elevation is needed. The handle is closed
//! after each call, because an open one blocks the driver's removal. Every call has a time
//! limit ([`win::call`]), so a stuck driver can never hang a session.
//!
//! The structure layouts are taken from `include/usbip/vhci.h` of usbip-win2 (tag
//! `v.0.9.8.1`), Copyright (c) 2021-2026 Vadym Hrynchyshyn, BSD 2-Clause; the notice is in
//! `LICENSES/usbip-win2.txt`.
//!
//! The layout code is plain byte work and compiled (and tested) on every platform; only
//! `win` talks to the driver.

/// The usbip-win2 release whose structures this module speaks.
pub const KNOWN_VERSION: &str = "0.9.8.1";

/// `GUID_DEVINTERFACE_USBIP_VHCI`, the same in every release so far.
pub const INTERFACE_GUID: u128 = 0xB4030C06_DC5F_4FCC_87EB_E5515A0935C0;

/// `CTL_CODE(FILE_DEVICE_UNKNOWN, function, METHOD_BUFFERED, FILE_READ_DATA | FILE_WRITE_DATA)`.
const fn ctl(function: u32) -> u32 {
	const FILE_DEVICE_UNKNOWN: u32 = 0x22;
	const READ_WRITE_DATA: u32 = 3;
	FILE_DEVICE_UNKNOWN << 16 | READ_WRITE_DATA << 14 | function << 2
}
pub const IOCTL_PLUGOUT: u32 = ctl(0x801);
pub const IOCTL_LIST: u32 = ctl(0x802);
pub const IOCTL_STOP_ATTEMPTS: u32 = ctl(0x805);
/// Plug in without retries of a failed FIRST connect. (After a successful plug-in the driver
/// still re-attaches on a network error, whichever code was used.)
pub const IOCTL_PLUGIN_ONCE: u32 = ctl(0x806);

const BUSID_LEN: usize = 32;
const SERVICE_LEN: usize = 32;
const HOST_LEN: usize = 1025;

/// `struct plugin_hardware`: size, port (out), location hash, bus id, service, host, serial,
/// `wsk_events`.
pub const PLUGIN_LEN: usize = 1124;
/// The part the driver answers: size and port.
pub const PLUGIN_REPLY_LEN: usize = 8;
const PLUGIN_BUSID: usize = 12;
const PLUGIN_SERVICE: usize = 44;
const PLUGIN_HOST: usize = 76;
const PLUGIN_WSK_EVENTS: usize = 1120;

/// `struct plugout_hardware`: size, port.
pub const PLUGOUT_LEN: usize = 8;

/// `struct stop_attach_attempts`: the location fields of a plug-in, then the count (out).
pub const STOP_LEN: usize = 1108;
const STOP_COUNT: usize = 1104;

/// `struct get_imported_devices`: a size field and an array of `imported_device`.
const LIST_HEADER: usize = 4;
pub const ITEM_LEN: usize = 1132;
/// What the size field must say: the header plus ONE item, however many the buffer holds.
pub const LIST_SIZE_FIELD: u32 = (LIST_HEADER + ITEM_LEN) as u32;
const ITEM_BUSID: usize = 8;
const ITEM_SERVICE: usize = 40;
const ITEM_HOST: usize = 72;
const ITEM_VENDOR: usize = 1108;
const ITEM_PRODUCT: usize = 1110;
const ITEM_WSK_EVENTS: usize = 1129;

/// `USBIP_ERROR_ABI`: the size field is not what this driver version expects.
pub const ERROR_ABI: u32 = 0xE100_0005;

/// One device attached to the virtual host controller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
	pub port: u32,
	pub host: String,
	/// The server's TCP port, as text (the driver keeps what the caller passed).
	pub service: String,
	pub busid: String,
	pub vendor: u16,
	pub product: u16,
	/// Attached in the low-latency receive mode.
	pub low_latency: bool,
}

fn put32(b: &mut [u8], at: usize, v: u32) {
	b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn get32(b: &[u8], at: usize) -> u32 {
	u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn get16(b: &[u8], at: usize) -> u16 {
	u16::from_le_bytes([b[at], b[at + 1]])
}

/// A NUL-terminated string field; `false` when `s` (plus its NUL) does not fit.
fn put_str(b: &mut [u8], at: usize, len: usize, s: &str) -> bool {
	if s.len() >= len || s.as_bytes().contains(&0) {
		return false;
	}
	b[at..at + s.len()].copy_from_slice(s.as_bytes());
	true
}

fn get_str(b: &[u8], at: usize, len: usize) -> String {
	let f = &b[at..at + len];
	let n = f.iter().position(|&c| c == 0).unwrap_or(len);
	String::from_utf8_lossy(&f[..n]).into_owned()
}

fn put_location(b: &mut [u8], host: &str, service: &str, busid: &str) -> Option<()> {
	(put_str(b, PLUGIN_BUSID, BUSID_LEN, busid)
		&& put_str(b, PLUGIN_SERVICE, SERVICE_LEN, service)
		&& put_str(b, PLUGIN_HOST, HOST_LEN, host))
	.then_some(())
}

/// The plug-in request. `None` when a string is too long.
pub fn plugin_request(
	host: &str,
	service: &str,
	busid: &str,
	low_latency: bool,
) -> Option<Vec<u8>> {
	let mut b = vec![0u8; PLUGIN_LEN];
	put32(&mut b, 0, PLUGIN_LEN as u32);
	put_location(&mut b, host, service, busid)?;
	b[PLUGIN_WSK_EVENTS] = low_latency as u8;
	Some(b)
}

/// The port in a plug-in reply; ports start at 1.
pub fn plugin_port(reply: &[u8]) -> Option<u32> {
	(reply.len() >= PLUGIN_REPLY_LEN)
		.then(|| get32(reply, 4))
		.filter(|&p| p > 0 && p <= i32::MAX as u32)
}

/// The unplug request. `None` for port 0 and "negative" ports: the driver takes those as
/// "every device", which would unplug devices of other programs.
pub fn plugout_request(port: u32) -> Option<Vec<u8>> {
	if port == 0 || port > i32::MAX as u32 {
		return None;
	}
	let mut b = vec![0u8; PLUGOUT_LEN];
	put32(&mut b, 0, PLUGOUT_LEN as u32);
	put32(&mut b, 4, port);
	Some(b)
}

/// The request that cancels re-attach attempts to one server. `None` when a string is too
/// long or empty (all empty would cancel the attempts of every program).
pub fn stop_request(host: &str, service: &str, busid: &str) -> Option<Vec<u8>> {
	if host.is_empty() || service.is_empty() || busid.is_empty() {
		return None;
	}
	let mut b = vec![0u8; STOP_LEN];
	put32(&mut b, 0, STOP_LEN as u32);
	put_location(&mut b, host, service, busid)?;
	Some(b)
}

/// How many attempts a stop reply says were cancelled.
pub fn stop_count(reply: &[u8]) -> Option<u32> {
	(reply.len() == STOP_LEN).then(|| get32(reply, STOP_COUNT))
}

/// The list request (only the size field is input).
pub fn list_request() -> Vec<u8> {
	LIST_SIZE_FIELD.to_le_bytes().to_vec()
}

/// The buffer length for up to `n` devices.
pub fn list_reply_len(n: usize) -> usize {
	LIST_HEADER + n * ITEM_LEN
}

/// The devices in a list reply; `None` when its length is not a whole number of items.
pub fn parse_list(reply: &[u8]) -> Option<Vec<Imported>> {
	let items = reply.get(LIST_HEADER..)?;
	if !items.len().is_multiple_of(ITEM_LEN) {
		return None;
	}
	Some(
		items
			.chunks_exact(ITEM_LEN)
			.map(|i| Imported {
				port: get32(i, 0),
				busid: get_str(i, ITEM_BUSID, BUSID_LEN),
				service: get_str(i, ITEM_SERVICE, SERVICE_LEN),
				host: get_str(i, ITEM_HOST, HOST_LEN),
				vendor: get16(i, ITEM_VENDOR),
				product: get16(i, ITEM_PRODUCT),
				low_latency: i[ITEM_WSK_EVENTS] != 0,
			})
			.collect(),
	)
}

/// `(vhci port, server tcp port)` of every import from 127.0.0.1, like
/// [`super::attach::parse_port_targets`] for the CLI.
pub fn local_targets(list: &[Imported]) -> Vec<(u32, u16)> {
	list.iter()
		.filter(|d| d.host == "127.0.0.1")
		.filter_map(|d| Some((d.port, d.service.parse().ok()?)))
		.collect()
}

/// What the virtual host controller on this PC is, seen from here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
	/// No usbip-win2 device (not installed, or its driver did not start).
	Missing,
	/// Our layout fits; talk to it at this interface path.
	Ready(String),
	/// A driver answered but refuses our layout: another usbip-win2 version.
	OtherVersion,
	/// The device exists but could not be asked (text for the log).
	Failed(String),
}

/// One answer per interface path, to one verdict: a path that fits wins (two controllers can
/// exist side by side), then "another version", then an error.
pub fn choose(answers: Vec<(String, Result<(), ProbeError>)>) -> Probe {
	let mut verdict = Probe::Missing;
	for (path, a) in answers {
		match a {
			Ok(()) => return Probe::Ready(path),
			Err(ProbeError::Abi) => verdict = Probe::OtherVersion,
			Err(ProbeError::Other(e)) => {
				if verdict == Probe::Missing {
					verdict = Probe::Failed(e);
				}
			}
		}
	}
	verdict
}

/// Why one controller did not take the list request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProbeError {
	Abi,
	Other(String),
}

/// A Win32 error code of the driver that says "these structures are not mine": the size field
/// is wrong, or the buffer length is.
pub fn is_layout_error(code: u32) -> bool {
	const ERROR_INVALID_USER_BUFFER: u32 = 1784; // STATUS_INVALID_BUFFER_SIZE
	code == ERROR_ABI || code == ERROR_INVALID_USER_BUFFER
}

/// Plain words for the driver's own error codes.
pub fn error_text(code: u32) -> Option<&'static str> {
	Some(match code {
		0xE100_0001 => "the driver could not complete the command",
		0xE100_0002 => "incompatible USB/IP protocol version",
		0xE100_0003 => "USB/IP protocol violation",
		0xE100_0004 => "no free port on the virtual USB hub",
		ERROR_ABI => "another usbip-win2 version than this Pulsar knows",
		_ => return None,
	})
}

#[cfg(windows)]
pub use win::{attach, detach, imported, kernel_frame_number, probe, stop_attempts};

#[cfg(windows)]
mod win {
	use std::io;
	use std::time::{Duration, Instant};

	use windows_sys::core::GUID;
	use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
		CM_Get_Device_Interface_ListW, CM_Get_Device_Interface_List_SizeW,
		CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CR_BUFFER_SMALL, CR_SUCCESS,
	};
	use windows_sys::Win32::Foundation::{
		CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
		INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
	};
	use windows_sys::Win32::Storage::FileSystem::{
		CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
	};
	use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
	use windows_sys::Win32::System::IO::{
		CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
	};

	use super::super::usbip::{trace, BUS_ID};
	use super::*;

	const HOST: &str = "127.0.0.1";
	/// Queries answer at once.
	const QUICK: Duration = Duration::from_secs(5);
	/// A plug-in connects to our own loopback server and imports from it.
	const PLUG_IN: Duration = Duration::from_secs(15);
	const PLUG_OUT: Duration = Duration::from_secs(10);
	/// How long a cancelled call may take to come back before its memory is given up.
	const CANCEL: Duration = Duration::from_secs(1);
	/// More devices than the driver has ports (30 + 30).
	const MAX_DEVICES: usize = 256;

	struct Handle(HANDLE);
	impl Drop for Handle {
		fn drop(&mut self) {
			unsafe { CloseHandle(self.0) };
		}
	}

	fn code(e: &io::Error) -> u32 {
		e.raw_os_error().unwrap_or(0) as u32
	}

	fn named(what: &str, e: io::Error) -> io::Error {
		let c = code(&e);
		match error_text(c) {
			Some(t) => io::Error::other(format!("usbip driver, {what}: {t} (0x{c:08X})")),
			None => io::Error::new(e.kind(), format!("usbip driver, {what}: {e}")),
		}
	}

	/// The interface paths of every present usbip-win2 controller.
	fn paths() -> Vec<String> {
		let guid = GUID::from_u128(INTERFACE_GUID);
		// The list can grow between the two calls.
		for _ in 0..4 {
			let mut len = 0u32;
			let flags = CM_GET_DEVICE_INTERFACE_LIST_PRESENT;
			unsafe {
				if CM_Get_Device_Interface_List_SizeW(&mut len, &guid, std::ptr::null(), flags)
					!= CR_SUCCESS
				{
					return Vec::new();
				}
				let mut buf = vec![0u16; len as usize];
				match CM_Get_Device_Interface_ListW(
					&guid,
					std::ptr::null(),
					buf.as_mut_ptr(),
					len,
					flags,
				) {
					CR_SUCCESS => {
						return buf
							.split(|&c| c == 0)
							.filter(|s| !s.is_empty())
							.map(String::from_utf16_lossy)
							.collect()
					}
					CR_BUFFER_SMALL => continue,
					_ => return Vec::new(),
				}
			}
		}
		Vec::new()
	}

	/// What the kernel writes to while a call is pending. It lives on the heap so that it can
	/// be left behind (leaked) when a call does not even come back after its cancellation;
	/// freeing it then would let the driver write into memory that belongs to something else.
	struct Pending {
		ov: OVERLAPPED,
		input: Vec<u8>,
		output: Vec<u8>,
		_event: Handle,
		_file: Handle,
	}

	/// One control call with a time limit; the reply is cut to what the driver wrote.
	fn call(
		path: &str,
		ioctl: u32,
		input: Vec<u8>,
		out_len: usize,
		limit: Duration,
	) -> io::Result<Vec<u8>> {
		let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
		unsafe {
			let file = CreateFileW(
				wide.as_ptr(),
				GENERIC_READ | GENERIC_WRITE,
				FILE_SHARE_READ | FILE_SHARE_WRITE,
				std::ptr::null(),
				OPEN_EXISTING,
				FILE_FLAG_OVERLAPPED,
				std::ptr::null_mut(),
			);
			if file == INVALID_HANDLE_VALUE {
				return Err(io::Error::last_os_error());
			}
			let file = Handle(file);
			let event = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
			if event.is_null() {
				return Err(io::Error::last_os_error());
			}
			let (fh, eh) = (file.0, event);
			let mut p = Box::new(Pending {
				ov: std::mem::zeroed(),
				input,
				output: vec![0u8; out_len],
				_event: Handle(event),
				_file: file,
			});
			p.ov.hEvent = eh;
			let ok = DeviceIoControl(
				fh,
				ioctl,
				p.input.as_ptr() as *const _,
				p.input.len() as u32,
				p.output.as_mut_ptr() as *mut _,
				out_len as u32,
				std::ptr::null_mut(),
				&mut p.ov,
			);
			if ok == 0 {
				let e = GetLastError();
				if e != ERROR_IO_PENDING {
					return Err(io::Error::from_raw_os_error(e as i32));
				}
				if WaitForSingleObject(eh, limit.as_millis() as u32) != WAIT_OBJECT_0 {
					CancelIoEx(fh, &p.ov);
					if WaitForSingleObject(eh, CANCEL.as_millis() as u32) != WAIT_OBJECT_0 {
						std::mem::forget(p);
					}
					return Err(io::Error::new(
						io::ErrorKind::TimedOut,
						format!("no answer within {} s", limit.as_secs()),
					));
				}
			}
			let mut n = 0u32;
			if GetOverlappedResult(fh, &p.ov, &mut n, 0) == 0 {
				return Err(io::Error::last_os_error());
			}
			let mut out = std::mem::take(&mut p.output);
			out.truncate(n as usize);
			Ok(out)
		}
	}

	fn list(path: &str) -> io::Result<Vec<Imported>> {
		const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
		let mut n = 4;
		loop {
			match call(path, IOCTL_LIST, list_request(), list_reply_len(n), QUICK) {
				Ok(r) => {
					return parse_list(&r).ok_or_else(|| {
						io::Error::new(
							io::ErrorKind::InvalidData,
							format!("a device list of {} bytes", r.len()),
						)
					})
				}
				Err(e) if code(&e) == ERROR_INSUFFICIENT_BUFFER && n < MAX_DEVICES => n *= 2,
				Err(e) => return Err(e),
			}
		}
	}

	/// Ask every usbip-win2 controller for its device list and see which one speaks our
	/// layout. Changes nothing.
	pub fn probe() -> Probe {
		choose(
			paths()
				.into_iter()
				.map(|p| {
					let a = match list(&p) {
						Ok(_) => Ok(()),
						Err(e) if is_layout_error(code(&e)) => Err(ProbeError::Abi),
						Err(e) => Err(ProbeError::Other(e.to_string())),
					};
					(p, a)
				})
				.collect(),
		)
	}

	/// The devices attached to the controller at `path`.
	pub fn imported(path: &str) -> io::Result<Vec<Imported>> {
		list(path).map_err(|e| named("listing the devices", e))
	}

	/// Unplug `port`; waits for the driver.
	pub fn detach(path: &str, port: u32) -> io::Result<()> {
		let req = plugout_request(port)
			.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a port number"))?;
		call(path, IOCTL_PLUGOUT, req, 0, PLUG_OUT)
			.map(|_| ())
			.map_err(|e| named("unplugging", e))
	}

	/// Cancel the driver's attempts to re-attach our server on `tcp_port`; how many there were.
	pub fn stop_attempts(path: &str, tcp_port: u16) -> io::Result<u32> {
		let req = stop_request(HOST, &tcp_port.to_string(), BUS_ID)
			.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
		let r = call(path, IOCTL_STOP_ATTEMPTS, req, STOP_LEN, QUICK)
			.map_err(|e| named("cancelling re-attach attempts", e))?;
		Ok(stop_count(&r).unwrap_or(0))
	}

	/// Whether to use the driver's low-latency receive mode. Its default (zero-copy) mode has a
	/// confirmed bluescreen in 0.9.8.1 (upstream issue #209), which low latency avoids by not
	/// running that code. `PULSAR_USBIP_RECEIVE=zero-copy` brings the default back, to compare.
	fn low_latency() -> bool {
		std::env::var("PULSAR_USBIP_RECEIVE").as_deref() != Ok("zero-copy")
	}

	/// Plug our server on 127.0.0.1:`tcp_port` in; the vhci port. The outer error means the
	/// driver is another version and nothing was done.
	pub fn attach(path: &str, tcp_port: u16) -> Result<io::Result<u32>, ProbeError> {
		let service = tcp_port.to_string();
		let low = low_latency();
		let Some(req) = plugin_request(HOST, &service, BUS_ID, low) else {
			return Ok(Err(io::Error::from(io::ErrorKind::InvalidInput)));
		};
		let t = Instant::now();
		let r = call(path, IOCTL_PLUGIN_ONCE, req, PLUGIN_REPLY_LEN, PLUG_IN);
		trace!(
			"usbip driver: plug in 127.0.0.1:{tcp_port} low latency {low} -> {:?} in {} ms",
			r.as_ref().map(|b| plugin_port(b)),
			t.elapsed().as_millis()
		);
		let e = match r {
			Ok(b) => match plugin_port(&b) {
				Some(p) => return Ok(Ok(p)),
				None => io::Error::new(io::ErrorKind::InvalidData, "no port in the answer"),
			},
			Err(e) if is_layout_error(code(&e)) => return Err(ProbeError::Abi),
			Err(e) => e,
		};
		// It may have plugged in all the same (an answer that came too late): leave nothing.
		clean_up(path, tcp_port);
		Ok(Err(named("plugging in", e)))
	}

	fn clean_up(path: &str, tcp_port: u16) {
		if let Ok(l) = list(path) {
			for (port, tcp) in local_targets(&l) {
				if tcp == tcp_port {
					let _ = detach(path, port);
				}
			}
		}
		let _ = stop_attempts(path, tcp_port);
	}

	/// The USB frame number usbip-win2's filter driver reports for its bus: milliseconds since
	/// boot, all 32 bits (`KeQueryInterruptTime() / 10000`).
	pub fn kernel_frame_number() -> u32 {
		let mut t = 0u64;
		unsafe { windows_sys::Win32::System::WindowsProgramming::QueryInterruptTime(&mut t) };
		(t / 10_000) as u32
	}

	#[cfg(test)]
	mod tests {
		use super::*;

		/// Reads only: whatever is installed here, asking never fails badly or hangs.
		#[test]
		fn asking_the_driver_is_harmless() {
			let t = Instant::now();
			let p = probe();
			assert!(t.elapsed() < Duration::from_secs(12), "{p:?}");
			if let Probe::Ready(path) = &p {
				imported(path).unwrap();
			}
			eprintln!("probe: {p:?}");
		}

		#[test]
		fn a_missing_device_is_an_error() {
			assert!(list(r"\\?\ROOT#NO#SUCH#{b4030c06-dc5f-4fcc-87eb-e5515a0935c0}").is_err());
		}

		#[test]
		fn the_frame_number_counts_milliseconds() {
			let a = kernel_frame_number();
			std::thread::sleep(Duration::from_millis(60));
			let d = kernel_frame_number().wrapping_sub(a);
			assert!((40..2000).contains(&d), "{d}");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// `sizeof` / `offsetof` / control codes printed by a C++ program built against
	/// `include/usbip/vhci.h` of tag v.0.9.8.1 (55e1fa7f).
	#[test]
	fn layout_matches_the_headers_of_0_9_8_1() {
		assert_eq!(
			(PLUGIN_LEN, STOP_LEN, PLUGOUT_LEN, ITEM_LEN),
			(1124, 1108, 8, 1132)
		);
		assert_eq!(LIST_SIZE_FIELD, 1136);
		assert_eq!(IOCTL_PLUGIN_ONCE, 0x0022_E018);
		assert_eq!(IOCTL_PLUGOUT, 0x0022_E004);
		assert_eq!(IOCTL_LIST, 0x0022_E008);
		assert_eq!(IOCTL_STOP_ATTEMPTS, 0x0022_E014);
		// Every field ends where the next one starts.
		assert_eq!(PLUGIN_BUSID + BUSID_LEN, PLUGIN_SERVICE);
		assert_eq!(PLUGIN_SERVICE + SERVICE_LEN, PLUGIN_HOST);
		assert_eq!(PLUGIN_HOST + HOST_LEN, 1101); // then 3 bytes of padding (stop) / serial (plug-in)
		assert_eq!(ITEM_BUSID + BUSID_LEN, ITEM_SERVICE);
		assert_eq!(ITEM_SERVICE + SERVICE_LEN, ITEM_HOST);
	}

	#[test]
	fn requests() {
		let b = plugin_request("127.0.0.1", "50123", "1-1", true).unwrap();
		assert_eq!(b.len(), 1124);
		assert_eq!(&b[..12], &[0x64, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
		assert_eq!(&b[12..16], b"1-1\0");
		assert_eq!(&b[44..50], b"50123\0");
		assert_eq!(&b[76..86], b"127.0.0.1\0");
		assert_eq!(b[1120], 1);
		assert_eq!(plugin_request("h", "1", "1-1", false).unwrap()[1120], 0);
		assert!(plugin_request(&"x".repeat(1025), "1", "1-1", true).is_none());
		assert!(plugin_request("h", "1", &"9".repeat(32), true).is_none());

		let s = stop_request("127.0.0.1", "50123", "1-1").unwrap();
		assert_eq!((s.len(), get32(&s, 0)), (1108, 1108));
		assert_eq!(s[4..1101], b[4..1101], "the same location fields");
		assert_eq!(plugout_request(3).unwrap(), [8, 0, 0, 0, 3, 0, 0, 0]);
		assert_eq!(list_request(), 1136u32.to_le_bytes());
	}

	#[test]
	fn requests_that_would_hit_other_programs_are_refused() {
		// Port <= 0 means "every device" to the driver.
		assert!(plugout_request(0).is_none());
		assert!(plugout_request(-1i32 as u32).is_none());
		assert!(plugout_request(-2i32 as u32).is_none());
		// An empty location means "every server".
		assert!(stop_request("", "", "").is_none());
		assert!(stop_request("127.0.0.1", "", "1-1").is_none());
	}

	#[test]
	fn replies() {
		assert_eq!(plugin_port(&[8, 0, 0, 0, 2, 0, 0, 0]), Some(2));
		assert_eq!(plugin_port(&[8, 0, 0, 0, 0, 0, 0, 0]), None);
		assert_eq!(plugin_port(&[8, 0, 0, 0]), None);
		let mut s = vec![0u8; STOP_LEN];
		s[1104] = 5;
		assert_eq!(stop_count(&s), Some(5));
		assert_eq!(stop_count(&s[..8]), None);
	}

	fn item(port: u32, host: &str, service: &str) -> Vec<u8> {
		let mut i = vec![0u8; ITEM_LEN];
		put32(&mut i, 0, port);
		put_str(&mut i, 8, 32, "1-1");
		put_str(&mut i, 40, 32, service);
		put_str(&mut i, 72, 1025, host);
		i[1108..1112].copy_from_slice(&[0x4C, 0x05, 0xE6, 0x0C]);
		i[1129] = 1;
		i
	}

	#[test]
	fn list_replies() {
		assert_eq!(parse_list(&[0; 4]), Some(vec![]));
		assert_eq!(parse_list(&[0; 3]), None);
		assert_eq!(parse_list(&[0; 4 + 1131]), None);
		let mut r = vec![0u8; 4];
		r.extend(item(1, "127.0.0.1", "50123"));
		r.extend(item(2, "10.0.0.5", "3240"));
		r.extend(item(31, "127.0.0.1", "usbip"));
		let l = parse_list(&r).unwrap();
		assert_eq!(l.len(), 3);
		assert_eq!((l[0].vendor, l[0].product), (0x054C, 0x0CE6));
		assert_eq!((l[0].busid.as_str(), l[0].low_latency), ("1-1", true));
		// Another host's device and a service name are not ours.
		assert_eq!(local_targets(&l), vec![(1, 50123)]);
	}

	#[test]
	fn a_field_without_its_nul_is_cut_at_its_end() {
		let mut i = item(1, "h", "1");
		i[8..40].fill(b'9');
		let mut r = vec![0u8; 4];
		r.extend(i);
		assert_eq!(parse_list(&r).unwrap()[0].busid, "9".repeat(32));
	}

	#[test]
	fn version_decision() {
		let p = |s: &str| s.to_string();
		let other = || Err(ProbeError::Other("gone".into()));
		assert_eq!(choose(vec![]), Probe::Missing);
		assert_eq!(choose(vec![(p("a"), Ok(()))]), Probe::Ready(p("a")));
		assert_eq!(
			choose(vec![(p("a"), Err(ProbeError::Abi))]),
			Probe::OtherVersion
		);
		assert_eq!(choose(vec![(p("a"), other())]), Probe::Failed(p("gone")));
		// Two controllers side by side: the one that fits, wherever it is in the list.
		assert_eq!(
			choose(vec![(p("a"), Err(ProbeError::Abi)), (p("b"), Ok(()))]),
			Probe::Ready(p("b"))
		);
		assert_eq!(
			choose(vec![(p("a"), other()), (p("b"), Err(ProbeError::Abi))]),
			Probe::OtherVersion
		);
	}

	#[test]
	fn driver_errors() {
		assert!(is_layout_error(ERROR_ABI) && is_layout_error(1784));
		assert!(!is_layout_error(5) && !is_layout_error(1225));
		assert!(error_text(ERROR_ABI).unwrap().contains("version"));
		assert_eq!(error_text(5), None);
	}
}
