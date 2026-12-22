//! The password auth handshake that opens a session: the client sends its access
//! request and the host returns a verdict (accept / deny / prompt).
//!
//! A non-empty password is proven with PAKE (see [`super::pake`]) and never travels.
//! An empty request (`Auth("")`, "no password yet — ask the host user") stays as is.
//! Hosts still accept a legacy plaintext `Auth(password)` from OLD clients during the
//! transition; new clients never send one (a password for an old host fails with
//! [`ConnError::PeerOutdated`] instead).

use super::pake::{self, Credential};
use super::*;
use crate::connection::Attempt;

/// The host's verdict on an access request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthOutcome {
	/// Host approved — proceed.
	Accepted,
	/// Host rejected the session.
	Denied,
	/// A password is required; prompt the user and call `authenticate` again.
	NeedPassword,
	/// The host has 2FA on: prompt for the authenticator code and [`send_totp`] it
	/// (`true` = the previous code was wrong), then read the verdict again.
	NeedTotp(bool),
}

/// Client: put a password attempt on the wire — `Auth("")` for "no password", a PAKE
/// offer otherwise (PAKE-capable host required). [`Session::recv`] repeats it until the verdict
/// ([`recv_reply`]). The same password again before its verdict is a copy of the running attempt,
/// not a new one: the host would count it as a second guess.
async fn send_attempt(session: &mut Session, password: &str) -> Result<(), ConnError> {
	if password.is_empty() {
		session.pake_client = None;
		session.resend.attempt = None;
		session.resend.until_verdict(vec![PROBE_BYTES.to_vec()]);
		return session.send(PROBE_BYTES).await;
	}
	if session.resend.attempt.as_ref().is_some_and(|a| a.password == password) {
		for m in session.resend.copies() {
			session.send(&m).await?;
		}
		return Ok(());
	}
	if !session.peer_supports_pake().await {
		return Err(ConnError::PeerOutdated);
	}
	let msg = enc(&pake::client_start(session, password));
	session.resend.attempt = Some(Attempt {
		password: password.to_string(),
		since: tokio::time::Instant::now(),
	});
	session.resend.until_verdict(vec![msg.clone()]);
	session.send(&msg).await
}

/// A host that asks for a password this long, and does not reply to the one it was offered (four
/// copies by then), means it: a host may ask without checking when it has no password to check.
const ASKED_AGAIN: std::time::Duration = std::time::Duration::from_secs(6);

/// Client: the host's next message, with the PAKE reply answered here. A verdict ends the
/// repeats of the attempt. `None` = the session closed.
async fn recv_reply(session: &mut Session) -> Result<Option<Option<Msg>>, ConnError> {
	// Since when the host asks for a password although one is offered.
	let mut asked: Option<tokio::time::Instant> = None;
	loop {
		let bytes = match asked {
			None => session.recv().await,
			Some(at) => match tokio::time::timeout_at(at + ASKED_AGAIN, session.recv()).await {
				Ok(b) => b,
				Err(_) => {
					session.pake_client = None;
					session.resend.stop();
					return Ok(Some(Some(Msg::NeedPassword)));
				}
			},
		};
		let Some(bytes) = bytes else {
			return Ok(None);
		};
		match dec(&bytes) {
			Some(Msg::AuthPakeReply(r)) => {
				asked = None;
				pake::client_on_reply(session, r).await?
			}
			m => {
				if matches!(m, Some(Msg::NeedPassword)) {
					// A host replies to a password offer first, and gives up on that only after
					// `CONFIRM_TIMEOUT`.
					let offered = session.pake_client.is_some()
						&& session
							.resend
							.attempt
							.as_ref()
							.is_some_and(|a| a.since.elapsed() < pake::CONFIRM_TIMEOUT);
					if session.resend.is_extra_ask(offered) {
						if offered {
							asked.get_or_insert_with(tokio::time::Instant::now);
						}
						continue;
					}
				}
				if matches!(
					m,
					Some(Msg::Ok | Msg::Denied | Msg::NeedPassword | Msg::NeedTotp(_))
				) {
					session.resend.stop();
				}
				return Ok(Some(m));
			}
		}
	}
}

/// Client: send the access request (with the one-time password, which may be
/// empty) and wait for the host's verdict — the host may pop an Allow/Deny prompt,
/// so this can block until the host user decides. Call right after connecting,
/// before any other request.
pub async fn authenticate(session: &mut Session, password: &str) -> Result<AuthOutcome, ConnError> {
	send_attempt(session, password).await?;
	loop {
		match recv_reply(session).await? {
			Some(m) => match m {
				Some(Msg::Ok) => return Ok(AuthOutcome::Accepted),
				Some(Msg::Denied) => return Ok(AuthOutcome::Denied),
				Some(Msg::NeedPassword) => return Ok(AuthOutcome::NeedPassword),
				Some(Msg::NeedTotp(retry)) => return Ok(AuthOutcome::NeedTotp(retry)),
				_ => continue,
			},
			None => return Ok(AuthOutcome::Denied),
		}
	}
}

/// A client's access attempt as the host received it.
pub enum AuthAttempt {
	/// Plaintext password from an OLD client (`""` = no password, ask the host user).
	Legacy(String),
	/// PAKE offer from a new client (the password itself is not in it).
	Pake(pake::Offer),
}

impl AuthAttempt {
	/// The "I have no password" probe (never counted as a failed attempt).
	pub fn is_empty(&self) -> bool {
		matches!(self, AuthAttempt::Legacy(p) if p.is_empty())
	}

	/// Check the attempt against the host's credentials: `otp` = the live one-time
	/// password, `fixed` = the persistent connect password (empty = not set). For a
	/// PAKE attempt this exchanges the reply/confirmation over `session`.
	///
	/// A [`Credential::OneTime`] result means the client proved THIS `otp` value — the
	/// caller must still consume it atomically (rotate only if it is still current).
	pub async fn verify(self, session: &mut Session, otp: &str, fixed: &str) -> Credential {
		match self {
			AuthAttempt::Legacy(pw) => {
				if pw.is_empty() {
					Credential::None
				} else if !otp.is_empty()
					&& pake::secret_eq(&pake::norm_otp(&pw), &pake::norm_otp(otp))
				{
					Credential::OneTime
				} else if !fixed.is_empty() && pake::secret_eq(&pw, fixed) {
					Credential::Fixed
				} else {
					Credential::None
				}
			}
			AuthAttempt::Pake(offer) => pake::host_verify(session, offer, otp, fixed).await,
		}
	}
}

fn as_attempt(m: Msg) -> Option<AuthAttempt> {
	match m {
		Msg::Auth(pw) => Some(AuthAttempt::Legacy(pw)),
		Msg::AuthPake(o) => Some(AuthAttempt::Pake(o)),
		_ => None,
	}
}

/// Host: read the client's opening access request. `None` if the peer sent something
/// else or hung up.
pub async fn recv_auth(session: &mut Session) -> Option<AuthAttempt> {
	session
		.recv()
		.await
		.as_deref()
		.and_then(dec)
		.and_then(as_attempt)
}

/// Client → host message during the auth handshake (host side).
pub enum ClientAuth {
	/// The client (re)submitted a password attempt — check it with
	/// [`AuthAttempt::verify`].
	Attempt(AuthAttempt),
	/// Keepalive or other non-auth message — ignore, keep waiting.
	Keepalive,
	/// The client went away.
	Gone,
}

/// Host: read the next message while racing the Allow/Deny popup against an
/// incoming password.
pub async fn recv_client_auth(session: &mut Session) -> ClientAuth {
	match session.recv().await.as_deref().and_then(dec) {
		// A client that gives up says goodbye: over the relay the session never ends on its own, so without
		// this the host's Allow / Deny prompt would stay open until its timeout.
		Some(Msg::Bye) => ClientAuth::Gone,
		Some(m) => match as_attempt(m) {
			// A copy of an offer already checked is not another guess.
			Some(AuthAttempt::Pake(o)) if session.resend.is_known_offer(&o) => {
				ClientAuth::Keepalive
			}
			Some(a) => ClientAuth::Attempt(a),
			None => ClientAuth::Keepalive,
		},
		None => ClientAuth::Gone,
	}
}

/// Host → client reply during the auth handshake (client side).
pub enum HostAuth {
	Ok,
	Denied,
	NeedPassword,
	/// The host wants the 2FA code (`true` = the previous one was wrong).
	NeedTotp(bool),
	Gone,
	Other,
}

/// Client: read the host's next auth reply (used to race a host approval against
/// the user typing a password). PAKE replies are answered internally.
pub async fn recv_host_auth(session: &mut Session) -> HostAuth {
	match recv_reply(session).await {
		Ok(Some(m)) => match m {
			Some(Msg::Ok) => HostAuth::Ok,
			Some(Msg::Denied) => HostAuth::Denied,
			Some(Msg::NeedPassword) => HostAuth::NeedPassword,
			Some(Msg::NeedTotp(retry)) => HostAuth::NeedTotp(retry),
			_ => HostAuth::Other,
		},
		Ok(None) | Err(_) => HostAuth::Gone,
	}
}

/// Client: send (or resubmit) the access password over an already-open session.
/// Fails with [`ConnError::PeerOutdated`] for a non-empty password to an old host.
pub async fn send_auth(session: &mut Session, password: &str) -> Result<(), ConnError> {
	send_attempt(session, password).await
}

/// Client: answer the host's 2FA challenge with the authenticator code.
pub async fn send_totp(session: &mut Session, code: &str) -> Result<(), ConnError> {
	session.send(&enc(&Msg::Totp(code.trim().to_string()))).await
}

/// Host: ask the client for its 2FA (TOTP) code — after the first factor passed. `retry` =
/// the previous code was wrong (the client shows that).
pub async fn need_totp(session: &mut Session, retry: bool) -> Result<(), ConnError> {
	session.send(&enc(&Msg::NeedTotp(retry))).await
}

/// What the host read while waiting for the 2FA code.
pub enum TotpReply {
	/// The code the user typed.
	Code(String),
	/// The client repeated its access probe (a lost `NeedTotp`, or it is still waiting):
	/// ask again.
	Probe,
	/// Keepalive / anything else: keep waiting.
	Other,
	/// The client went away.
	Gone,
}

/// Host: read the client's next message while waiting for its 2FA code.
pub async fn recv_totp(session: &mut Session) -> TotpReply {
	match session.recv().await.as_deref().map(dec) {
		Some(Some(Msg::Totp(code))) => TotpReply::Code(code),
		Some(Some(Msg::Auth(_) | Msg::AuthPake(_))) => TotpReply::Probe,
		Some(_) => TotpReply::Other,
		None => TotpReply::Gone,
	}
}

/// Host: tell the client a password is required (it will prompt and retry).
pub async fn need_password(session: &mut Session) -> Result<(), ConnError> {
	session.send(&enc(&Msg::NeedPassword)).await
}

/// Host: accept the connection (after approving the request).
pub async fn accept(session: &mut Session) -> Result<(), ConnError> {
	session.send(&enc(&Msg::Ok)).await
}

/// Host: reject the connection.
pub async fn reject(session: &mut Session) -> Result<(), ConnError> {
	session.send(&enc(&Msg::Denied)).await
}
