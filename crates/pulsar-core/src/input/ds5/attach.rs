//! Plug the USB/IP-exported device into the local USB stack.
//!
//! Ported from ZerkSense5 (MIT, florinp93), `Core/Tools.cs` (`Usbip`).
//!
//! - **Windows:** usbip-win2's driver, asked directly ([`super::vhci_win`]) when it is the
//!   version we know; no `usbip.exe` and no elevation needed. Any other version is used
//!   through the `usbip.exe` it was installed with (`%ProgramFiles%\USBip\usbip.exe`, then
//!   `PATH`), because the driver's structures change between releases and that tool matches
//!   its own driver.
//! - **Linux:** by default no CLI at all: [`super::vhci`] writes vhci-hcd's sysfs
//!   `attach`/`detach` files directly (root, or the `pulsar-vhci` group via Pulsar's udev
//!   rule). An explicit `usbip` path still uses the CLI (e.g. a wrapper the admin set up).
//!
//! Every step has a time limit: a stuck driver or tool ends in an error, never in a hang.
//!
//! CLI: `usbip [--tcp-port N] attach -r 127.0.0.1 -b 1-1`, then `usbip detach -p <port>`.
//! `--tcp-port` is omitted for the standard port 3240.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use super::usbip::{trace, BUS_ID};

const STANDARD_PORT: u16 = 3240;
/// How long one `usbip` command may take before it is stopped.
const CLI_LIMIT: Duration = Duration::from_secs(20);

#[cfg(windows)]
const EXE: &str = "usbip.exe";
#[cfg(not(windows))]
const EXE: &str = "usbip";

/// Find the usbip tool: `explicit` if given, else the usbip-win2 install dir
/// (Windows), else `PATH`.
pub fn locate(explicit: Option<&Path>) -> io::Result<PathBuf> {
	if let Some(p) = explicit {
		return if p.is_file() {
			Ok(p.to_path_buf())
		} else {
			Err(missing(&format!("{} does not exist", p.display())))
		};
	}
	#[cfg(windows)]
	if let Some(pf) = std::env::var_os("ProgramFiles") {
		let p = Path::new(&pf).join("USBip").join(EXE);
		if p.is_file() {
			return Ok(p);
		}
	}
	if let Some(path) = std::env::var_os("PATH") {
		for dir in std::env::split_paths(&path) {
			let p = dir.join(EXE);
			if p.is_file() {
				return Ok(p);
			}
		}
	}
	Err(missing(&format!("{EXE} not found")))
}

fn missing(why: &str) -> io::Error {
	#[cfg(windows)]
	let hint = "the virtual USB driver (usbip-win2) is not installed; repair it in Pulsar's settings";
	#[cfg(not(windows))]
	let hint = "install the usbip tools (linux-tools / usbip package) and load vhci-hcd";
	io::Error::new(io::ErrorKind::NotFound, format!("usbip: {why}; {hint}"))
}

fn run(exe: &Path, args: &[String]) -> io::Result<Output> {
	let mut cmd = Command::new(exe);
	cmd.args(args);
	#[cfg(windows)]
	{
		use std::os::windows::process::CommandExt;
		const CREATE_NO_WINDOW: u32 = 0x0800_0000;
		cmd.creation_flags(CREATE_NO_WINDOW);
	}
	output_within(cmd, CLI_LIMIT)
}

/// `Command::output` with a time limit; a command still running then is killed.
fn output_within(mut cmd: Command, limit: Duration) -> io::Result<Output> {
	use std::io::Read;
	fn reader(mut r: impl Read + Send + 'static) -> std::sync::mpsc::Receiver<Vec<u8>> {
		let (tx, rx) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			let mut b = Vec::new();
			let _ = r.read_to_end(&mut b);
			let _ = tx.send(b);
		});
		rx
	}
	let mut child = cmd
		.stdin(Stdio::null())
		.stdout(Stdio::piped())
		.stderr(Stdio::piped())
		.spawn()?;
	let out = child.stdout.take().map(reader);
	let err = child.stderr.take().map(reader);
	let deadline = Instant::now() + limit;
	let status = loop {
		if let Some(s) = child.try_wait()? {
			break s;
		}
		if Instant::now() >= deadline {
			let _ = child.kill();
			let _ = child.wait();
			return Err(io::Error::new(
				io::ErrorKind::TimedOut,
				format!("usbip did not finish within {} s", limit.as_secs()),
			));
		}
		std::thread::sleep(Duration::from_millis(10));
	};
	// The pipes end with the process; a grandchild that kept them open must not hold us.
	let get = |rx: Option<std::sync::mpsc::Receiver<Vec<u8>>>| {
		rx.and_then(|rx| rx.recv_timeout(Duration::from_secs(1)).ok())
			.unwrap_or_default()
	};
	Ok(Output {
		status,
		stdout: get(out),
		stderr: get(err),
	})
}

fn text(o: &Output) -> String {
	let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
	s.push('\n');
	s.push_str(&String::from_utf8_lossy(&o.stderr));
	s
}

/// The first `port <N>` in `usbip attach` output (case-insensitive), as usbip-win2
/// prints "succesfully attached to port 1".
pub fn parse_attach_port(out: &str) -> Option<u32> {
	let lower = out.to_ascii_lowercase();
	let mut rest = lower.as_str();
	while let Some(i) = rest.find("port") {
		let after = &rest[i + 4..];
		let trimmed = after.trim_start();
		if trimmed.len() < after.len() {
			let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
			if let Ok(n) = digits.parse() {
				return Some(n);
			}
		}
		rest = after;
	}
	None
}

/// The vhci port of our import in Linux `usbip port` output: the `Port NN:` block that
/// names `127.0.0.1:<tcp_port>/1-1`.
pub fn parse_port_list(out: &str, tcp_port: u16) -> Option<u32> {
	let needle = format!("127.0.0.1:{tcp_port}/{BUS_ID}");
	let mut current = None;
	for line in out.lines() {
		let t = line.trim_start();
		if let Some(rest) = t.strip_prefix("Port ") {
			current = rest.split(':').next().and_then(|n| n.trim().parse().ok());
		} else if t.contains(&needle) {
			if current.is_some() {
				return current;
			}
		}
	}
	None
}

/// Every `Port NN:` in `usbip port` output (both usbip-win2 and Linux print that).
pub fn parse_imported_ports(out: &str) -> Vec<u32> {
	out.lines()
		.filter_map(|l| l.trim_start().strip_prefix("Port "))
		.filter_map(|rest| rest.split(':').next()?.trim().parse().ok())
		.collect()
}

/// `(vhci port, server tcp port)` of every import from 127.0.0.1 in `usbip port` output
/// (`-> usbip://127.0.0.1:<tcp>/1-1` under its `Port NN:` line). Imports from other hosts
/// are left out.
pub fn parse_port_targets(out: &str) -> Vec<(u32, u16)> {
	let needle = "usbip://127.0.0.1:";
	let mut found = Vec::new();
	let mut current = None;
	for line in out.lines() {
		let t = line.trim_start();
		if let Some(rest) = t.strip_prefix("Port ") {
			current = rest.split(':').next().and_then(|n| n.trim().parse().ok());
		} else if let (Some(port), Some(i)) = (current, t.find(needle)) {
			let tail = &t[i + needle.len()..];
			let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
			if let Ok(tcp) = digits.parse() {
				found.push((port, tcp));
				current = None;
			}
		}
	}
	found
}

/// The raw `usbip port` listing.
pub fn port_listing(exe: &Path) -> io::Result<String> {
	Ok(text(&run(exe, &["port".into()])?))
}

/// The vhci ports currently imported, from `usbip port`.
pub fn imported_ports(exe: &Path) -> io::Result<Vec<u32>> {
	Ok(parse_imported_ports(&port_listing(exe)?))
}

/// `usbip detach -p <port>`; whether it succeeded.
pub fn detach_port(exe: &Path, p: u32) -> bool {
	match run(exe, &["detach".into(), "-p".into(), p.to_string()]) {
		Ok(o) if o.status.success() => {
			trace!("usbip: detached port {p}: {}", text(&o).trim());
			true
		}
		Ok(o) => {
			trace!("usbip detach -p {p} failed: {}", text(&o).trim());
			false
		}
		Err(e) => {
			trace!("usbip detach -p {p}: {e}");
			false
		}
	}
}

fn global_args(tcp_port: u16) -> Vec<String> {
	if tcp_port == STANDARD_PORT {
		vec![]
	} else {
		vec!["--tcp-port".into(), tcp_port.to_string()]
	}
}

/// Cancel usbip-win2's automatic re-attach attempts to our server
/// (`usbip --tcp-port N attach -r 127.0.0.1 -b 1-1 --stop`).
///
/// usbip-win2 re-attaches on ANY network error after a successful attach (the
/// maintainer, issue #175): a server-side socket close starts attempts after 30 s,
/// backing off to 8 min, 20 times (~2 h). Only `attach --stop` or `detach -p` while the
/// device is still plugged prevent them. Linux usbip has no such attempts; there the
/// command fails harmlessly.
pub fn stop_attach_attempts(exe: &Path, tcp_port: u16) {
	if !cfg!(windows) {
		return;
	}
	let mut args = global_args(tcp_port);
	args.extend(["attach", "-r", "127.0.0.1", "-b", BUS_ID, "--stop"].map(String::from));
	match run(exe, &args) {
		Ok(o) => trace!(
			"usbip {} -> {}: {}",
			args.join(" "),
			o.status,
			text(&o).trim()
		),
		Err(e) => trace!("usbip {}: {e}", args.join(" ")),
	}
}

/// How the device gets plugged in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
	/// The `usbip` CLI at this path.
	Cli(PathBuf),
	/// Linux: vhci-hcd's sysfs files, in-process ([`super::vhci`]).
	Sysfs,
	/// Windows: usbip-win2's driver at this device interface path ([`super::vhci_win`]).
	Driver(String),
}

/// Pick the attach method: `explicit` CLI if given; on Linux the sysfs path; on Windows the
/// driver itself when it is the version we know, else the installed `usbip.exe`. The error
/// says what is missing (driver, tool, module or permission).
pub fn method(explicit: Option<&Path>) -> io::Result<Method> {
	if explicit.is_some() {
		return locate(explicit).map(Method::Cli);
	}
	#[cfg(target_os = "linux")]
	return super::vhci::check().map(|()| Method::Sysfs);
	#[cfg(windows)]
	return windows_method(super::vhci_win::probe(), || locate(None));
	#[cfg(not(any(windows, target_os = "linux")))]
	locate(None).map(Method::Cli)
}

/// The Windows decision behind [`method`]: what the driver said, and the installed tool.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_method(
	probe: super::vhci_win::Probe,
	cli: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<Method> {
	use super::vhci_win::{Probe, KNOWN_VERSION};
	match probe {
		Probe::Ready(path) => Ok(Method::Driver(path)),
		// A tool without any driver device cannot attach either, but it says so itself, and
		// this is what every Pulsar before this one did.
		Probe::Missing => cli().map(Method::Cli),
		Probe::OtherVersion => cli().map(Method::Cli).map_err(|_| {
			io::Error::new(
				io::ErrorKind::Unsupported,
				format!(
					"usbip: the installed usbip-win2 driver is another version than \
					 {KNOWN_VERSION}, and its usbip.exe was not found"
				),
			)
		}),
		Probe::Failed(e) => cli()
			.map(Method::Cli)
			.map_err(|_| io::Error::other(format!("usbip: the usbip-win2 driver did not answer: {e}"))),
	}
}

/// Whether this machine can plug a virtual pad in right now (see [`method`]).
pub fn available() -> bool {
	method(None).is_ok()
}

/// A live attach; [`Attachment::detach`] (or drop) unplugs it.
#[derive(Debug)]
pub struct Attachment {
	method: Method,
	tcp_port: u16,
	vhci_port: Option<u32>,
}

impl Attachment {
	/// The vhci port the device was attached to.
	pub fn vhci_port(&self) -> Option<u32> {
		self.vhci_port
	}

	/// How this attachment was made.
	pub fn method(&self) -> &Method {
		&self.method
	}

	/// Unplug the device: ask the driver, `usbip detach -p <port>`, or the sysfs `detach`
	/// write. Returns whether it
	/// succeeded. Safe to call more than once (later calls do nothing).
	pub fn detach(&mut self) -> bool {
		let Some(p) = self.vhci_port.take() else {
			return false;
		};
		unplug(&self.method, p)
	}

	/// See [`stop_attempts`].
	pub fn stop_reattach(&self) {
		stop_attempts(&self.method, self.tcp_port);
	}

	fn do_detach(&mut self) {
		if self.vhci_port.is_some() {
			self.detach();
			self.stop_reattach();
		}
	}
}

impl Drop for Attachment {
	fn drop(&mut self) {
		self.do_detach();
	}
}

/// `(vhci port, server tcp port)` of every device this machine has imported from 127.0.0.1.
/// Empty on Linux, where the kernel does not keep the server's address.
pub fn local_imports(method: &Method) -> io::Result<Vec<(u32, u16)>> {
	match method {
		Method::Cli(exe) => Ok(parse_port_targets(&port_listing(exe)?)),
		Method::Sysfs => Ok(Vec::new()),
		#[cfg(windows)]
		Method::Driver(path) => {
			super::vhci_win::imported(path).map(|l| super::vhci_win::local_targets(&l))
		}
		#[cfg(not(windows))]
		Method::Driver(_) => Err(io::ErrorKind::Unsupported.into()),
	}
}

/// Unplug the device on a vhci port; whether it worked.
pub fn unplug(method: &Method, port: u32) -> bool {
	match method {
		Method::Cli(exe) => detach_port(exe, port),
		Method::Sysfs => sysfs_detach(port),
		#[cfg(windows)]
		Method::Driver(path) => match super::vhci_win::detach(path, port) {
			Ok(()) => {
				trace!("usbip driver: unplugged port {port}");
				true
			}
			Err(e) => {
				trace!("usbip driver: unplug {port}: {e}");
				tracing::warn!(port, "ds5: {e}");
				false
			}
		},
		#[cfg(not(windows))]
		Method::Driver(_) => false,
	}
}

/// Cancel usbip-win2's re-attach attempts to our server on `tcp_port` (why: see
/// [`stop_attach_attempts`]). Nothing to do on Linux.
pub fn stop_attempts(method: &Method, tcp_port: u16) {
	match method {
		Method::Cli(exe) => stop_attach_attempts(exe, tcp_port),
		Method::Sysfs => {}
		#[cfg(windows)]
		Method::Driver(path) => match super::vhci_win::stop_attempts(path, tcp_port) {
			Ok(n) => trace!("usbip driver: cancelled {n} re-attach attempts to port {tcp_port}"),
			Err(e) => tracing::warn!(tcp_port, "ds5: {e}"),
		},
		#[cfg(not(windows))]
		Method::Driver(_) => {}
	}
}

#[cfg(target_os = "linux")]
fn sysfs_detach(port: u32) -> bool {
	match super::vhci::detach(port) {
		Ok(()) => true,
		Err(e) => {
			trace!("vhci: detach {port}: {e}");
			false
		}
	}
}

#[cfg(not(target_os = "linux"))]
fn sysfs_detach(_port: u32) -> bool {
	false
}

/// Plug our server on 127.0.0.1:`tcp_port` in with `method`.
pub fn attach_with(method: &Method, tcp_port: u16) -> io::Result<Attachment> {
	match method {
		Method::Cli(exe) => attach(exe, tcp_port),
		#[cfg(target_os = "linux")]
		Method::Sysfs => Ok(Attachment {
			method: Method::Sysfs,
			tcp_port,
			vhci_port: Some(super::vhci::attach(tcp_port, BUS_ID)?),
		}),
		#[cfg(not(target_os = "linux"))]
		Method::Sysfs => super::vhci::check().map(|()| unreachable!()),
		#[cfg(windows)]
		Method::Driver(path) => match super::vhci_win::attach(path, tcp_port) {
			Ok(port) => Ok(Attachment {
				method: method.clone(),
				tcp_port,
				vhci_port: Some(port?),
			}),
			// The list layout matched but the plug-in one did not: a version between two
			// releases. Its own tool knows it.
			Err(_) => match locate(None) {
				Ok(exe) => attach(&exe, tcp_port),
				Err(_) => Err(io::Error::new(
					io::ErrorKind::Unsupported,
					"usbip: this version of the usbip-win2 driver is not supported",
				)),
			},
		},
		#[cfg(not(windows))]
		Method::Driver(_) => Err(io::ErrorKind::Unsupported.into()),
	}
}

/// After a failed or stopped `usbip attach`: usbip-win2 may have plugged the device in all the
/// same, and it keeps retrying a failed attach for hours.
fn undo_failed_attach(exe: &Path, tcp_port: u16) {
	if !cfg!(windows) {
		return;
	}
	if let Ok(out) = port_listing(exe) {
		for (port, tcp) in parse_port_targets(&out) {
			if tcp == tcp_port {
				detach_port(exe, port);
			}
		}
	}
	stop_attach_attempts(exe, tcp_port);
}

/// Run `usbip attach` against our server on 127.0.0.1:`tcp_port`.
pub fn attach(exe: &Path, tcp_port: u16) -> io::Result<Attachment> {
	let mut args = global_args(tcp_port);
	args.extend(["attach", "-r", "127.0.0.1", "-b", BUS_ID].map(String::from));
	let o = match run(exe, &args) {
		Ok(o) => o,
		Err(e) => {
			undo_failed_attach(exe, tcp_port);
			return Err(e);
		}
	};
	trace!(
		"usbip {} -> {}: {}",
		args.join(" "),
		o.status,
		text(&o).trim()
	);
	let out = text(&o);
	if !o.status.success() {
		undo_failed_attach(exe, tcp_port);
		return Err(io::Error::other(format!(
			"usbip attach failed ({}): {}",
			o.status,
			out.trim()
		)));
	}
	let mut vhci_port = parse_attach_port(&out);
	if vhci_port.is_none() {
		// Linux usbip prints nothing on success; ask `usbip port`.
		if let Ok(o) = run(exe, &["port".into()]) {
			vhci_port = parse_port_list(&text(&o), tcp_port);
		}
	}
	if vhci_port.is_none() {
		tracing::warn!(
			"usbip attach: no port in output, detach will be skipped: {}",
			out.trim()
		);
	}
	Ok(Attachment {
		method: Method::Cli(exe.to_path_buf()),
		tcp_port,
		vhci_port,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn parses_windows_attach_output() {
		assert_eq!(
			parse_attach_port("succesfully attached to port 3\n"),
			Some(3)
		);
		assert_eq!(parse_attach_port("Port 12 attached"), Some(12));
		assert_eq!(parse_attach_port("usbip: error: --tcp-port missing"), None);
	}

	#[test]
	fn parses_linux_port_list() {
		let out = "Imported USB devices\n====================\n\
			Port 00: <Port in Use> at Full Speed(12Mbps)\n\
			       Sony Corp. : unknown product (054c:0ce6)\n\
			       3-1 -> usbip://127.0.0.1:3240/1-1\n\
			Port 01: <Port in Use> at Full Speed(12Mbps)\n\
			       Sony Corp. : unknown product (054c:0ce6)\n\
			       3-2 -> usbip://127.0.0.1:50123/1-1\n";
		assert_eq!(parse_port_list(out, 50123), Some(1));
		assert_eq!(parse_port_list(out, 3240), Some(0));
		assert_eq!(parse_port_list(out, 4000), None);
		assert_eq!(parse_imported_ports(out), vec![0, 1]);
		assert_eq!(parse_port_targets(out), vec![(0, 3240), (1, 50123)]);
	}

	#[test]
	fn parses_windows_port_list() {
		let out = "Imported USB devices
====================
			Port 01: device in use at Full Speed(12Mbps)
			         Sony Corp. : DualSense wireless controller (PS5) (054c:0ce6)
			           -> usbip://127.0.0.1:50123/1-1
			           -> remote bus/dev: 001/001
";
		assert_eq!(parse_imported_ports(out), vec![1]);
		assert_eq!(parse_port_list(out, 50123), Some(1));
		assert_eq!(parse_port_targets(out), vec![(1, 50123)]);
		assert!(
			parse_port_targets("Port 02: in use\n  -> usbip://10.0.0.5:3240/1-1\n").is_empty(),
			"a remote import is not ours"
		);
		assert!(parse_imported_ports(
			"Imported USB devices
====================
"
		)
		.is_empty());
	}

	#[test]
	fn windows_uses_the_driver_only_when_it_is_the_known_version() {
		use super::super::vhci_win::Probe;
		let exe = || Ok(PathBuf::from("usbip.exe"));
		let none = || Err(missing("usbip.exe not found"));
		let cli = Method::Cli(PathBuf::from("usbip.exe"));
		let ready = || Probe::Ready("path".into());
		assert_eq!(
			windows_method(ready(), exe).unwrap(),
			Method::Driver("path".into())
		);
		assert_eq!(
			windows_method(ready(), none).unwrap(),
			Method::Driver("path".into())
		);
		// Another version: the tool that came with it, and a clear error without one.
		assert_eq!(windows_method(Probe::OtherVersion, exe).unwrap(), cli);
		let e = windows_method(Probe::OtherVersion, none).unwrap_err();
		assert!(e.to_string().contains("another version"), "{e}");
		// No driver, or one that does not answer: what is missing.
		assert_eq!(windows_method(Probe::Missing, exe).unwrap(), cli);
		assert_eq!(
			windows_method(Probe::Missing, none).unwrap_err().kind(),
			io::ErrorKind::NotFound
		);
		let e = windows_method(Probe::Failed("access denied".into()), none).unwrap_err();
		assert!(e.to_string().contains("access denied"), "{e}");
	}

	#[test]
	fn a_command_that_hangs_is_stopped() {
		let sleeper = |secs: u32| {
			if cfg!(windows) {
				let mut c = Command::new("ping");
				c.args(["-n", &(secs + 1).to_string(), "127.0.0.1"]);
				c
			} else {
				let mut c = Command::new("sleep");
				c.arg(secs.to_string());
				c
			}
		};
		let t = Instant::now();
		let e = output_within(sleeper(30), Duration::from_millis(300)).unwrap_err();
		assert_eq!(e.kind(), io::ErrorKind::TimedOut);
		assert!(t.elapsed() < Duration::from_secs(10));

		let mut c = Command::new(if cfg!(windows) { "cmd" } else { "sh" });
		c.args([if cfg!(windows) { "/C" } else { "-c" }, "echo port 3"]);
		let o = output_within(c, Duration::from_secs(20)).unwrap();
		assert!(o.status.success());
		assert_eq!(parse_attach_port(&text(&o)), Some(3));
	}

	#[test]
	fn missing_tool_is_a_clear_error() {
		let e = locate(Some(Path::new("Z:/definitely/not/usbip.exe"))).unwrap_err();
		assert_eq!(e.kind(), io::ErrorKind::NotFound);
		assert!(e.to_string().contains("usbip"));
	}
}
