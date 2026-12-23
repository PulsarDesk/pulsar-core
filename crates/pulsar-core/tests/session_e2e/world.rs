//! A userspace "internet" for the session tests: a real relay, one NAT per node, and links that
//! can lose, delay, reorder, duplicate, cap or cut traffic. Everything is a UDP socket on
//! 127.0.0.1, so no root, network namespace or firewall rule is needed.
//!
//! Every node is bound with `relay = World::front()`. The world owns one external socket per
//! node (its "NAT mapping"): the real relay and the other nodes only ever see that address, so
//! the addresses the relay hands out for hole punching lead back through the world too. Hence
//! every datagram of a test, relayed or direct, crosses exactly one [`Link`] per hop.
//!
//! ```text
//! node A -> front ........ [A -> Relay] ... ext(A) -> relay
//! relay  -> ext(A) ....... [Relay -> A] ... front  -> node A
//! node A -> ext(B) ....... [A -> B] ....... ext(A) -> node B
//! ```

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use pulsar_core::{Identity, NetworkMode, Node};
use pulsar_relay::{Limits, Relay};
use tokio::net::UdpSocket;
use tokio::sync::{Notify, Semaphore, SemaphorePermit};
use tokio::task::JoinHandle;

/// One end of a link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum End {
	Relay,
	Node(usize),
}

/// What a link does to the datagrams crossing it in one direction.
#[derive(Clone, Copy, Debug, Default)]
pub struct Link {
	/// Share of datagrams dropped at random (0..1).
	pub loss: f64,
	/// Fixed one-way delay.
	pub delay: Duration,
	/// Share of datagrams held back by `reorder_by` on top, so later ones overtake them.
	pub reorder: f64,
	pub reorder_by: Duration,
	/// Share of datagrams delivered twice.
	pub duplicate: f64,
	/// Bottleneck rate (kbit/s, 0 = unlimited) with a tail-drop queue of `queue`.
	pub rate_kbps: u32,
	pub queue: Duration,
	/// The link is cut: everything is dropped.
	pub down: bool,
}

impl Link {
	pub fn delay_ms(ms: u64) -> Self {
		Self {
			delay: Duration::from_millis(ms),
			..Self::default()
		}
	}
	pub fn cut() -> Self {
		Self {
			down: true,
			..Self::default()
		}
	}
	pub fn loss(mut self, share: f64) -> Self {
		self.loss = share;
		self
	}
	pub fn reorder(mut self, share: f64, by_ms: u64) -> Self {
		self.reorder = share;
		self.reorder_by = Duration::from_millis(by_ms);
		self
	}
	pub fn duplicate(mut self, share: f64) -> Self {
		self.duplicate = share;
		self
	}
	pub fn rate(mut self, kbps: u32, queue_ms: u64) -> Self {
		self.rate_kbps = kbps;
		self.queue = Duration::from_millis(queue_ms);
		self
	}
}

/// What crossed a link in one direction since the start.
#[derive(Clone, Copy, Debug, Default)]
pub struct Count {
	pub sent: u64,
	pub bytes: u64,
	pub dropped: u64,
}

/// SplitMix64: a tiny seeded generator, so a run's impairments follow from its seed.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
	pub fn new(seed: u64) -> Self {
		Self(seed)
	}
	pub fn next(&mut self) -> u64 {
		self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
		let mut z = self.0;
		z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
		z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
		z ^ (z >> 31)
	}
	fn hit(&mut self, share: f64) -> bool {
		share > 0.0 && (self.next() >> 11) as f64 / (1u64 << 53) as f64 <= share
	}
}

struct LinkState {
	link: Link,
	rng: Rng,
	busy_until: Instant,
	count: Count,
	/// Verdicts for the next datagrams (true = drop), before `link` applies.
	script: VecDeque<bool>,
}

struct Mapping {
	sock: Arc<UdpSocket>,
	addr: SocketAddr,
	reader: JoinHandle<()>,
}

struct NodeState {
	real: SocketAddr,
	map: Mapping,
}

struct Queued {
	at: Instant,
	order: u64,
	via: Arc<UdpSocket>,
	to: SocketAddr,
	data: Vec<u8>,
}

impl PartialEq for Queued {
	fn eq(&self, o: &Self) -> bool {
		self.order == o.order
	}
}
impl Eq for Queued {}
impl PartialOrd for Queued {
	fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
		Some(self.cmp(o))
	}
}
impl Ord for Queued {
	fn cmp(&self, o: &Self) -> std::cmp::Ordering {
		(self.at, self.order).cmp(&(o.at, o.order))
	}
}

#[derive(Default)]
struct State {
	nodes: Vec<NodeState>,
	links: HashMap<(End, End), LinkState>,
	queue: BinaryHeap<Reverse<Queued>>,
	order: u64,
	/// Byte strings that must never cross the wire in the clear, and how often one did.
	secrets: Vec<Vec<u8>>,
	leaks: u64,
	/// See [`World::tell_total`].
	totals: HashMap<usize, u64>,
}

struct Shared {
	seed: u64,
	relay: SocketAddr,
	front: Arc<UdpSocket>,
	state: Mutex<State>,
	wake: Notify,
}

/// How many worlds run at once: one per two cores. A session encrypts, repairs and verifies
/// thousands of packets a second in a debug build; with every test of the suite running at once,
/// a small CI runner starves them all, and the media stutters for want of CPU.
static SLOTS: LazyLock<Semaphore> = LazyLock::new(|| {
	Semaphore::new(std::thread::available_parallelism().map_or(2, |n| (n.get() / 2).max(1)))
});

/// See the module docs. Dropping it stops the relay and every socket task.
pub struct World {
	shared: Arc<Shared>,
	tasks: Vec<JoinHandle<()>>,
	_slot: SemaphorePermit<'static>,
}

async fn loopback() -> Arc<UdpSocket> {
	Arc::new(
		UdpSocket::bind("127.0.0.1:0")
			.await
			.expect("bind a loopback socket"),
	)
}

impl World {
	pub async fn new(seed: u64) -> Self {
		Self::with_limits(seed, Limits::default()).await
	}

	/// Waits for a free slot. A test that still holds one world while it asks for another can wait
	/// for ever on a small machine: drop the first one before.
	pub async fn with_limits(seed: u64, limits: Limits) -> Self {
		let slot = SLOTS.acquire().await.expect("never closed");
		let relay = Relay::bind("127.0.0.1:0".parse().unwrap())
			.await
			.expect("bind the relay")
			.with_limits(limits);
		let relay_addr = relay.local_addr().unwrap();
		let front = loopback().await;
		let shared = Arc::new(Shared {
			seed,
			relay: relay_addr,
			front: front.clone(),
			state: Mutex::default(),
			wake: Notify::new(),
		});
		let mut tasks = vec![tokio::spawn(async move {
			let _ = relay.run().await;
		})];
		let s = shared.clone();
		tasks.push(tokio::spawn(async move {
			let mut buf = vec![0u8; 65536];
			loop {
				let Ok((n, from)) = front.recv_from(&mut buf).await else {
					continue;
				};
				s.node_to_relay(from, &buf[..n]);
			}
		}));
		let s = shared.clone();
		tasks.push(tokio::spawn(async move { s.deliver().await }));
		Self {
			shared,
			tasks,
			_slot: slot,
		}
	}

	/// A node behind its own NAT, registered with the relay.
	pub async fn node(&self, mode: NetworkMode) -> (Arc<Node>, End) {
		let (node, end) = self.unregistered(mode, Identity::generate()).await;
		node.register().await.expect("register with the relay");
		(node, end)
	}

	/// The same without the registration (links can be impaired before it).
	pub async fn unregistered(&self, mode: NetworkMode, identity: Identity) -> (Arc<Node>, End) {
		let local = "127.0.0.1:0".parse().unwrap();
		let node = Node::bind_with_identity(
			local,
			self.shared.front.local_addr().unwrap(),
			mode,
			"e2e".into(),
			identity,
		)
		.await
		.expect("bind a node");
		node.set_port_mapping(false);
		let real = node.local_addr().unwrap();
		let sock = loopback().await;
		let mut st = self.shared.state.lock().unwrap();
		let idx = st.nodes.len();
		let map = self.shared.map(idx, sock);
		st.nodes.push(NodeState { real, map });
		(node, End::Node(idx))
	}

	/// The node's address as the relay and its peers see it.
	pub fn external_addr(&self, node: End) -> SocketAddr {
		let End::Node(i) = node else {
			panic!("not a node")
		};
		self.shared.state.lock().unwrap().nodes[i].map.addr
	}

	/// The NAT forgets the node's mapping and gives it a new one: packets to the old address die.
	pub async fn rebind(&self, node: End) {
		let End::Node(i) = node else {
			panic!("not a node")
		};
		let sock = loopback().await;
		let new = self.shared.map(i, sock);
		let mut st = self.shared.state.lock().unwrap();
		let old = std::mem::replace(&mut st.nodes[i].map, new);
		old.reader.abort();
	}

	/// Impair one direction of a link.
	pub fn set(&self, from: End, to: End, link: Link) {
		self.shared.with_link(from, to, |l| l.link = link);
	}

	/// Impair both directions.
	pub fn set_both(&self, a: End, b: End, link: Link) {
		self.set(a, b, link);
		self.set(b, a, link);
	}

	/// Impair everything a node sends and receives.
	pub fn set_all(&self, node: End, link: Link) {
		let n = self.shared.state.lock().unwrap().nodes.len();
		for other in (0..n)
			.map(End::Node)
			.chain([End::Relay])
			.filter(|o| *o != node)
		{
			self.set_both(node, other, link);
		}
	}

	/// Decide the fate of the next datagrams one by one (true = drop); `Link` applies after it.
	pub fn script(&self, from: End, to: End, drops: impl IntoIterator<Item = bool>) {
		self.shared.with_link(from, to, |l| l.script.extend(drops));
	}

	pub fn count(&self, from: End, to: End) -> Count {
		self.shared.with_link(from, to, |l| l.count)
	}

	/// Both directions together.
	pub fn count_both(&self, a: End, b: End) -> Count {
		let (x, y) = (self.count(a, b), self.count(b, a));
		Count {
			sent: x.sent + y.sent,
			bytes: x.bytes + y.bytes,
			dropped: x.dropped + y.dropped,
		}
	}

	/// What the relay tells this node about how many bytes a session may have, whatever version of
	/// `pulsar-relay` the tests are built with; 0 = nothing, like an older one.
	pub fn tell_total(&self, node: End, bytes: u64) {
		let End::Node(i) = node else {
			panic!("not a node")
		};
		self.shared.state.lock().unwrap().totals.insert(i, bytes);
	}

	/// Watch the wire for this text (see [`World::leaks`]).
	pub fn secret(&self, s: &str) {
		self.shared
			.state
			.lock()
			.unwrap()
			.secrets
			.push(s.as_bytes().to_vec());
	}

	/// Datagrams that carried a registered secret in the clear.
	pub fn leaks(&self) -> u64 {
		self.shared.state.lock().unwrap().leaks
	}
}

impl Drop for World {
	fn drop(&mut self) {
		for t in &self.tasks {
			t.abort();
		}
		for n in &self.shared.state.lock().unwrap().nodes {
			n.map.reader.abort();
		}
	}
}

impl Shared {
	/// Start reading an external socket of node `idx`.
	fn map(self: &Arc<Self>, idx: usize, sock: Arc<UdpSocket>) -> Mapping {
		let (s, rx) = (self.clone(), sock.clone());
		let reader = tokio::spawn(async move {
			let mut buf = vec![0u8; 65536];
			loop {
				let Ok((n, from)) = rx.recv_from(&mut buf).await else {
					continue;
				};
				s.to_node(idx, from, &buf[..n]);
			}
		});
		Mapping {
			addr: sock.local_addr().unwrap(),
			sock,
			reader,
		}
	}

	fn node_to_relay(&self, from: SocketAddr, data: &[u8]) {
		let mut st = self.state.lock().unwrap();
		let Some(i) = st.nodes.iter().position(|n| n.real == from) else {
			return;
		};
		let via = st.nodes[i].map.sock.clone();
		self.cross(&mut st, End::Node(i), End::Relay, via, self.relay, data);
	}

	fn to_node(&self, idx: usize, from: SocketAddr, data: &[u8]) {
		let mut st = self.state.lock().unwrap();
		let to = st.nodes[idx].real;
		if from == self.relay {
			let mut told = data.to_vec();
			if let Some(total) = st.totals.get(&idx) {
				use pulsar_core::proto::{decode, encode, RelayMsg};
				if let Ok(m @ (RelayMsg::PeerFound { .. } | RelayMsg::Incoming { .. })) =
					decode(data)
				{
					told = encode(&m);
					if *total > 0 {
						told.extend(total.to_le_bytes());
					}
				}
			}
			self.cross(
				&mut st,
				End::Relay,
				End::Node(idx),
				self.front.clone(),
				to,
				&told,
			);
		} else if let Some(i) = st.nodes.iter().position(|n| n.real == from) {
			let via = st.nodes[i].map.sock.clone();
			self.cross(&mut st, End::Node(i), End::Node(idx), via, to, data);
		}
	}

	/// Send one datagram over a link: apply its impairments and queue the delivery.
	fn cross(
		&self,
		st: &mut State,
		from: End,
		to: End,
		via: Arc<UdpSocket>,
		addr: SocketAddr,
		data: &[u8],
	) {
		if st
			.secrets
			.iter()
			.any(|s| data.windows(s.len()).any(|w| w == s.as_slice()))
		{
			st.leaks += 1;
		}
		let now = Instant::now();
		let l = st
			.links
			.entry((from, to))
			.or_insert_with(|| new_link(self.seed, from, to));
		let k = l.link;
		let scripted = l.script.pop_front().unwrap_or(false);
		// Draw every number each time, so one setting does not shift the others' sequence.
		let (lost, late, twice) = (
			l.rng.hit(k.loss),
			l.rng.hit(k.reorder),
			l.rng.hit(k.duplicate),
		);
		if scripted || lost || k.down {
			l.count.dropped += 1;
			return;
		}
		let mut at = now;
		if k.rate_kbps > 0 {
			let start = l.busy_until.max(now);
			if start - now > k.queue {
				l.count.dropped += 1;
				return;
			}
			// 28 = IPv4 + UDP headers.
			at = start
				+ Duration::from_secs_f64(
					(data.len() + 28) as f64 * 8.0 / (k.rate_kbps as f64 * 1000.0),
				);
			l.busy_until = at;
		}
		at += k.delay;
		if late {
			at += k.reorder_by;
		}
		l.count.sent += 1;
		l.count.bytes += data.len() as u64;
		for _ in 0..if twice { 2 } else { 1 } {
			st.order += 1;
			let order = st.order;
			st.queue.push(Reverse(Queued {
				at,
				order,
				via: via.clone(),
				to: addr,
				data: data.to_vec(),
			}));
		}
		self.wake.notify_one();
	}

	async fn deliver(&self) {
		loop {
			let next = {
				let mut st = self.state.lock().unwrap();
				let now = Instant::now();
				while st.queue.peek().is_some_and(|q| q.0.at <= now) {
					let q = st.queue.pop().unwrap().0;
					// A full socket buffer drops the datagram, as a network would.
					let _ = q.via.try_send_to(&q.data, q.to);
				}
				st.queue.peek().map(|q| q.0.at)
			};
			match next {
				Some(at) => {
					tokio::select! {
						_ = tokio::time::sleep_until(at.into()) => {}
						_ = self.wake.notified() => {}
					}
				}
				None => self.wake.notified().await,
			}
		}
	}

	fn with_link<T>(&self, from: End, to: End, f: impl FnOnce(&mut LinkState) -> T) -> T {
		let mut st = self.state.lock().unwrap();
		f(st.links
			.entry((from, to))
			.or_insert_with(|| new_link(self.seed, from, to)))
	}
}

fn new_link(seed: u64, from: End, to: End) -> LinkState {
	let n = |e: End| match e {
		End::Relay => 0,
		End::Node(i) => i as u64 + 1,
	};
	LinkState {
		link: Link::default(),
		rng: Rng::new(seed ^ (n(from) << 40) ^ (n(to) << 48)),
		busy_until: Instant::now(),
		count: Count::default(),
		script: VecDeque::new(),
	}
}
