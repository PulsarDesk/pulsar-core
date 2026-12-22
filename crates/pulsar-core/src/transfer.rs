//! Copying files and folders over a session: repaired, resumable, checked, below the stream.
//!
//! One [`Transfers`] per accepted session, on both ends. It speaks to peers that know this
//! protocol, and the old `FileBegin` / `FileChunk` / `FileEnd` way to those that do not. Design,
//! wire format and rules: `docs/agents/file-transfer.md`.
//!
//! The host hands it to [`serve_with`](crate::service::serve_with) (`DataHandlers::transfers`),
//! which feeds it. The client owns its read loop and feeds it itself:
//!
//! ```no_run
//! # use pulsar_core::{transfer::*, service::{decode_data, DataMsg}, Session};
//! # async fn client(mut session: Session, data_dir: std::path::PathBuf, downloads: std::path::PathBuf) {
//! let mut config = Config::new(data_dir.join("transfers"));
//! config.accept = accept_requested();
//! config.on_status = std::sync::Arc::new(|s| println!("{} {:?} {}/{:?}", s.name, s.state, s.bytes, s.bytes_total));
//! let files = Transfers::start(&session, config).await;
//! files.send(vec![Source::path("/games/Portal")], "");
//! files.fetch("Documents/save.zip", false, &downloads);
//! while let Some(bytes) = session.recv().await {
//!     if files.on_payload(&bytes) {
//!         continue;
//!     }
//!     if let Some(m @ (DataMsg::FileBegin { .. } | DataMsg::FileChunk { .. } | DataMsg::FileEnd { .. })) = decode_data(&bytes) {
//!         files.on_legacy(m);
//!     }
//! }
//! # }
//! ```
//!
//! A folder that exists at the target becomes `Game (1)`, unless the app can ask:
//!
//! ```no_run
//! # use pulsar_core::transfer::*;
//! # fn show(id: &str, folders: &[String]) {}
//! # fn private(p: &std::path::Path) -> bool { true }
//! # fn both(config: &mut Config, files: Transfers, id: &str) {
//! // Whoever starts copies:
//! config.existing = Existing::Ask;
//! config.on_status = std::sync::Arc::new(|s| match s.question() {
//!     Some(q) if q.answer_here => show(&s.id, &q.folders),
//!     _ => {} // `Some`: the other device is being asked
//! });
//! files.answer(id, Existing::Update); // or `NewCopy`; `files.cancel(id)` for neither
//! // A host whose guests may update its folders:
//! config.overwrite = Some(std::sync::Arc::new(|path| !private(path)));
//! # }
//! ```

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

mod cc;
mod existing;
mod legacy;
mod paths;
mod pipe;
mod pump;
mod receiver;
mod sender;
mod store;
#[cfg(test)]
mod update_tests;
mod wire;
mod work;

pub use pump::{Peer, Transfers};
pub use store::{answer, discard, forget_peer, question, stored, sweep, Stored};
pub use wire::Problem;

/// Why a transfer stands still, ended, or left something out. The ids (snake case) are stable: an
/// app maps them to its own languages; [`Reason::text`] is the English text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
	/// The user stopped it, here or there.
	Cancelled,
	/// The user paused it, here or there.
	Paused,
	/// The connection ended.
	Disconnected,
	/// The guest has no control.
	NoControl,
	/// The target disk is full, or would be.
	NoSpace,
	/// The other side does not want it.
	Refused,
	/// Too many transfers at once over there.
	Busy,
	/// The target could not be written.
	DiskError,
	/// The source is not there any more, or not shared.
	NotFound,
	/// A checksum did not match.
	Corrupt,
	/// The other device runs a Pulsar that takes single files only.
	PeerTooOld,
	/// Parts were lost on the way (only with an old peer).
	Incomplete,
	/// The other side broke the rules.
	Protocol,
	/// One file: it could not be read. The whole transfer: its source cannot be reached just now (a
	/// disk that is not plugged in).
	Unreadable,
	/// One file: it kept changing while it was copied.
	Changed,
	/// One file: the target does not take it under this name.
	BadName,
	/// An id of a later version.
	#[serde(other)]
	Other,
}

/// What kept a file from being replaced in a folder that is being updated. More may come.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Obstacle {
	/// A link, or a file where a folder belongs, or a folder where a file belongs. It is left as it is.
	InTheWay,
	/// The file there is marked read-only.
	ReadOnly,
	/// A program there uses the file (Windows).
	InUse,
	/// An id of a later version.
	#[serde(other)]
	Other,
}

impl Obstacle {
	pub fn text(self) -> &'static str {
		match self {
			Obstacle::InTheWay => {
				"A link, or a file or folder of the same name, is in the way. It was left as it is."
			}
			Obstacle::ReadOnly => "The existing file is read-only. It was left as it is.",
			Obstacle::InUse => {
				"The existing file is in use. Close the program that uses it, then copy the folder again."
			}
			Obstacle::Other => "The existing file could not be replaced.",
		}
	}
}

/// What to do when a folder that is copied exists at the target. Single files always get a number.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Existing {
	/// Leave it alone and make `Game (1)`. What versions without this choice do.
	#[default]
	NewCopy,
	/// Bring it up to date: replace what differs, add what is missing, delete nothing.
	Update,
	/// Ask whoever started the copy: see [`Status::question`].
	Ask,
}

/// A transfer waits because folders it copies exist at the target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Question {
	/// Their names. Usually one; the answer is for all of them.
	pub folders: Vec<String>,
	/// This device started the copy: ask its user, then call [`Transfers::answer`] or
	/// [`Transfers::cancel`]. `false`: the other device is being asked.
	pub answer_here: bool,
}

const REASONS: [Reason; 16] = [
	Reason::Cancelled,
	Reason::Paused,
	Reason::Disconnected,
	Reason::NoControl,
	Reason::NoSpace,
	Reason::Refused,
	Reason::Busy,
	Reason::DiskError,
	Reason::NotFound,
	Reason::Corrupt,
	Reason::PeerTooOld,
	Reason::Incomplete,
	Reason::Protocol,
	Reason::Unreadable,
	Reason::Changed,
	Reason::BadName,
];

impl Reason {
	pub fn text(self) -> &'static str {
		match self {
			Reason::Cancelled => "Cancelled.",
			Reason::Paused => "Paused.",
			Reason::Disconnected => {
				"The connection was lost. The copy goes on when the devices are connected again."
			}
			Reason::NoControl => "The other device has not given you control.",
			Reason::NoSpace => "There is not enough free space. Make room, then continue.",
			Reason::Refused => "The other device did not accept the files.",
			Reason::Busy => "The other device is busy with other copies. Try again later.",
			Reason::DiskError => "The files could not be written to the disk.",
			Reason::NotFound => "The files are not there any more.",
			Reason::Corrupt => {
				"The copy did not match the original. Continue to copy that part again."
			}
			Reason::PeerTooOld => "The other device needs a newer Pulsar to receive folders.",
			Reason::Incomplete => "Parts of the file were lost on the way. Send it again.",
			Reason::Protocol => "The other device sent something unexpected.",
			Reason::Unreadable => "The file could not be read.",
			Reason::Changed => "The file kept changing while it was copied.",
			Reason::BadName => "The file name cannot be used on the other device.",
			Reason::Other => "The copy stopped.",
		}
	}

	/// On the wire, in a reset. 0 = finished.
	fn code(self) -> u8 {
		REASONS
			.iter()
			.position(|r| *r == self)
			.map_or(255, |i| i as u8 + 1)
	}

	fn from_code(c: u8) -> Self {
		REASONS
			.get((c as usize).wrapping_sub(1))
			.copied()
			.unwrap_or(Reason::Other)
	}

	/// Does the transfer keep its state, to go on later?
	fn resumable(self) -> bool {
		use Reason::*;
		matches!(
			self,
			Paused
				| Disconnected
				| NoControl
				| NoSpace
				| Busy
				| DiskError
				| Corrupt
				| Unreadable
				| Other
		)
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "reason")]
pub enum State {
	/// For the other side, for a free place among the running transfers, or for an answer (see
	/// [`Status::question`]).
	Waiting,
	Running,
	/// Can go on: by itself after a reconnect ([`Reason::Disconnected`]), otherwise with
	/// [`Transfers::resume`].
	Paused(Reason),
	/// Over, and nothing is kept of it. An old peer that may not send ([`Config::allowed`]) shows
	/// as `Failed(NoControl)`: it hears nothing from the engine, so the app may want to tell it.
	Failed(Reason),
	Done,
}

/// A transfer as the app shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Status {
	/// The same on both ends and after a restart.
	pub id: String,
	/// The peer's public key (hex).
	pub peer: String,
	pub outgoing: bool,
	pub name: String,
	#[serde(flatten)]
	pub state: State,
	/// Copied so far, what was there already included.
	pub files: u64,
	pub bytes: u64,
	/// `None` while the sender still counts.
	pub files_total: Option<u64>,
	pub bytes_total: Option<u64>,
	pub bytes_per_s: u64,
	/// The file being copied.
	pub current: String,
	/// Files that were left out: the first [`PROBLEMS_KEPT`], and how many there are.
	pub problems: Vec<Problem>,
	pub problem_count: u64,
	/// Symbolic links, which are not copied.
	pub links: u64,
	/// Where it is saved (incoming): the first file or folder at the top of the transfer.
	pub saved_as: Option<PathBuf>,
	/// `false` for a file sent to an old peer, which never tells whether it arrived.
	pub confirmed: bool,
}

impl Status {
	/// Set while the transfer waits (in [`State::Waiting`]) for an answer to "make a new copy or
	/// update the existing folder?". Nothing has been written then, and it waits for as long as it
	/// takes. The answer is looked up, not part of this value: ask for it when the status comes in.
	pub fn question(&self) -> Option<Question> {
		(self.state == State::Waiting)
			.then(|| work::Asked::get(&self.peer, &self.id))
			.flatten()
			.map(|a| a.question)
	}
}

pub const PROBLEMS_KEPT: usize = 50;

/// Something to send: a file, or a folder with all it holds.
#[derive(Clone)]
pub struct Source {
	path: PathBuf,
	name: Option<String>,
	filter: Option<Filter>,
}

type Filter = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

impl Source {
	pub fn path(path: impl Into<PathBuf>) -> Self {
		Self {
			path: path.into(),
			name: None,
			filter: None,
		}
	}

	/// The name it gets over there, for a path that does not say it (`/proc/self/fd/7`).
	pub fn named(mut self, name: impl Into<String>) -> Self {
		self.name = Some(name.into());
		self
	}

	/// Leave out what this refuses, whole folders included.
	pub fn filter(mut self, keep: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
		self.filter = Some(Arc::new(keep));
		self
	}
}

/// An incoming transfer, before anything is written. Everything in it comes from the peer.
#[derive(Clone, Debug)]
pub struct Offer {
	/// We asked for it ([`Transfers::fetch`]).
	pub requested: bool,
	/// Already made safe for display and as a file name.
	pub name: String,
	pub folder: bool,
	/// The folder the sender would like ("" = it does not care). Resolve it like any path a guest
	/// names; never join it to something unchecked.
	pub dest: String,
}

/// See [`Config::resolve`].
pub type Resolve = Arc<dyn Fn(&str) -> Option<Source> + Send + Sync>;
/// See [`Config::free_space`].
pub type FreeSpace = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;

/// See [`Config::overwrite`].
pub type Overwrite = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// `Ok`: the folder to save into (created if missing).
pub type Accept = Arc<dyn Fn(&Offer) -> Result<PathBuf, Reason> + Send + Sync>;

/// Takes only what [`Transfers::fetch`] asked for; that is saved where the call said.
pub fn accept_requested() -> Accept {
	Arc::new(|_| Err(Reason::Refused))
}

/// What the app decides. The callbacks run on threads of the engine and may block briefly, except
/// `allowed`, which is asked many times a second.
#[derive(Clone)]
pub struct Config {
	/// A private folder of the app for what is needed to go on after a restart. One for each role
	/// (host, client): the engine goes on with whatever it finds for a peer, and a peer that has
	/// changed roles meanwhile would refuse that.
	pub state_dir: PathBuf,
	/// Host: has this guest control, and is it still paired / connected with it? `false` stops
	/// everything at once. Client: leave it `true`.
	pub allowed: Arc<dyn Fn() -> bool + Send + Sync>,
	/// Where an incoming transfer goes. Not asked for a requested one, nor for one that goes on.
	/// Default: refuse.
	pub accept: Accept,
	/// What the peer gets for a path it asks for; `None` = nothing there for it. Default: nothing.
	pub resolve: Resolve,
	/// About four times a second per running transfer, and at every change of [`State`].
	pub on_status: Arc<dyn Fn(Status) + Send + Sync>,
	/// Free bytes of the disk a folder is on. `None` result: unknown.
	pub free_space: FreeSpace,
	/// Transfers that run at the same time; more wait.
	pub parallel: usize,
	/// Unix: the permissions of received files, e.g. `0o755` where everything may be started.
	/// `None`: the system's default, and the executable bit as the sender has it.
	pub file_mode: Option<u32>,
	/// What [`Transfers::send`] and [`Transfers::fetch`] do about a folder that exists at the
	/// target. Default: a new copy. Set [`Existing::Ask`] once the app shows the question.
	pub existing: Existing,
	/// Lets the peer update folders that exist here, and says what may be touched: asked with the
	/// real path of every file and folder before it is replaced, compared or created. It must
	/// refuse whatever `accept` and `resolve` would hide (private folders, the app's own files).
	/// `None` (default): the peer gets a new copy each time and is not asked. A folder this device
	/// fetches is updated without it; where it is set, it is asked then too.
	pub overwrite: Option<Overwrite>,
	/// Tests: called with the length before each write to the target.
	#[doc(hidden)]
	pub before_write: Option<Arc<dyn Fn(usize) -> std::io::Result<()> + Send + Sync>>,
	/// Tests: called before an existing file is replaced.
	#[doc(hidden)]
	#[allow(clippy::type_complexity)]
	pub before_replace: Option<Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>>,
}

impl Config {
	pub fn new(state_dir: impl Into<PathBuf>) -> Self {
		Self {
			state_dir: state_dir.into(),
			allowed: Arc::new(|| true),
			accept: accept_requested(),
			resolve: Arc::new(|_| None),
			on_status: Arc::new(|_| {}),
			free_space: Arc::new(free_space),
			parallel: 3,
			file_mode: None,
			before_write: None,
			existing: Existing::default(),
			overwrite: None,
			before_replace: None,
		}
	}
}

/// Free bytes for this user on the disk `dir` is on.
#[cfg(unix)]
pub fn free_space(dir: &Path) -> Option<u64> {
	use std::os::unix::ffi::OsStrExt;
	// The PS5 (a FreeBSD to Rust) has `statfs` only.
	#[cfg(target_os = "freebsd")]
	use libc::statfs as stat;
	#[cfg(not(target_os = "freebsd"))]
	use libc::statvfs as stat;
	let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
	let mut st = std::mem::MaybeUninit::<stat>::zeroed();
	// SAFETY: a C string and room for the struct, which is only read when the call filled it.
	let st = unsafe {
		if stat(path.as_ptr(), st.as_mut_ptr()) != 0 {
			return None;
		}
		st.assume_init()
	};
	#[cfg(target_os = "freebsd")]
	let (free, block) = (st.f_bavail.max(0) as u64, st.f_bsize as u64);
	#[cfg(not(target_os = "freebsd"))]
	#[allow(clippy::unnecessary_cast)] // The field types differ between systems.
	let (free, block) = (st.f_bavail as u64, st.f_frsize as u64);
	Some(free.saturating_mul(block))
}

#[cfg(windows)]
pub fn free_space(dir: &Path) -> Option<u64> {
	use std::os::windows::ffi::OsStrExt;
	let ask = |dir: &Path| {
		let path: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
		let mut free = 0u64;
		// SAFETY: a NUL-terminated path and one valid out pointer; the others may be null.
		let ok = unsafe {
			windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
				path.as_ptr(),
				&mut free,
				std::ptr::null_mut(),
				std::ptr::null_mut(),
			)
		};
		(ok != 0).then_some(free)
	};
	// It takes no path of 260 characters or more: then a folder above it, on the same disk.
	let long = |d: &Path| d.as_os_str().encode_wide().count() >= 240;
	ask(dir).or_else(|| ask(dir.ancestors().find(|d| !long(d)).filter(|_| long(dir))?))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn reasons_keep_their_ids() {
		for (i, r) in REASONS.iter().enumerate() {
			assert_eq!((r.code(), Reason::from_code(r.code())), (i as u8 + 1, *r));
		}
		assert_eq!(Reason::from_code(200), Reason::Other);
		assert_eq!(
			serde_json::to_string(&Reason::NoSpace).unwrap(),
			r#""no_space""#
		);
		assert_eq!(
			serde_json::from_str::<Reason>(r#""from_later""#).unwrap(),
			Reason::Other
		);
		let s = serde_json::to_string(&State::Paused(Reason::Busy)).unwrap();
		assert_eq!(s, r#"{"state":"paused","reason":"busy"}"#);
	}

	#[test]
	fn free_space_is_known_here() {
		assert!(free_space(&std::env::temp_dir()).is_some_and(|f| f > 0));
		assert_eq!(free_space(Path::new("/no/such/folder")), None);
	}
}
