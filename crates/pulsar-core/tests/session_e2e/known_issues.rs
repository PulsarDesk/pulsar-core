//! Minimal reproductions of known problems. Each test states the behaviour we want, so it fails
//! until the problem is fixed; then drop its `#[ignore]`.

use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use pulsar_core::adapt::{Config, Controller, Sample};
use pulsar_core::service::media;
use pulsar_core::service::{
	authenticate, request_stream, send_keepalive, AuthOutcome, DataMsg, InputEvent,
};
use pulsar_core::{Identity, NetworkMode, VCodec};
use tokio::time::timeout;

use crate::client::{stream_request, Play};
use crate::host::Policy;
use crate::world::{End, Link};
use crate::{secs, until, Pair, SOON};

/// `Node::connect_pinned` sends `Connect` once and waits 3 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "known issue: the rendezvous request is never re-sent"]
async fn one_lost_datagram_must_not_fail_a_connect() {
	let p = Pair::new(60, NetworkMode::Auto).await;
	let _host = p.host(Policy::unattended());
	// Let the first heartbeat pass, so the dropped datagram is the `Connect`.
	secs(1).await;
	p.world.script(p.c, End::Relay, [true]);
	let r = p.connect().await;
	assert!(r.is_ok(), "{:?}", r.err());
}

/// `Node::register` sends `Register` once per step and waits 3 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "known issue: the registration is never re-sent"]
async fn one_lost_datagram_must_not_fail_a_registration() {
	let p = Pair::new(61, NetworkMode::Auto).await;
	let (node, end) = p
		.world
		.unregistered(NetworkMode::Auto, Identity::generate())
		.await;
	p.world.script(end, End::Relay, [true]);
	let r = node.register().await;
	assert!(r.is_ok(), "{:?}", r.err());
}

/// The password exchange has no re-send either: a short outage parks both ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "known issue: a lost password message is never re-sent"]
async fn a_short_outage_must_not_hang_the_password_check() {
	let p = Pair::new(62, NetworkMode::RelayOnly).await;
	let _host = p.host(Policy::password("sezam"));
	let mut s = p.connect().await.unwrap();
	p.impair(Link::cut());
	let (world, h) = (&p.world, p.h);
	let heal = async {
		tokio::time::sleep(Duration::from_millis(300)).await;
		world.set_both(h, End::Relay, Link::default());
	};
	let (r, ()) = tokio::join!(timeout(SOON, authenticate(&mut s, "sezam")), heal);
	assert_eq!(r.expect("a verdict").unwrap(), AuthOutcome::Accepted);
}

/// `StartStream` is one datagram, and the host's `Ok` to it is not awaited.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "known issue: a lost stream request is never re-sent"]
async fn a_lost_stream_request_must_not_leave_a_black_screen() {
	let p = Pair::new(63, NetworkMode::RelayOnly).await;
	let _host = p.host(Policy::unattended());
	let mut s = p.connect().await.unwrap();
	assert_eq!(
		authenticate(&mut s, "").await.unwrap(),
		AuthOutcome::Accepted
	);
	p.impair(Link::cut());
	request_stream(&mut s, &stream_request(5_000, 1280, 720, 60))
		.await
		.unwrap();
	tokio::time::sleep(Duration::from_millis(300)).await;
	p.impair(Link::default());
	let video = timeout(Duration::from_secs(10), async {
		loop {
			let _ = send_keepalive(&mut s).await;
			while let Ok(Some(b)) = timeout(Duration::from_millis(500), s.recv()).await {
				if matches!(media::parse(&b), Some((media::TAG_VIDEO, _))) {
					return;
				}
			}
		}
	});
	assert!(video.await.is_ok(), "no video 10 s after a 300 ms outage");
}

/// Key and button edges are single datagrams; the held-keys snapshot only ever releases.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "known issue: a lost key press is never re-sent"]
async fn key_presses_must_survive_loss() {
	let p = Pair::new(64, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(5_000)).await;
	until("video", SOON, || client.log.frames() > 30).await;
	p.impair(Link::delay_ms(10).loss(0.05));
	for _ in 0..200 {
		for down in [true, false] {
			client.input(InputEvent::Key { code: 30, down });
			tokio::time::sleep(Duration::from_millis(15)).await;
		}
	}
	secs(1).await;
	let presses = host
		.injected()
		.iter()
		.filter(|e| matches!(e, InputEvent::Key { down: true, .. }))
		.count();
	assert_eq!(presses, 200, "key presses that reached the host");
}

/// File chunks are single datagrams with no re-send: one lost chunk fails the transfer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "known issue: a lost file chunk is never re-sent"]
async fn a_file_must_survive_loss() {
	let p = Pair::new(65, NetworkMode::Auto).await;
	let (host, client) = p.play(Play::fixed(5_000)).await;
	until("video", SOON, || client.log.frames() > 30).await;
	p.impair(Link::delay_ms(10).loss(0.02));
	let chunks = 300u32;
	client.data(DataMsg::FileBegin {
		id: 1,
		name: "f".into(),
		size: chunks as u64 * 2048,
		chunks,
	});
	for index in 0..chunks {
		client.data(DataMsg::FileChunk {
			id: 1,
			index,
			data: vec![index as u8; 2048],
		});
		tokio::time::sleep(Duration::from_millis(3)).await;
	}
	// Heal first, so the end marker itself arrives.
	p.impair(Link::default());
	client.data(DataMsg::FileEnd { id: 1 });
	until("the transfer ends", SOON, || {
		let f = host.log.files.lock().unwrap();
		f.done.len() + f.broken.len() > 0
	})
	.await;
	assert_eq!(
		host.log.files.lock().unwrap().done.len(),
		1,
		"complete files"
	);
	assert_eq!(client.log.corrupt.load(Relaxed), 0);
}

/// The bottleneck shrinks: the RTT spikes for a window, then the short queue drains between
/// the bursts while most packets are still lost. The controller calls that "link stall over"
/// and goes back to the old rate. `s3_network::bitrate_follows_a_bottleneck_down_and_up` meets
/// it in some runs, with a picture frozen for about 10 s.
#[test]
#[ignore = "known issue: a stall ends on the RTT alone, whatever is lost and delivered"]
fn a_capacity_drop_must_not_be_taken_for_a_stall() {
	let mut cfg = Config::new(VCodec::H264, 15_000);
	(cfg.start_kbps, cfg.startup_windows) = (15_000, 0);
	let mut ctl = Controller::new(cfg);
	let window = |recv: u32, lost: u32, rtt: [f32; 4]| Sample {
		recv,
		lost,
		rtt_ms: rtt.to_vec(),
		recv_bytes: recv as u64 * 1100,
		window_ms: 2000,
		..Default::default()
	};
	for _ in 0..8 {
		ctl.tick(&window(3400, 0, [12.0; 4]));
	}
	let before = ctl.target_kbps();
	let first = ctl.tick(&window(2260, 1140, [300.0; 4]));
	// 71 % lost, a third of the rate delivered.
	let second = ctl.tick(&window(1000, 2400, [12.0, 60.0, 90.0, 60.0]));
	assert!(
		ctl.target_kbps() < before,
		"still {before} kbit/s after {:?}, then {:?}",
		first.reason,
		second.reason
	);
}
