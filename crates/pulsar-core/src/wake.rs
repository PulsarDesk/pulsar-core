//! Waking a sleeping PlayStation host on the LAN: the console's discovery protocol (DDP) `WAKEUP` message, which a
//! PS5 in rest mode answers by powering up when "Enable turning on PS5 from the network" is on. The message carries
//! the Remote Play registration's `user-credential`; a PS5 host sends it to trusted clients as
//! [`DataMsg::WakeInfo`](crate::service::DataMsg::WakeInfo).
//!
//! Format (as Chiaki and every Remote Play client send it): UTF-8 lines, UDP to port 9302 on a PS5 (987 on a PS4).

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

/// The PS5's DDP port.
pub const PS5_DDP_PORT: u16 = 9302;
/// The DDP protocol version a PS5 speaks.
pub const PS5_DDP_VERSION: &str = "00030010";

/// The `WAKEUP` message for `credential` (the decimal value of the Remote Play regist key).
pub fn wakeup_message(credential: u64) -> String {
	format!(
		"WAKEUP * HTTP/1.1\nclient-type:vr\nauth-type:R\nmodel:w\napp-type:r\nuser-credential:{credential}\ndevice-discovery-protocol-version:{PS5_DDP_VERSION}\n"
	)
}

/// The wake credential of a Remote Play regist key (up to 8 hex digits, as the console hands it out).
pub fn credential_from_regist_key(hex: &str) -> Option<u64> {
	let hex = hex.trim().trim_end_matches('\0');
	if hex.is_empty() || hex.len() > 8 {
		return None;
	}
	u64::from_str_radix(hex, 16).ok()
}

/// Sends the `WAKEUP` a few times to `host` (when known) and to the LAN broadcast address: a console in rest mode
/// may have lost its ARP entry on the router, so the broadcast is the one that usually reaches it. Errors of a
/// single send are ignored; `Err` only when no socket could be made.
pub fn send_wakeup(host: Option<IpAddr>, port: u16, credential: u64) -> std::io::Result<()> {
	let socket = UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))?;
	socket.set_broadcast(true)?;
	let msg = wakeup_message(credential);
	let port = if port == 0 { PS5_DDP_PORT } else { port };
	let mut targets = vec![SocketAddr::from((Ipv4Addr::BROADCAST, port))];
	if let Some(ip) = host {
		targets.insert(0, SocketAddr::new(ip, port));
	}
	for _ in 0..3 {
		for t in &targets {
			let _ = socket.send_to(msg.as_bytes(), t);
		}
		std::thread::sleep(std::time::Duration::from_millis(100));
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_wakeup_message_and_credential() {
		let m = wakeup_message(305419896);
		assert!(m.starts_with("WAKEUP * HTTP/1.1\n"));
		assert!(m.contains("\nuser-credential:305419896\n"));
		assert!(m.ends_with("device-discovery-protocol-version:00030010\n"));
		assert_eq!(credential_from_regist_key("12345678"), Some(0x1234_5678));
		assert_eq!(credential_from_regist_key("abc\0\0"), Some(0xabc));
		assert_eq!(credential_from_regist_key("123456789"), None);
		assert_eq!(credential_from_regist_key(""), None);
	}
}
