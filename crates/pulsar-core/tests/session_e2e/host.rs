//! A headless host on the real `pulsar-core` host path (`next_incoming`, auth, `serve_with`,
//! FEC, pacer, NACK ring): synthetic video and audio stand in for capture, and a log stands in
//! for the injector, the clipboard and the received-files folder.
//!
//! The access policy and the media forwarder follow `pulsar-desktop` (`host.rs`,
//! `auth.rs::race_host_auth`, `host/handlers.rs`), which has them outside `pulsar-core`. A
//! change there is NOT caught here.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pulsar_core::adapt::fec_policy::{starts_on_wan, FecPolicy, HostFecControl};
use pulsar_core::adapt::pacer::{self, Class, Pacer};
use pulsar_core::input::held::HeldInput;
use pulsar_core::service::media::{self, AudioFecEncoder, MediaSendStats, RsFecEncoder};
use pulsar_core::service::{
	accept, need_password, recv_client_auth, reject, serve_with, ClientAuth, ClientStats,
	Credential, DataHandlers, DataMsg, InputEvent, StreamCaps, StreamReq,
};
use pulsar_core::transfer::{self, Transfers};
use pulsar_core::{Node, Session, SessionSender, Transport};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::synth::{packet, Tag, AUDIO_PT, CHUNK, VIDEO_PT};

/// What the person at the host does with the Allow / Deny popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Popup {
	Ignore,
	Allow,
	AllowViewOnly,
	Deny,
}

#[derive(Clone)]
pub struct Policy {
	pub password: String,
	/// Unattended access: nobody is asked for anything.
	pub unattended: bool,
	pub popup: Popup,
	/// Takes part in `pulsar_core::transfer`; `None`: a host from before it.
	pub files: Option<transfer::Config>,
	/// The one file an old host answers `FsGet` with (name, content).
	pub old_file: Option<(String, Vec<u8>)>,
}

impl Policy {
	pub fn password(pw: &str) -> Self {
		Self {
			password: pw.into(),
			unattended: false,
			popup: Popup::Ignore,
			files: None,
			old_file: None,
		}
	}
	pub fn files(self, files: transfer::Config) -> Self {
		Self {
			files: Some(files),
			..self
		}
	}
	pub fn unattended() -> Self {
		Self {
			unattended: true,
			..Self::password("")
		}
	}
	pub fn popup(p: Popup) -> Self {
		Self {
			popup: p,
			..Self::password("not-typed")
		}
	}
}

/// A received file: put together by chunk index, like the desktop's `make_on_file`.
#[derive(Clone, Debug, Default)]
pub struct Reassembly {
	pub name: String,
	pub expected: Option<u32>,
	pub chunks: BTreeMap<u32, Vec<u8>>,
}

#[derive(Default)]
pub struct Files {
	open: BTreeMap<u32, Reassembly>,
	/// Complete files, and the names of those that ended with chunks missing.
	pub done: Vec<(String, Vec<u8>)>,
	pub broken: Vec<String>,
}

impl Files {
	pub fn on(&mut self, m: DataMsg) {
		match m {
			DataMsg::FileBegin {
				id, name, chunks, ..
			} => {
				let f = self.open.entry(id).or_default();
				(f.name, f.expected) = (name, Some(chunks));
			}
			DataMsg::FileChunk { id, index, data } => {
				self.open.entry(id).or_default().chunks.insert(index, data);
			}
			DataMsg::FileEnd { id } => {
				let f = self.open.remove(&id).unwrap_or_default();
				if f.expected == Some(f.chunks.len() as u32) {
					self.done
						.push((f.name, f.chunks.into_values().flatten().collect()));
				} else {
					self.broken.push(f.name);
				}
			}
			_ => {}
		}
	}
}

/// What reached the host.
#[derive(Default)]
pub struct HostLog {
	pub injected: Mutex<Vec<InputEvent>>,
	pub clipboard: Mutex<Vec<String>>,
	pub chat: Mutex<Vec<String>>,
	pub files: Mutex<Files>,
	pub requests: Mutex<Vec<StreamReq>>,
	pub stats: Mutex<Vec<ClientStats>>,
	pub accepted: AtomicU32,
	pub rejected: AtomicU32,
	/// Password attempts that failed: what the apps' lockout counts.
	pub wrong_guesses: AtomicU32,
	/// Accepted sessions whose serve loop has returned (host resources released).
	pub ended: AtomicU32,
	pub keyframe_requests: AtomicU32,
	/// Highest parity ratio in use so far (per mille).
	pub max_fec_milli: AtomicU16,
	pub pq_sessions: AtomicU32,
}

pub struct Host {
	pub log: Arc<HostLog>,
	/// The live session's "view only" switch.
	pub view_only: Arc<AtomicBool>,
	/// The newest session's.
	pub transfers: Arc<Mutex<Option<Transfers>>>,
	outbound: Arc<Mutex<Option<mpsc::Sender<DataMsg>>>>,
	task: JoinHandle<()>,
}

impl Drop for Host {
	fn drop(&mut self) {
		self.task.abort();
	}
}

impl Host {
	pub fn start(node: Arc<Node>, policy: Policy) -> Self {
		let log = Arc::new(HostLog::default());
		let view_only = Arc::new(AtomicBool::new(false));
		let outbound = Arc::new(Mutex::new(None));
		let transfers = Arc::new(Mutex::new(None));
		let (l, v, o) = (log.clone(), view_only.clone(), outbound.clone());
		let t = transfers.clone();
		let task = tokio::spawn(async move {
			while let Some(session) = node.next_incoming().await {
				tokio::spawn(run_session(
					session,
					policy.clone(),
					l.clone(),
					v.clone(),
					o.clone(),
					t.clone(),
				));
			}
		});
		Self {
			log,
			view_only,
			transfers,
			outbound,
			task,
		}
	}

	/// Push a message to the connected client (chat reply, clipboard, a file).
	pub async fn push(&self, m: DataMsg) {
		let tx = self
			.outbound
			.lock()
			.unwrap()
			.clone()
			.expect("a session is open");
		tx.send(m).await.expect("the session is open");
	}

	pub fn accepted(&self) -> u32 {
		self.log.accepted.load(Relaxed)
	}
	pub fn ended(&self) -> u32 {
		self.log.ended.load(Relaxed)
	}
	pub fn injected(&self) -> Vec<InputEvent> {
		self.log.injected.lock().unwrap().clone()
	}
}

/// `Some(view_only)` when the session may start.
async fn authorize(session: &mut Session, policy: &Policy, log: &HostLog) -> Option<bool> {
	// The popup opens once the client turned out to have no valid password.
	let mut popup_at: Option<tokio::time::Instant> = None;
	loop {
		let popup = async {
			match popup_at {
				Some(t) if policy.popup != Popup::Ignore => tokio::time::sleep_until(t).await,
				_ => std::future::pending().await,
			}
		};
		tokio::select! {
			m = recv_client_auth(session) => match m {
				ClientAuth::Attempt(_) if policy.unattended => return Some(false),
				ClientAuth::Attempt(a) => {
					let guess = !a.is_empty();
					if a.verify(session, &policy.password, "").await != Credential::None {
						return Some(false);
					}
					if guess {
						log.wrong_guesses.fetch_add(1, Relaxed);
					}
					let _ = need_password(session).await;
					popup_at.get_or_insert(tokio::time::Instant::now() + Duration::from_millis(300));
				}
				ClientAuth::Keepalive => {}
				ClientAuth::Gone => return None,
			},
			_ = popup => return match policy.popup {
				Popup::Allow => Some(false),
				Popup::AllowViewOnly => Some(true),
				_ => None,
			},
		}
	}
}

async fn run_session(
	mut session: Session,
	policy: Policy,
	log: Arc<HostLog>,
	view_only: Arc<AtomicBool>,
	outbound: Arc<Mutex<Option<mpsc::Sender<DataMsg>>>>,
	files: Arc<Mutex<Option<Transfers>>>,
) {
	let Some(vo) = authorize(&mut session, &policy, &log).await else {
		let _ = reject(&mut session).await;
		log.rejected.fetch_add(1, Relaxed);
		return;
	};
	view_only.store(vo, Relaxed);
	let _ = accept(&mut session).await;
	log.accepted.fetch_add(1, Relaxed);
	if session.is_pq().await {
		log.pq_sessions.fetch_add(1, Relaxed);
	}

	let transfers = match policy.files.clone() {
		Some(mut c) => {
			let (vo, allowed) = (view_only.clone(), c.allowed.clone());
			c.allowed = Arc::new(move || !vo.load(Relaxed) && allowed());
			Some(Transfers::start(&session, c).await)
		}
		None => None,
	};
	*files.lock().unwrap() = transfers.clone();

	let (out_tx, out_rx) = mpsc::channel(256);
	let fs_tx = out_tx.clone();
	let share = policy.old_file.clone();
	let on_fs = move |m: DataMsg| {
		let DataMsg::FsGet { path } = m else { return };
		let (tx, share) = (fs_tx.clone(), share.clone());
		tokio::spawn(async move {
			// The desktop's way: a refusal is an empty file that wants one chunk.
			let name = path.rsplit('/').next().unwrap_or_default().to_string();
			let data = share.filter(|f| f.0 == name).map(|f| f.1);
			let size = data.as_ref().map_or(0, Vec::len) as u64;
			let chunks = if data.is_some() {
				size.div_ceil(2048) as u32
			} else {
				1
			};
			let _ = tx
				.send(DataMsg::FileBegin {
					id: 5,
					name,
					size,
					chunks,
				})
				.await;
			for (i, c) in data.unwrap_or_default().chunks(2048).enumerate() {
				let _ = tx
					.send(DataMsg::FileChunk {
						id: 5,
						index: i as u32,
						data: c.to_vec(),
					})
					.await;
				tokio::time::sleep(Duration::from_millis(1)).await;
			}
			let _ = tx.send(DataMsg::FileEnd { id: 5 }).await;
		});
	};
	*outbound.lock().unwrap() = Some(out_tx);
	let (nack_tx, nack_rx) = mpsc::unbounded_channel();
	let shared = Arc::new(Stream::default());
	let relayed = session.live_transport().await == Transport::Relay;
	let wan = starts_on_wan(relayed, session.peer_addr().await.map(|a| a.ip()));
	let mut fec = HostFecControl::new(FecPolicy::new(wan), &shared.sent, Instant::now());
	let start_milli = pulsar_core::adapt::fec_policy::ratio_milli(fec.policy().ratio());
	shared.fec_milli.store(start_milli, Relaxed);
	log.max_fec_milli.fetch_max(start_milli, Relaxed);

	let sender = session.sender();
	let mut media_tasks: Option<[JoinHandle<()>; 2]> = None;
	let mut nack_rx = Some(nack_rx);
	let (l, s) = (log.clone(), shared.clone());
	let on_stream = |req: StreamReq, _| {
		s.kbps.store(req.bitrate_kbps, Relaxed);
		s.fps.store(req.fps.max(1), Relaxed);
		s.size.store(req.height, Relaxed);
		l.requests.lock().unwrap().push(req.clone());
		if let Some(rx) = nack_rx.take() {
			media_tasks = Some([
				tokio::spawn(video(sender.clone(), s.clone(), rx, l.clone())),
				tokio::spawn(audio(sender.clone(), req.audio_fec)),
			]);
		}
	};

	// The input gate: view-only drops every event, and turning it on lets go of what is held.
	let (l, vo) = (log.clone(), view_only.clone());
	let mut held = HeldInput::new();
	let on_input = move |ev: InputEvent| {
		let mut out = l.injected.lock().unwrap();
		if vo.load(Relaxed) {
			out.extend(held.release());
			return;
		}
		held.observe(&ev);
		out.push(ev);
	};

	let (l1, l2, l3, l4) = (log.clone(), log.clone(), log.clone(), log.clone());
	let st = shared.clone();
	let data = DataHandlers {
		transfers,
		outbound: Some(out_rx),
		on_clipboard: Box::new(move |s| l1.clipboard.lock().unwrap().push(s)),
		on_chat: Box::new(move |s| l2.chat.lock().unwrap().push(s)),
		on_file: Box::new(move |m| l3.files.lock().unwrap().on(m)),
		on_fs: Box::new(on_fs),
		on_nack: Box::new(move |seqs| {
			let _ = nack_tx.send(seqs);
		}),
		on_stats: Box::new(move |cs| {
			let step = fec.on_stats(&cs, &st.sent, Instant::now());
			st.fec_milli.store(step.ratio_milli, Relaxed);
			l4.max_fec_milli.fetch_max(step.ratio_milli, Relaxed);
			st.loss_word.store(
				pacer::next_loss_word(st.loss_word.load(Relaxed), step.raw_loss_permille),
				Relaxed,
			);
			l4.stats.lock().unwrap().push(cs);
		}),
		stream_caps: Box::new(|| StreamCaps {
			codecs: vec!["h264".into()],
			encoders: vec!["software".into()],
			features: [
				media::FEAT_MOS,
				media::FEAT_NACK,
				media::FEAT_FEC_RS,
				media::FEAT_PROBE,
				media::FEAT_AUDIO_FEC,
			]
			.map(String::from)
			.to_vec(),
			displays: Vec::new(),
		}),
		..Default::default()
	};
	serve_with(session, Vec::new, |_| {}, on_stream, on_input, data).await;
	for t in media_tasks.into_iter().flatten() {
		t.abort();
	}
	log.ended.fetch_add(1, Relaxed);
}

/// The running stream's knobs, shared by the serve callbacks and the media tasks.
#[derive(Default)]
struct Stream {
	kbps: AtomicU32,
	fps: AtomicU32,
	size: AtomicU32,
	fec_milli: AtomicU16,
	loss_word: AtomicU64,
	sent: MediaSendStats,
}

/// Encoder and forwarder in one: a frame per tick at the requested rate, sent through the FEC
/// encoder and the pacer; NACKs are answered from the ring, seq 0 asks for a keyframe.
async fn video(
	tx: SessionSender,
	st: Arc<Stream>,
	mut nacks: mpsc::UnboundedReceiver<Vec<u16>>,
	log: Arc<HostLog>,
) {
	const RING: usize = 1024;
	const IDLE_FLUSH: Duration = Duration::from_millis(25);
	let t0 = Instant::now();
	let mut pacer = Pacer::new(true, t0);
	let mut fec = RsFecEncoder::new(0.0).with_parity_credit();
	let mut ring: VecDeque<(u16, Vec<u8>)> = VecDeque::with_capacity(RING);
	let mut loss_gen = 0;
	// Not 0: the first packets must not look like the keyframe sentinel of a NACK.
	let (mut seq, mut frame, mut key) = (1000u16, 0u32, true);
	let mut size = st.size.load(Relaxed);
	let mut next = t0;
	let mut last_video: Option<Instant> = None;
	loop {
		let now = Instant::now();
		if last_video.is_some_and(|t| now - t >= IDLE_FLUSH) {
			last_video = None;
			for p in fec.flush_pending() {
				pacer.push(Class::Parity, p, None, now);
			}
		}
		if now >= next {
			let (kbps, fps, h) = (
				st.kbps.load(Relaxed),
				st.fps.load(Relaxed),
				st.size.load(Relaxed),
			);
			let every = Duration::from_secs(1) / fps;
			// An overloaded runner skips frames, it does not burst them.
			next = if now - next > every * 4 {
				now + every
			} else {
				next + every
			};
			if h != size {
				// A new resolution restarts the encoder: a new sequence base and a keyframe.
				(size, key) = (h, true);
				seq = seq.wrapping_add(20_000);
				ring.clear();
			}
			let milli = st.fec_milli.load(Relaxed);
			let ratio = milli as f32 / 1000.0;
			if (ratio - fec.ratio()).abs() > 1e-4 {
				fec.set_ratio(ratio);
			}
			pacer.set_target(kbps, ratio, now);
			let word = st.loss_word.load(Relaxed);
			if pacer::loss_word_gen(word) != loss_gen {
				loss_gen = pacer::loss_word_gen(word);
				pacer.on_loss_window(pacer::loss_word_loss(word));
			}
			let bytes = (kbps as usize * 125 / fps as usize).max(200) * if key { 3 } else { 1 };
			let count = bytes.div_ceil(CHUNK) as u16;
			let ts = (t0.elapsed().as_micros() * 9 / 100) as u32;
			for idx in 0..count {
				let len = (bytes - idx as usize * CHUNK).min(CHUNK);
				let rtp = packet(
					VIDEO_PT,
					seq,
					ts,
					size,
					Tag {
						frame,
						idx,
						count,
						key,
					},
					len,
				);
				if ring.len() == RING {
					ring.pop_front();
				}
				ring.push_back((seq, rtp.clone()));
				pacer.push(
					Class::Video,
					media::frame(media::TAG_VIDEO, &rtp),
					Some(seq),
					now,
				);
				for p in fec.push(seq, &rtp) {
					pacer.push(Class::Parity, p, None, now);
				}
				seq = seq.wrapping_add(1);
			}
			last_video = Some(now);
			(frame, key) = (frame + 1, false);
		}
		while let Some((class, dg)) = pacer.pop(Instant::now()) {
			if tx.send(&dg).await.is_err() {
				continue;
			}
			match class {
				Class::Video => st.sent.add_video(dg.len()),
				Class::Parity => st.sent.add_parity(dg.len()),
				Class::Retransmit => st.sent.add_rtx(dg.len()),
			}
		}
		let wake = [
			Some(next),
			pacer.next_wake(Instant::now()),
			last_video.map(|t| t + IDLE_FLUSH),
		];
		let wake = wake.into_iter().flatten().min().unwrap();
		tokio::select! {
			_ = tokio::time::sleep_until(wake.into()) => {}
			q = nacks.recv() => {
				let Some(seqs) = q else { return };
				if seqs == [0] {
					log.keyframe_requests.fetch_add(1, Relaxed);
					key = true;
					continue;
				}
				let want: HashSet<u16> = seqs.into_iter().take(RING).collect();
				let unsent = pacer.unsent_seqs();
				let now = Instant::now();
				for (s, rtp) in ring.iter().filter(|(s, _)| want.contains(s) && !unsent.contains(s)) {
					pacer.push(Class::Retransmit, media::frame(media::TAG_VIDEO, rtp), Some(*s), now);
				}
			}
		}
	}
}

/// 10 ms audio packets with their parity.
async fn audio(tx: SessionSender, parity: bool) {
	let mut enc = AudioFecEncoder::new();
	let mut tick = tokio::time::interval(Duration::from_millis(10));
	let mut n = 0u32;
	loop {
		tick.tick().await;
		let rtp = packet(
			AUDIO_PT,
			500u16.wrapping_add(n as u16),
			n * 480,
			7,
			Tag {
				frame: n,
				idx: 0,
				count: 1,
				key: true,
			},
			160,
		);
		let _ = tx.send(&media::frame(media::TAG_AUDIO, &rtp)).await;
		if parity {
			for p in enc.push(&rtp) {
				let _ = tx.send(&p).await;
			}
		}
		n += 1;
	}
}
