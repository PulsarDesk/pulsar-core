//! Application service protocol that runs **over an established [`Session`]**:
//! a client lists and launches the host's games across the encrypted channel.
//!
//! This is the wire side of "Connect → game mode → fetch the games from the
//! host with the entered ID". The host runs [`serve`] on each incoming session; the client
//! calls [`request_games`] / [`request_launch`] on its session.

use std::net::SocketAddr;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::connection::{ConnError, Session};

mod auth;
mod client;
mod host;
pub mod media;
pub(crate) mod pake;
mod wire;

pub use auth::{
	accept, authenticate, need_password, need_totp, recv_auth, recv_client_auth, recv_host_auth,
	recv_totp, reject, send_auth, send_totp, AuthAttempt, AuthOutcome, ClientAuth, HostAuth,
	TotpReply,
};
pub use client::{
	decode_data, decode_game_art, decode_windows, is_bye, is_pong, pair_exchange, query_stream_caps, query_windows, request_game_art,
	request_games, request_launch, request_stream, run_probe, send_bye, send_bye_via, send_data, send_data_via, send_game_art_request, send_input,
	send_input_held, send_input_held_via, send_input_via, send_keepalive, send_query_windows, PAIR_WAIT,
};
pub use host::{serve, serve_with, DataHandlers};
pub use pake::{norm_otp, Credential};
pub use wire::{
	AudioAppInfo, CallSignal, ClientStats, DataMsg, DisplayInfo, FsEntry, GameInfo, InputEvent, LossRecovery, QualityPref,
	StreamCaps, StreamReq, WindowInfo,
};

/// If a connected peer sends nothing (not even a keepalive) for this long, treat
/// it as gone and tear the session down. Clients send a keepalive every ~2s.
const PEER_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Debug, Serialize, Deserialize)]
enum Msg {
	/// Client → host: the one-time password shown on the host (first message).
	Auth(String),
	/// Host → client: a password is required but none/empty was given — the client
	/// should prompt the user and retry.
	NeedPassword,
	/// Host → client: rejected; the host will not serve this session.
	Denied,
	/// Host → client: the first factor passed and this host has 2FA on — send the 6-digit
	/// authenticator code (`Totp`). `true` = the previous code was wrong.
	NeedTotp(bool),
	/// Client → host: the 2FA (TOTP) code the user typed.
	Totp(String),
	ListGames,
	Games(Vec<GameInfo>),
	Launch(String),
	StartStream(StreamReq),
	/// Client → host control event (sent at the input rate).
	Input(InputEvent),
	/// Client → host, a few times a second: the keys and mouse buttons the client holds down
	/// right now ([`crate::input::held`]). Input events are single datagrams, so a lost key-up
	/// (a Wi-Fi stall, a full queue) left that key pressed on the host until it was pressed
	/// again; the host lets go of what it holds but this list no longer has. Old hosts don't
	/// know the variant and drop it (`dec` → `None`).
	InputHeld { keys: Vec<u32>, buttons: Vec<u8> },
	/// Bidirectional side-channel data (clipboard / chat / file / audio).
	Data(DataMsg),
	/// Client → host liveness keepalive (so the host can detect a dead client over
	/// UDP, which has no connection teardown).
	Ping,
	/// Host → client reply to `Ping`, so the client can measure round-trip time.
	Pong,
	/// Client → host: graceful disconnect — the host should tear down at once
	/// (kill ffmpeg, release held input) instead of waiting out the keepalive timeout.
	Bye,
	Ok,
	/// Client → host: which codecs can this host actually stream (validated encode
	/// caps, best-first)? Lets the client resolve its "auto" codec to what the host
	/// will really send — the client writes its decoder SDP BEFORE the stream starts,
	/// so the two must never disagree.
	QueryStreamCaps,
	/// Host → client reply to `QueryStreamCaps`: validated codec + encoder ids,
	/// preference-ordered. An old host never replies (unknown message) — the client
	/// times out and falls back to H.264.
	StreamCaps(wire::StreamCaps),
	/// Client → host: list the host's visible top-level windows the client can pick as
	/// a per-window capture target (Phase 2b co-op). Cheap, on-demand (the "window"
	/// capture-mode picker queries it). An old host never replies (unknown message) →
	/// the client times out and shows no window picker.
	QueryWindows,
	/// Host → client reply to `QueryWindows`: the host's visible, titled top-level
	/// windows (`hwnd` + `title`; per-OS meaning of `hwnd` in [`wire::WindowInfo`]). A
	/// Wayland host lists one [`wire::WindowInfo::PORTAL_PICK`] entry; empty when the host
	/// has no per-window source or enumeration fails (an old non-Windows host: always).
	Windows(Vec<wire::WindowInfo>),
	/// Client → host: PAKE password attempt (see `pake`) — replaces a non-empty `Auth`
	/// with a PAKE-capable host. The password itself never travels.
	AuthPake(pake::Offer),
	/// Host → client: SPAKE2 replies + host key-confirmation MACs.
	AuthPakeReply(pake::Reply),
	/// Client → host: which slot matched + the client key-confirmation MAC.
	AuthPakeConfirm(pake::Confirm),
	/// Client → host: the large art (key art / launcher background) of one game from the
	/// `Games` list. Asked one game at a time, after the list, because a list with large
	/// pictures does not fit in one datagram. An old host never replies (unknown message).
	GameArt(String),
	/// Host → client reply to `GameArt`: the game id and its art as a `data:` URL (a JPEG
	/// that fits in one datagram); empty when the host has none for that game.
	GameArtReply(String, String),
}

/// A short, human-typable one-time password like `7yf2-qk9p` (no ambiguous chars).
/// Eight chars from a 31-symbol alphabet ≈ 39.6 bits — a six-char code (~29.7 bits)
/// is brute-forceable for a host left online with a static OTP (see the host-side
/// global-failure rotation in `src-tauri/src/auth.rs`).
pub fn gen_password() -> String {
	use rand::RngExt;
	const CS: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
	let mut rng = rand::rng();
	let mut s = String::with_capacity(9);
	for i in 0..8 {
		if i == 4 {
			s.push('-');
		}
		s.push(CS[rng.random_range(0..CS.len())] as char);
	}
	s
}

fn enc(m: &Msg) -> Vec<u8> {
	serde_json::to_vec(m).expect("service messages serialize")
}

/// [`Msg::Ok`] on the wire.
pub(crate) const OK_BYTES: &[u8] = b"\"Ok\"";
/// The empty access probe, `Msg::Auth("")`, on the wire.
pub(crate) const PROBE_BYTES: &[u8] = b"{\"Auth\":\"\"}";

fn dec(b: &[u8]) -> Option<Msg> {
	serde_json::from_slice(b).ok()
}

/// How many inbound messages to read while waiting for a specific reply.
const MAX_WAIT_MSGS: usize = 16;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn fixed_messages_match_their_encoding() {
		assert_eq!(enc(&Msg::Ok), OK_BYTES);
		assert_eq!(enc(&Msg::Auth(String::new())), PROBE_BYTES);
	}
}
