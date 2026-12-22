//! Host-side serve loop: drives requests on an incoming session (auth already
//! done) — game list, launch, stream start, input injection — and the optional
//! bidirectional side channels (clipboard / chat / file / audio / reverse).

use super::*;

/// Host-side handlers for the bidirectional side channels, plus an optional
/// outbound queue the host drains to push messages *to* the client (chat replies,
/// clipboard). Defaults are no-ops so [`serve`] stays a thin wrapper.
pub struct DataHandlers {
	pub outbound: Option<mpsc::Receiver<DataMsg>>,
	pub on_clipboard: Box<dyn FnMut(String) + Send>,
	pub on_chat: Box<dyn FnMut(String) + Send>,
	pub on_file: Box<dyn FnMut(DataMsg) + Send>,
	pub on_audio: Box<dyn FnMut(DataMsg) + Send>,
	/// Client asked to reverse direction; arg is the requester's connect id.
	pub on_reverse: Box<dyn FnMut(String) + Send>,
	/// What this host can actually stream (validated codec + encoder caps, best-first)
	/// — the `QueryStreamCaps` reply. Default claims only H.264 / software.
	pub stream_caps: Box<dyn Fn() -> StreamCaps + Send>,
	/// The host's visible top-level windows the client may pick as a per-window capture
	/// target (Phase 2b co-op) — the `QueryWindows` reply. Cheap, called on demand.
	/// Default empty (a host with no per-window capture source advertises no windows).
	pub windows: Box<dyn Fn() -> Vec<WindowInfo> + Send>,
	/// Client reported missing RTP video seqs (media-over-session): re-send them from
	/// the retransmit ring. Default no-op (host without a media forwarder).
	pub on_nack: Box<dyn FnMut(Vec<u16>) + Send>,
	/// Client lost the video packets `first..=last` for good and asks for a recovery without
	/// a keyframe ([`DataMsg::MediaRfi`]). `None` (default) → handled as a keyframe request
	/// (`on_nack(vec![0])`, the keyframe sentinel).
	pub on_rfi: Option<Box<dyn FnMut(u16, u16) + Send>>,
	/// The client pushed its identity image (PNG bytes, see [`DataMsg::Avatar`]) so
	/// the host UI can show *who* connected. Default no-op.
	pub on_avatar: Box<dyn FnMut(Vec<u8>) + Send>,
	/// The client pushed its display name (see [`DataMsg::PeerName`]). Default no-op.
	pub on_peer_name: Box<dyn FnMut(String) + Send>,
	/// The client pushed its own relay device ID (see [`DataMsg::PeerId`]) so the host
	/// can show it instead of a bare `ip:port` on a direct connect. Default no-op.
	pub on_peer_id: Box<dyn FnMut(String) + Send>,
	/// The client said whether its pointer may be shown, labelled with its name, on the
	/// host screen (see [`DataMsg::CursorLabel`]). Default no-op.
	pub on_cursor_label: Box<dyn FnMut(bool) + Send>,
	/// File-manager requests from the client (`FsList` / `FsGet`). The handler
	/// replies through `outbound` (`FsEntries`, or the file as
	/// `FileBegin`/`FileChunk`/`FileEnd`). Default no-op — a host without the
	/// file manager just never answers.
	pub on_fs: Box<dyn FnMut(DataMsg) + Send>,
	/// The client's adaptive controller reported what it measures on the path
	/// ([`ClientStats`] JSON in a [`DataMsg::Stats`]). Default no-op; the desktop host logs
	/// it, a host-side controller may act on it (Phase 2.4).
	pub on_stats: Box<dyn FnMut(ClientStats) + Send>,
	/// DualSense passthrough messages from the client (`Ds5Caps`, `Ds5Feature`) for the
	/// host's virtual wired DualSense (`input::ds5`). Default no-op: a host without the
	/// backend never advertises `FEAT_DS5`, so a client never sends them.
	pub on_ds5: Box<dyn FnMut(DataMsg) + Send>,
	/// DualSense audio-rate datagrams from the client (a whole `TAG_DS5` session payload,
	/// tag included: `Ds5Media::Mic`, the pad mic). Default no-op, like `on_ds5`.
	pub on_ds5_media: Box<dyn FnMut(&[u8]) + Send>,
	/// Pairing requests from the client (`PairRequest` / `Unpair`). The handler decides
	/// (it may ask the host user first) and answers `PairResult` through `outbound`. Default
	/// no-op: a host without pairing never answers, the client times out ("unsupported").
	pub on_pair: Box<dyn FnMut(DataMsg) + Send>,
	/// Voice-call signalling from the client ([`DataMsg::Call`]). The handler answers through
	/// `outbound`. Default no-op: a host without calls never answers a ring.
	pub on_call: Box<dyn FnMut(CallSignal) + Send>,
	/// The client left an app out of this session's audio, or put it back
	/// ([`DataMsg::AudioAppMute`]: key, muted). Default no-op: a host that cannot leave apps out
	/// never sends [`DataMsg::AudioApps`], so its clients never ask.
	pub on_audio_app_mute: Box<dyn FnMut(String, bool) + Send>,
	/// The large art of one game (the `GameArt` reply): a `data:` URL small enough for one
	/// datagram (keep the JPEG under ~36 KB), or empty when there is none. Default empty.
	pub game_art: Box<dyn Fn(&str) -> String + Send>,
	/// Host-initiated re-stream injection. When the host detects its OWN display mode changed
	/// mid-session (resolution / refresh rate), a watcher re-sends the last [`StreamReq`] here so
	/// the capture restarts at the new geometry — the ffmpeg (x11grab/gdigrab/avfoundation) and
	/// Wayland paths have no DXGI `ACCESS_LOST` signal like the Windows native path, so without
	/// this they keep capturing the old size and the stream freezes until reconnect. `None`
	/// (default, and on Windows — the native path self-heals in `pulsar-capture`) → inert.
	pub restream: Option<mpsc::Receiver<StreamReq>>,
	/// The session's file transfers ([`crate::transfer`]). When set, everything about files that
	/// comes in goes there, old peers' `FileBegin` / `FileChunk` / `FileEnd` included, and
	/// `on_file` is never called.
	pub transfers: Option<crate::transfer::Transfers>,
}

impl Default for DataHandlers {
	fn default() -> Self {
		Self {
			outbound: None,
			restream: None,
			transfers: None,
			on_clipboard: Box::new(|_| {}),
			on_chat: Box::new(|_| {}),
			on_file: Box::new(|_| {}),
			on_audio: Box::new(|_| {}),
			on_reverse: Box::new(|_| {}),
			stream_caps: Box::new(|| StreamCaps {
				codecs: vec!["h264".to_string()],
				encoders: vec!["software".to_string()],
				features: Vec::new(),
				displays: Vec::new(),
			}),
			windows: Box::new(Vec::new),
			on_nack: Box::new(|_| {}),
			on_rfi: None,
			on_avatar: Box::new(|_| {}),
			on_peer_name: Box::new(|_| {}),
			on_peer_id: Box::new(|_| {}),
			on_cursor_label: Box::new(|_| {}),
			on_fs: Box::new(|_| {}),
			on_stats: Box::new(|_| {}),
			on_ds5: Box::new(|_| {}),
			on_ds5_media: Box::new(|_| {}),
			on_pair: Box::new(|_| {}),
			on_call: Box::new(|_| {}),
			on_audio_app_mute: Box::new(|_, _| {}),
			game_art: Box::new(|_| String::new()),
		}
	}
}

/// The least time between two bandwidth probes on one session.
const PROBE_COOLDOWN: Duration = Duration::from_secs(10);

/// Host: answer a [`DataMsg::ProbeReq`]: the requested packet trains, each spread evenly over
/// `train_ms`, with `adapt::probe::GAP_MS` between trains. Bounded by the `adapt::probe` limits
/// whatever the client asked. Sends are batched per wake (timer granularity is ~1 ms, coarser
/// on Windows): each wake sends what is due by then, so a train's average rate is exact even
/// when its packets leave in small clumps.
async fn send_probe(tx: crate::connection::SessionSender, rates_kbps: Vec<u32>, train_ms: u16) {
	use crate::adapt::probe::{train_packets, Hdr, GAP_MS, MAX_RATE_KBPS, MAX_TRAINS, MAX_TRAIN_MS};
	let train_ms = train_ms.clamp(20, MAX_TRAIN_MS);
	let t0 = std::time::Instant::now();
	for (ti, &rate) in rates_kbps.iter().take(MAX_TRAINS).enumerate() {
		let rate = rate.clamp(100, MAX_RATE_KBPS);
		let count = train_packets(rate, train_ms);
		let start = std::time::Instant::now();
		let mut idx = 0u16;
		while idx < count {
			let due = ((start.elapsed().as_secs_f64() * 1000.0 / train_ms as f64) * count as f64).ceil() as u16;
			let due = due.clamp(idx + 1, count);
			while idx < due {
				let h = Hdr {
					train: ti as u8,
					idx,
					count,
					send_us: t0.elapsed().as_micros() as u32,
					rate_kbps: rate,
				};
				if tx.send(&media::probe_frame(&h)).await.is_err() {
					return;
				}
				idx += 1;
			}
			if idx < count {
				tokio::time::sleep(Duration::from_millis(1)).await;
			}
		}
		tokio::time::sleep(Duration::from_millis(GAP_MS)).await;
	}
}

/// Host: serve requests on an incoming session until the peer goes away.
/// `games` yields the current list; `on_launch` fires with a game id; `on_stream`
/// fires with the client's stream request + the peer's address (where to send
/// video); `on_input` fires with each controller frame (to inject into a virtual
/// pad).
pub async fn serve(
	session: Session,
	games: impl Fn() -> Vec<GameInfo>,
	on_launch: impl FnMut(String),
	on_stream: impl FnMut(StreamReq, SocketAddr),
	on_input: impl FnMut(InputEvent),
) {
	serve_with(
		session,
		games,
		on_launch,
		on_stream,
		on_input,
		DataHandlers::default(),
	)
	.await;
}

/// Like [`serve`], but also drives the bidirectional side channels: inbound
/// clipboard/chat/file/audio go to `data`'s handlers, and anything queued on
/// `data.outbound` is sent to the client. Full-duplex without splitting the
/// session: a `select!` waits on either the next inbound frame or the next
/// outbound message, and only the chosen branch then touches `session`.
pub async fn serve_with(
	mut session: Session,
	games: impl Fn() -> Vec<GameInfo>,
	mut on_launch: impl FnMut(String),
	mut on_stream: impl FnMut(StreamReq, SocketAddr),
	mut on_input: impl FnMut(InputEvent),
	mut data: DataHandlers,
) {
	enum Ev {
		In(Result<Option<Vec<u8>>, tokio::time::error::Elapsed>),
		Out(Option<DataMsg>),
		/// A host-side display-mode watcher asked to restart capture (re-issue this `StreamReq`).
		Restream(Option<StreamReq>),
	}
	let mut last_inbound = tokio::time::Instant::now();
	// The last bandwidth probe this session asked for: one at a time, at most one per
	// PROBE_COOLDOWN (each costs up to a few MB of padding on the client's own path).
	let mut last_probe: Option<tokio::time::Instant> = None;
	// What this session's input holds down on the host, for the client's `InputHeld` snapshots
	// (a lost key-up would otherwise leave the key pressed — `input::held`).
	let mut held = crate::input::held::HostHeld::new();
	loop {
		// A dead client over UDP never closes the channel, so bound the wait: no
		// message (not even a keepalive) within `PEER_TIMEOUT` means it's gone.
		// The budget is anchored to the last INBOUND frame — the outbound branch
		// also completes iterations, and a long outbound stream (e.g. an FsGet
		// download) must not keep a silently-dead client "alive" while the host
		// streams into the void.
		let budget = PEER_TIMEOUT.saturating_sub(last_inbound.elapsed());
		if budget.is_zero() {
			break; // peer silent too long while we were busy sending
		}
		// Wait on the next inbound frame, an outbound side-channel message, OR a host-initiated
		// re-stream from the display-mode watcher — whichever lands first (only the chosen branch
		// then touches `session`). Both side channels are optional, so four select shapes.
		let ev = match (data.outbound.as_mut(), data.restream.as_mut()) {
			(Some(rx), Some(rs)) => tokio::select! {
				r = timeout(budget, session.recv()) => Ev::In(r),
				o = rx.recv() => Ev::Out(o),
				q = rs.recv() => Ev::Restream(q),
			},
			(Some(rx), None) => tokio::select! {
				r = timeout(budget, session.recv()) => Ev::In(r),
				o = rx.recv() => Ev::Out(o),
			},
			(None, Some(rs)) => tokio::select! {
				r = timeout(budget, session.recv()) => Ev::In(r),
				q = rs.recv() => Ev::Restream(q),
			},
			(None, None) => Ev::In(timeout(budget, session.recv()).await),
		};
		let bytes = match ev {
			Ev::In(Ok(Some(b))) => {
				last_inbound = tokio::time::Instant::now();
				b
			}
			Ev::In(Ok(None)) | Ev::In(Err(_)) => break, // closed or peer silent too long
			Ev::Out(Some(msg)) => {
				let _ = session.send(&enc(&Msg::Data(msg))).await;
				continue;
			}
			// Outbound queue dropped: stop selecting on it (avoid a busy loop).
			Ev::Out(None) => {
				data.outbound = None;
				continue;
			}
			// Host display mode changed → restart capture at the new geometry. Re-run on_stream
			// with the peer addr exactly as a client re-request would (reuses the full restart
			// path: kill old ffmpeg/native, re-clamp dims to the new display size, respawn).
			Ev::Restream(Some(req)) => {
				tracing::info!(display_idx = req.display_idx, "host re-streaming after display-mode change");
				if let Some(addr) = session.peer_addr().await {
					on_stream(req, addr);
				}
				continue;
			}
			// Watcher channel dropped (session ending / no watcher): stop selecting on it.
			Ev::Restream(None) => {
				data.restream = None;
				continue;
			}
		};
		// Client → host DualSense media (pad mic): binary, never JSON (`{`).
		if bytes.first() == Some(&crate::service::media::TAG_DS5) {
			(data.on_ds5_media)(&bytes);
			continue;
		}
		if data
			.transfers
			.as_ref()
			.is_some_and(|t| t.on_payload(&bytes))
		{
			continue;
		}
		match dec(&bytes) {
			Some(Msg::Ping) => {
				// Keepalive — refreshes the timeout; reply so the client can time RTT.
				let _ = session.send(&enc(&Msg::Pong)).await;
			}
			Some(Msg::Bye) => break, // client said goodbye — tear down immediately
			// The client is still asking for access on a session we already accepted: our
			// `Ok` was lost (UDP, a lossy link). Say it again. Only the empty probe — a password
			// attempt here would be a fresh PAKE run, never answered on an open session.
			Some(Msg::Auth(pw)) if pw.is_empty() => {
				let _ = session.send(&enc(&Msg::Ok)).await;
			}
			Some(Msg::ListGames) => {
				let _ = session.send(&enc(&Msg::Games(games()))).await;
			}
			Some(Msg::GameArt(id)) => {
				let art = (data.game_art)(&id);
				let _ = session.send(&enc(&Msg::GameArtReply(id, art))).await;
			}
			Some(Msg::QueryStreamCaps) => {
				let _ = session
					.send(&enc(&Msg::StreamCaps((data.stream_caps)())))
					.await;
			}
			Some(Msg::QueryWindows) => {
				let _ = session.send(&enc(&Msg::Windows((data.windows)()))).await;
			}
			Some(Msg::Launch(id)) => {
				on_launch(id);
				let _ = session.send(&enc(&Msg::Ok)).await;
			}
			Some(Msg::StartStream(req)) => {
				tracing::info!(display_idx = req.display_idx, "host received StartStream");
				if let Some(addr) = session.peer_addr().await {
					on_stream(req, addr);
				}
				let _ = session.send(&enc(&Msg::Ok)).await;
			}
			// Input events are high-rate and fire-and-forget (no reply).
			Some(Msg::Input(ev)) => {
				held.observe(&ev, std::time::Instant::now());
				on_input(ev)
			}
			// The client's held keys / buttons: let go of what it no longer holds (its up was lost).
			Some(Msg::InputHeld { keys, buttons }) => {
				let ups = held.stale(&keys, &buttons, std::time::Instant::now());
				if !ups.is_empty() {
					tracing::info!(?ups, "input: released keys / buttons the client no longer holds (lost up)");
				}
				for ev in ups {
					on_input(ev);
				}
			}
			Some(Msg::Data(d)) => match d {
				DataMsg::Clipboard(s) => (data.on_clipboard)(s),
				DataMsg::Chat(s) => (data.on_chat)(s),
				m @ (DataMsg::FileBegin { .. }
				| DataMsg::FileChunk { .. }
				| DataMsg::FileEnd { .. }) => match &data.transfers {
					Some(t) => t.on_legacy(m),
					None => (data.on_file)(m),
				},
				m @ (DataMsg::Audio(_) | DataMsg::AudioEnd) => (data.on_audio)(m),
				// Host→client it's the encode label; client→host it's the controller's JSON
				// feedback (Phase 0). Anything that isn't a JSON object is ignored.
				DataMsg::Stats(s) => {
					if let Some(cs) = ClientStats::parse(&s) {
						if let Some(t) = &data.transfers {
							t.stream_suffers(cs.loss);
						}
						(data.on_stats)(cs);
					}
				}
				DataMsg::DisplayRotation(_) => {} // host→client only; ignore if echoed back
				DataMsg::ReverseRequest(id) => (data.on_reverse)(id),
				DataMsg::MediaNack(seqs) => (data.on_nack)(seqs),
				DataMsg::MediaRfi { first, last } => match data.on_rfi.as_mut() {
					Some(f) => f(first, last),
					None => (data.on_nack)(vec![0]),
				},
				DataMsg::ProbeReq { rates_kbps, train_ms } => {
					if last_probe.is_none_or(|t| t.elapsed() >= PROBE_COOLDOWN) {
						last_probe = Some(tokio::time::Instant::now());
						tokio::spawn(send_probe(session.sender(), rates_kbps, train_ms));
					}
				}
				DataMsg::Avatar(png) => (data.on_avatar)(png),
				DataMsg::PeerName(name) => (data.on_peer_name)(name),
				DataMsg::PeerId(id) => (data.on_peer_id)(id),
				DataMsg::CursorLabel(on) => (data.on_cursor_label)(on),
				m @ (DataMsg::FsList { .. } | DataMsg::FsGet { .. }) => (data.on_fs)(m),
				DataMsg::FsEntries { .. } => {} // host→client only; ignore if echoed back
				// Cursor side-channel + rumble are host→client only; ignore if echoed back.
				DataMsg::CursorPos { .. }
				| DataMsg::CursorShape { .. }
				| DataMsg::CursorHidden
				| DataMsg::PointerLock(_)
				| DataMsg::HostPointer { .. }
				| DataMsg::Displays(_)
				| DataMsg::StreamedDisplay(_)
				| DataMsg::PadUnavailable { .. }
				| DataMsg::HdrMeta { .. }
				| DataMsg::WakeInfo { .. }
				| DataMsg::InputUnavailable { .. } => {}
				DataMsg::Rumble { .. } => {}
				m @ (DataMsg::Ds5Caps { .. } | DataMsg::Ds5Feature { .. }) => (data.on_ds5)(m),
				// host→client only; ignore if echoed back
				DataMsg::Ds5Output { .. } | DataMsg::Ds5Mic { .. } => {}
				m @ (DataMsg::PairRequest { .. } | DataMsg::Unpair) => (data.on_pair)(m),
				DataMsg::PairResult { .. } => {} // host→client only; ignore if echoed back
				DataMsg::Call(c) => (data.on_call)(c),
				DataMsg::AudioAppMute { key, muted } => (data.on_audio_app_mute)(key, muted),
				DataMsg::AudioApps(_) => {} // host→client only; ignore if echoed back
			},
			_ => {}
		}
	}
}
