//! What is sent: paths, or whatever an app can list and read ([`Tree`]).

use std::fs::{File, Metadata};
use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::existing;

/// Something to send: a file, or a folder with all it holds.
#[derive(Clone)]
pub struct Source {
	pub(super) origin: Origin,
	pub(super) name: Option<String>,
	pub(super) filter: Option<Filter>,
	pub(super) key: Option<String>,
}

#[derive(Clone)]
pub(super) enum Origin {
	Path(PathBuf),
	Tree(Arc<dyn Tree>),
}

pub(super) type Filter = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

impl Source {
	pub fn path(path: impl Into<PathBuf>) -> Self {
		Self::new(Origin::Path(path.into()), None)
	}

	/// Files that have no path, read through the app. `name`: what it is called over there.
	pub fn tree(name: impl Into<String>, tree: Arc<dyn Tree>) -> Self {
		Self::new(Origin::Tree(tree), Some(name.into()))
	}

	fn new(origin: Origin, name: Option<String>) -> Self {
		Self {
			origin,
			name,
			filter: None,
			key: None,
		}
	}

	/// The name it gets over there, for a path that does not say it (`/proc/self/fd/7`).
	pub fn named(mut self, name: impl Into<String>) -> Self {
		self.name = Some(name.into());
		self
	}

	/// Leave out what this refuses, whole folders included. (Paths only: a [`Tree`] lists what it
	/// wants to.)
	pub fn filter(mut self, keep: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
		self.filter = Some(Arc::new(keep));
		self
	}

	/// What [`Config::restore`](super::Config::restore) is given to make this again after a restart
	/// of the app: a document's address, or a word for "the home folder without its private parts".
	/// Without one, a [`tree`](Self::tree) or a [`filter`](Self::filter) goes on after a dropped
	/// connection, but not after a restart. A plain path needs none. It is stored, so no secrets.
	pub fn key(mut self, key: impl Into<String>) -> Self {
		self.key = Some(key.into());
		self
	}

	/// Can only the app make it again?
	pub(super) fn bound(&self) -> bool {
		match &self.origin {
			Origin::Path(p) => self.filter.is_some() || super::store::is_descriptor(p),
			Origin::Tree(_) => true,
		}
	}

	pub(super) fn descriptor(&self) -> bool {
		matches!(&self.origin, Origin::Path(p) if super::store::is_descriptor(p))
	}

	pub(super) fn root(&self) -> Place {
		match &self.origin {
			Origin::Path(p) => Place::Path(p.clone()),
			Origin::Tree(t) => Place::Item(t.clone(), String::new()),
		}
	}

	pub(super) fn is_dir(&self) -> bool {
		self.root()
			.about(true)
			.is_ok_and(|a| a.kind == Kind::Folder)
	}
}

/// Files the app reads for the engine: picked documents, an archive, a share.
///
/// Ids are the app's own; "" is what was picked itself. Calls come from the engine's threads, two at
/// a time (one counts). An error for the picked item itself pauses the transfer, as if its disk was
/// unplugged; an error for anything below it leaves that out.
pub trait Tree: Send + Sync {
	/// What is there now.
	fn item(&self, id: &str) -> Result<Item>;
	/// What a folder holds, in the same order each time.
	fn list(&self, folder: &str) -> Result<Vec<Item>>;
	fn open(&self, id: &str) -> Result<Box<dyn ReadAt>>;
}

/// A file or folder of a [`Tree`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
	pub id: String,
	/// The name alone. (Of what was picked itself, [`Source::tree`] says it.)
	pub name: String,
	pub folder: bool,
	/// Exact: a file that turns out shorter or longer counts as changed, and is left out in the end.
	pub size: u64,
	/// Last change, milliseconds since 1970; 0 = unknown. Then nothing shows that a file changed
	/// while its copy was paused, so it is sent again from its beginning each time.
	pub modified: i64,
}

/// An open file of a [`Tree`].
pub trait ReadAt: Send {
	/// Read some bytes from `offset`; 0 = the end. May return fewer than `buf` holds.
	fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize>;
}

impl ReadAt for File {
	fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize> {
		self.seek(SeekFrom::Start(offset))?;
		self.read(buf)
	}
}

/// One file or folder of a source.
#[derive(Clone)]
pub enum Place {
	Path(PathBuf),
	Item(Arc<dyn Tree>, String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
	File,
	Folder,
	Link,
	/// A device, pipe or socket.
	Special,
}

/// What is at a [`Place`].
#[derive(Clone, Copy, Debug)]
pub struct About {
	pub kind: Kind,
	pub size: u64,
	/// As in [`Entry`](super::wire::Entry::mtime).
	pub mtime: i64,
	pub exec: bool,
}

impl About {
	fn file(m: &Metadata) -> Self {
		#[cfg(unix)]
		let exec = std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o100 != 0;
		#[cfg(not(unix))]
		let exec = false;
		Self {
			kind: match () {
				_ if m.is_dir() => Kind::Folder,
				_ if m.is_file() => Kind::File,
				_ if m.is_symlink() => Kind::Link,
				_ => Kind::Special,
			},
			size: m.len(),
			mtime: existing::mtime(m),
			exec,
		}
	}

	fn item(i: &Item) -> Self {
		Self {
			kind: if i.folder { Kind::Folder } else { Kind::File },
			size: i.size,
			mtime: if i.modified > 0 { i.modified } else { -1 },
			exec: false,
		}
	}
}

/// What a folder holds: names as sent, and where. `cut`: the listing broke off.
pub struct Listing {
	pub names: Vec<(String, Place)>,
	pub cut: bool,
}

/// A file name as UTF-8. One that is not gets a checksum, so two of them stay apart.
pub fn wire_name(n: &std::ffi::OsStr) -> String {
	match n.to_str() {
		Some(s) => s.into(),
		None => format!(
			"{}~{:08x}",
			n.to_string_lossy(),
			super::paths::hash(&[n.as_encoded_bytes()]) as u32
		),
	}
}

impl Place {
	pub fn about(&self, follow: bool) -> Result<About> {
		match self {
			Place::Path(p) if follow => std::fs::metadata(p),
			Place::Path(p) => std::fs::symlink_metadata(p),
			Place::Item(t, id) => return t.item(id).map(|i| About::item(&i)),
		}
		.map(|m| About::file(&m))
	}

	pub fn list(&self) -> Result<Listing> {
		let mut cut = false;
		let names = match self {
			Place::Path(p) => {
				let mut names = Vec::new();
				for e in std::fs::read_dir(p)? {
					match e {
						Ok(e) => names.push(e.file_name()),
						Err(_) => {
							cut = true;
							break;
						}
					}
				}
				names.sort();
				let one = |n: std::ffi::OsString| (wire_name(&n), Place::Path(p.join(&n)));
				names.into_iter().map(one).collect()
			}
			Place::Item(t, id) => {
				// A document's name may hold anything, and two of a folder may share one.
				let mut taken = std::collections::HashSet::new();
				let one = |i: Item| {
					let name = match &i.name.replace(['/', '\0'], "_")[..] {
						n @ ("" | "." | "..") => format!("_{n}"),
						// (No longer than the other side keeps: a record has its limit.)
						n => super::paths::shorten(n),
					};
					let mut unique = name.clone();
					let mut n = 1;
					while !taken.insert(unique.clone()) {
						unique = super::paths::numbered(&name, n, i.folder);
						n += 1;
					}
					(unique, Place::Item(t.clone(), i.id))
				};
				t.list(id)?.into_iter().map(one).collect()
			}
		};
		Ok(Listing { names, cut })
	}

	/// Open a file, with what it is now. Never waits on a pipe that took the place of a file.
	pub fn open(&self) -> Result<(Opened, About)> {
		match self {
			Place::Path(path) => {
				let mut o = File::options();
				o.read(true);
				#[cfg(unix)]
				std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NONBLOCK);
				let file = o.open(path)?;
				let m = file.metadata()?;
				if !m.is_file() {
					return Err(ErrorKind::InvalidInput.into());
				}
				Ok((Opened::File(file), About::file(&m)))
			}
			Place::Item(t, id) => {
				let about = About::item(&t.item(id)?);
				if about.kind != Kind::File {
					return Err(ErrorKind::InvalidInput.into());
				}
				let read = t.open(id)?;
				Ok((Opened::Item(read, self.clone(), 0), about))
			}
		}
	}

	/// When the file system last saw any change of it (ms since 1970), 0 = unknown.
	pub fn change_time(&self) -> i64 {
		match self {
			Place::Path(p) => std::fs::metadata(p).map_or(0, |m| existing::change_time(p, &m)),
			Place::Item(..) => 0,
		}
	}

	/// The path a [filter](Source::filter) looks at.
	pub fn path(&self) -> Option<&Path> {
		match self {
			Place::Path(p) => Some(p),
			Place::Item(..) => None,
		}
	}
}

/// A file that is being read, from the start or where [`seek_to`](Self::seek_to) put it.
pub enum Opened {
	File(File),
	Item(Box<dyn ReadAt>, Place, u64),
}

impl Opened {
	pub fn seek_to(&mut self, to: u64) -> Result<()> {
		match self {
			Opened::File(f) => f.seek(SeekFrom::Start(to)).map(|_| ()),
			Opened::Item(_, _, at) => {
				*at = to;
				Ok(())
			}
		}
	}

	/// Is it still what it was, `size` bytes long, now that all of it was read?
	pub fn still(&mut self, was: &About) -> bool {
		let same = |a: &About| a.kind == Kind::File && a.size == was.size && a.mtime == was.mtime;
		match self {
			Opened::File(f) => f.metadata().is_ok_and(|m| same(&About::file(&m))),
			Opened::Item(r, place, _) => {
				// The size is the app's word: nothing may follow.
				let more = r.read_at(was.size, &mut [0]);
				matches!(more, Ok(0)) && place.about(true).is_ok_and(|a| same(&a))
			}
		}
	}
}

impl Read for Opened {
	fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
		match self {
			Opened::File(f) => f.read(buf),
			Opened::Item(r, _, at) => {
				let mut read = || r.read_at(*at, buf);
				// Whoever reads tries again when interrupted, and an app may say that for ever.
				let mut n = read();
				for _ in 0..100 {
					match &n {
						Err(e) if e.kind() == ErrorKind::Interrupted => n = read(),
						_ => break,
					}
				}
				let n = n.map_err(|e| match e.kind() {
					ErrorKind::Interrupted => ErrorKind::TimedOut.into(),
					_ => e,
				})?;
				if n > buf.len() {
					return Err(Error::from(ErrorKind::InvalidData));
				}
				*at += n as u64;
				Ok(n)
			}
		}
	}
}
