//! Inside a healthy session: media arrives intact, control messages arrive, view-only holds.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use pulsar_core::input::{EmulationTarget, GamepadKind, GamepadState};
use pulsar_core::service::{DataMsg, InputEvent};
use pulsar_core::NetworkMode;

use crate::client::{Client, Play};
use crate::host::{Files, Host, Policy, Popup};
use crate::world::Rng;
use crate::{secs, start, until, Pair, SOON};

/// The desktop's file chunk (`io_cmds.rs`).
const FILE_CHUNK: usize = 2048;

fn healthy(client: &Client, for_secs: u32) {
	let log = &client.log;
	assert_eq!(log.corrupt(), 0, "{}", log.summary());
	assert!(log.frames() > for_secs * 60 / 2, "{}", log.summary());
	assert!(
		log.audio_ok.load(Relaxed) > for_secs * 100 / 2,
		"{}",
		log.summary()
	);
	// Shown = sent, bar the frames still on their way.
	assert!(
		log.frame_no.load(Relaxed) + 1 - log.frames() <= 3,
		"{}",
		log.summary()
	);
	assert!(log.audio_lost.load(Relaxed) <= 3, "{}", log.summary());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_direct() {
	let p = Pair::new(20, NetworkMode::Auto).await;
	let (_host, client) = p.play(Play::fixed(10_000)).await;
	let relay = p.world.count_both(p.h, crate::End::Relay).bytes;
	secs(5).await;
	healthy(&client, 5);
	assert!(!client.log.on_relay());
	assert!(
		p.direct().bytes > 2_000_000,
		"the media went direct: {:?}",
		p.direct()
	);
	assert!(p.world.count_both(p.h, crate::End::Relay).bytes - relay < 100_000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn media_relayed() {
	let p = Pair::new(21, NetworkMode::RelayOnly).await;
	let (_host, client) = p.play(Play::fixed(10_000)).await;
	secs(5).await;
	healthy(&client, 5);
	assert!(client.log.on_relay());
	assert_eq!(p.direct().sent, 0);
}

fn some_input() -> Vec<InputEvent> {
	let pad = |buttons, left_x| InputEvent::GamepadSlot {
		slot: 1,
		kind: GamepadKind::Ds5,
		target: EmulationTarget::Auto,
		state: GamepadState {
			buttons,
			left_x,
			..Default::default()
		},
	};
	let mut v = vec![
		InputEvent::PointerMotion { x: 0.25, y: 0.75 },
		InputEvent::PointerRelative { dx: -3.5, dy: 1.25 },
		InputEvent::PointerButton {
			button: 0,
			down: true,
		},
		InputEvent::PointerButton {
			button: 0,
			down: false,
		},
		InputEvent::Scroll { dx: 0.0, dy: 0.833 },
		InputEvent::Char('ğ'),
		pad(1, -32768),
		pad(0, 0),
		InputEvent::GamepadDisconnect { slot: 1 },
	];
	for code in 16..50 {
		v.push(InputEvent::Key { code, down: true });
		v.push(InputEvent::Key { code, down: false });
	}
	v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_arrives_once_and_in_order_beside_media() {
	let p = Pair::new(22, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(10_000)).await;
	until("video", SOON, || client.log.frames() > 10).await;
	let sent = some_input();
	for ev in &sent {
		client.input(*ev);
	}
	until("all input", SOON, || host.injected().len() >= sent.len()).await;
	// Long enough for a held-keys snapshot to add a wrong release, if it would.
	secs(1).await;
	assert_eq!(host.injected(), sent);
}

fn blob(len: usize) -> Vec<u8> {
	let mut rng = Rng::new(len as u64);
	(0..len).map(|_| rng.next() as u8).collect()
}

fn file_messages(id: u32, name: &str, data: &[u8]) -> Vec<DataMsg> {
	let chunks = data.len().div_ceil(FILE_CHUNK) as u32;
	let mut v = vec![DataMsg::FileBegin {
		id,
		name: name.into(),
		size: data.len() as u64,
		chunks,
	}];
	v.extend(
		data.chunks(FILE_CHUNK)
			.enumerate()
			.map(|(i, c)| DataMsg::FileChunk {
				id,
				index: i as u32,
				data: c.into(),
			}),
	);
	v.push(DataMsg::FileEnd { id });
	v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipboard_chat_and_files_both_ways() {
	let p = Pair::new(23, NetworkMode::Auto).await;
	p.world.secret("a private note");
	let (host, client) = p.play(Play::fixed(5_000)).await;
	until("video", SOON, || client.log.frames() > 10).await;

	let long = "a private note, çok uzun. ".repeat(1000);
	client.data(DataMsg::Clipboard(long.clone()));
	client.data(DataMsg::Chat("selam".into()));
	host.push(DataMsg::Clipboard("a private note back".into()))
		.await;
	host.push(DataMsg::Chat("hello".into())).await;
	let log = &client.log;
	until("texts at the host", SOON, || {
		*host.log.clipboard.lock().unwrap() == [long.clone()]
			&& *host.log.chat.lock().unwrap() == ["selam"]
	})
	.await;
	until("texts at the client", SOON, || {
		*log.clipboard.lock().unwrap() == ["a private note back"]
			&& *log.chat.lock().unwrap() == ["hello"]
	})
	.await;
	assert_eq!(p.world.leaks(), 0, "side channels are encrypted");

	let (up, down) = (blob(200_001), blob(150_000));
	for m in file_messages(7, "up.bin", &up) {
		client.data(m);
		tokio::time::sleep(Duration::from_millis(2)).await;
	}
	for m in file_messages(9, "down.bin", &down) {
		host.push(m).await;
		tokio::time::sleep(Duration::from_millis(2)).await;
	}
	let whole =
		|f: &Files, name: &str, data: &[u8]| f.done.iter().any(|(n, d)| n == name && d == data);
	until("the upload", SOON, || {
		whole(&host.log.files.lock().unwrap(), "up.bin", &up)
	})
	.await;
	until("the download", SOON, || {
		whole(&log.files.lock().unwrap(), "down.bin", &down)
	})
	.await;
	assert_eq!(log.corrupt(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn view_only_blocks_input_and_nothing_else() {
	let p = Pair::new(24, NetworkMode::Auto).await;
	let host = p.host(Policy::popup(Popup::AllowViewOnly));
	let session = p.connect().await.unwrap();
	let client = watch(session).await;
	until("video", SOON, || client.log.frames() > 30).await;
	for ev in some_input() {
		client.input(ev);
	}
	// The chat message is sent last, so the input was handled when it shows up.
	client.data(DataMsg::Chat("can you hear me".into()));
	until("chat", SOON, || host.log.chat.lock().unwrap().len() == 1).await;
	assert_eq!(host.injected(), []);

	// Control granted: input works. Taken back while a key is down: the key is let go.
	host.view_only.store(false, Relaxed);
	client.input(InputEvent::Key {
		code: 30,
		down: true,
	});
	until("the key", SOON, || host.injected().len() == 1).await;
	host.view_only.store(true, Relaxed);
	client.input(InputEvent::PointerMotion { x: 0.1, y: 0.1 });
	until("the release", SOON, || host.injected().len() == 2).await;
	assert_eq!(
		host.injected(),
		[
			InputEvent::Key {
				code: 30,
				down: true
			},
			InputEvent::Key {
				code: 30,
				down: false
			}
		]
	);
}

/// Wait for the host user's "allow", then stream.
async fn watch(mut session: pulsar_core::Session) -> Client {
	use pulsar_core::service::{recv_host_auth, send_auth, HostAuth};
	send_auth(&mut session, "").await.unwrap();
	loop {
		match recv_host_auth(&mut session).await {
			HostAuth::Ok => return Client::play(session, Play::fixed(5_000)).await,
			HostAuth::NeedPassword | HostAuth::Other => {}
			_ => panic!("not let in"),
		}
	}
}

/// Two clients on one host at once, each with its own stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_clients_at_once() {
	let p = Pair::new(25, NetworkMode::Auto).await;
	let host: Host = p.host(Policy::unattended());
	let (second, _) = p.world.node(NetworkMode::RelayOnly).await;
	let a = start(p.connect().await.unwrap(), Play::fixed(5_000)).await;
	let b = start(second.connect(p.id).await.unwrap(), Play::fixed(5_000)).await;
	secs(4).await;
	healthy(&a, 3);
	healthy(&b, 3);
	a.bye();
	until("the first session ends", SOON, || host.ended() == 1).await;
	let before = b.log.frames();
	until("the second goes on", SOON, || b.log.frames() > before + 60).await;
}
