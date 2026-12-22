//! What is in the target folder already: is a file there the same as the one offered, what is its
//! real name, and may it be replaced. Nothing here writes to a file that is not ours.
//!
//! "The same" is decided in two steps, see `docs/agents/file-transfer.md`: size and times first,
//! which cost nothing, and the content's checksums where those leave a doubt.

use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::Obstacle;

/// Names remembered at once over all folders.
const NAMES_MAX: usize = 300_000;

fn ms(t: std::io::Result<SystemTime>) -> i64 {
	t.ok()
		.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
		.map_or(0, |d| d.as_millis() as i64)
}

pub fn now_ms() -> i64 {
	ms(Ok(SystemTime::now()))
}

/// Last change of the content, milliseconds since 1970 (0 = unknown). Any program can set it.
pub fn mtime(m: &Metadata) -> i64 {
	ms(m.modified())
}

/// Is it a time as a transfer sets them, in whole milliseconds? Where the clock is finer, a file
/// somebody has written to has such a time only by chance.
pub fn whole_ms(m: &Metadata) -> bool {
	let t = m.modified().ok();
	let t = t.and_then(|t| t.duration_since(UNIX_EPOCH).ok());
	t.is_some_and(|d| d.subsec_nanos() % 1_000_000 == 0)
}

/// When the file system last saw a change of any kind, in milliseconds since 1970 (0 = unknown).
/// Unlike [`mtime`] it cannot be put back, so it finds a change somebody hid.
#[cfg(unix)]
pub fn change_time(_: &Path, m: &Metadata) -> i64 {
	use std::os::unix::fs::MetadataExt;
	(m.ctime() * 1000 + m.ctime_nsec() / 1_000_000).max(0)
}

#[cfg(windows)]
pub fn change_time(path: &Path, _: &Metadata) -> i64 {
	use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
	use windows_sys::Win32::Storage::FileSystem as fs;
	let Ok(f) = File::options()
		.access_mode(fs::FILE_READ_ATTRIBUTES)
		.custom_flags(fs::FILE_FLAG_OPEN_REPARSE_POINT)
		.open(path)
	else {
		return 0;
	};
	let mut info = fs::FILE_BASIC_INFO::default();
	// SAFETY: an open handle, and a struct of the size and kind the class asks for.
	let ok = unsafe {
		fs::GetFileInformationByHandleEx(
			f.as_raw_handle() as _,
			fs::FileBasicInfo,
			(&raw mut info).cast(),
			size_of::<fs::FILE_BASIC_INFO>() as u32,
		)
	};
	// 100 ns since 1601; 0 where the file system has no such time (FAT, exFAT).
	if ok == 0 || info.ChangeTime <= 0 {
		return 0;
	}
	(info.ChangeTime / 10_000 - 11_644_473_600_000).max(0)
}

/// Since when a file is here as it is, for a comparison with the source's [`change_time`].
pub fn placed(path: &Path, m: &Metadata) -> i64 {
	change_time(path, m).max(ms(m.created()))
}

/// A file as it was seen. Another value: it may have been written to, or replaced, since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Seen {
	size: u64,
	modified: Option<SystemTime>,
	changed: i64,
	/// Which file it is (Unix).
	file: (u64, u64),
}

impl Seen {
	/// `m`: of `path` itself, not of what a link leads to.
	pub fn new(path: &Path, m: &Metadata) -> Self {
		#[cfg(unix)]
		let file = {
			use std::os::unix::fs::MetadataExt;
			(m.dev(), m.ino())
		};
		#[cfg(not(unix))]
		let file = (0, 0);
		Self {
			size: m.len(),
			modified: m.modified().ok(),
			changed: change_time(path, m),
			file,
		}
	}

	/// Was it written to in the last `ms`, or in the future by its clock?
	pub fn fresh(&self, ms: i64) -> bool {
		let written = self.modified.map_or(0, |t| self::ms(Ok(t)));
		written.max(self.changed) > now_ms() - ms
	}
}

/// How coarse the file system of `dir` keeps times, in milliseconds: 1 where it keeps them all,
/// 10 on exFAT, 2000 on FAT.
pub fn time_step(dir: &Path) -> i64 {
	const T: i64 = 1_000_000_001_987;
	let path = dir.join(format!(".pulsar-{:016x}.tmp", rand::random::<u64>()));
	let kept = || -> std::io::Result<i64> {
		let f = File::options().write(true).create_new(true).open(&path)?;
		f.set_modified(UNIX_EPOCH + Duration::from_millis(T as u64))?;
		drop(f);
		Ok(mtime(&std::fs::metadata(&path)?))
	};
	let off = kept().map(|t| (t - T).abs());
	let _ = std::fs::remove_file(&path);
	match off {
		Ok(1..=10) => 10,
		Ok(11..=100) => 100,
		Ok(101..=1000) => 1000,
		Ok(1001..=2000) => 2000,
		_ => 1,
	}
}

/// The checksum of `len` bytes from `at`. Fewer bytes are an error.
pub fn sum(f: &mut File, at: u64, len: u64, buf: &mut Vec<u8>) -> std::io::Result<[u8; 32]> {
	buf.clear();
	f.seek(SeekFrom::Start(at))?;
	f.take(len).read_to_end(buf)?;
	if buf.len() as u64 != len {
		return Err(ErrorKind::UnexpectedEof.into());
	}
	Ok(Sha256::digest(&buf).into())
}

/// Why a file here cannot be replaced: it is protected, or (Windows) a program holds it.
pub fn locked(path: &Path, m: &Metadata) -> Option<Obstacle> {
	if m.permissions().readonly() {
		return Some(Obstacle::ReadOnly);
	}
	// Elsewhere an open file is no obstacle: the program keeps the old one until it closes it.
	#[cfg(windows)]
	if let Err(e) = File::options().write(true).open(path) {
		// Sharing or lock violation. Without the right to write it may still be replaced.
		return matches!(e.raw_os_error(), Some(32 | 33)).then_some(Obstacle::InUse);
	}
	let _ = path;
	None
}

/// Does this error of a replacement say that a program uses the file?
pub fn in_use(e: &std::io::Error) -> bool {
	matches!(
		e.kind(),
		ErrorKind::ResourceBusy | ErrorKind::ExecutableFileBusy
	)
	// Access denied (a running program), sharing violation, lock violation, mapped by a program.
	|| cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33 | 1224))
}

/// The real names in the folders of the target. A file system that ignores case (or knows short
/// names) opens `DATA.PAK` when asked for `data.pak`; who may write there, and which of two
/// offered files is meant, is decided by the name it really has.
#[derive(Default)]
pub struct Names {
	/// Folder: lower-case name -> names.
	dirs: HashMap<PathBuf, HashMap<String, Vec<String>>>,
	count: usize,
	/// Folders that answered to a name in another case. There the list need not be read again for
	/// each such name, which would take hours for a folder of tens of thousands.
	ignore_case: HashSet<PathBuf>,
	#[cfg(test)]
	reads: usize,
}

impl Names {
	/// The name that `dir/name`, which exists, really has. `None`: it answers to another name.
	pub fn real(&mut self, dir: &Path, name: &str) -> Option<String> {
		let find = |names: &HashMap<String, Vec<String>>, name: &str| {
			let v = names.get(&name.to_lowercase())?;
			v.iter().any(|n| n == name).then(|| name.to_string())
		};
		if let Some(d) = self.dirs.get(dir) {
			if let Some(n) = find(d, name) {
				return Some(n);
			}
			if self.ignore_case.contains(dir) {
				if let Some([one]) = d.get(&name.to_lowercase()).map(Vec::as_slice) {
					return Some(one.clone());
				}
			}
		}
		self.read(dir);
		let names = self.dirs.get(dir)?;
		if let Some(n) = find(names, name) {
			return Some(n);
		}
		if let Some([one]) = names.get(&name.to_lowercase()).map(Vec::as_slice) {
			// It is there, and the list just read does not have it: the case does not count.
			if std::fs::symlink_metadata(dir.join(name)).is_ok() {
				self.ignore_case.insert(dir.into());
			}
			return Some(one.clone());
		}
		// Letters that fold in another way, or accents written differently (macOS). A short name
		// (`PROGRA~1`) is another file's.
		if name.contains('~') {
			return None;
		}
		let full = std::fs::canonicalize(dir.join(name)).ok()?;
		find(names, full.file_name()?.to_str()?)
	}

	/// A file or folder was made.
	pub fn add(&mut self, path: &Path) {
		let (Some(dir), Some(name)) = (path.parent(), path.file_name().and_then(|n| n.to_str()))
		else {
			return;
		};
		if let Some(d) = self.dirs.get_mut(dir) {
			let v = d.entry(name.to_lowercase()).or_default();
			if !v.iter().any(|n| n == name) {
				v.push(name.into());
				self.count += 1;
			}
		}
	}

	fn read(&mut self, dir: &Path) {
		#[cfg(test)]
		{
			self.reads += 1;
		}
		if let Some(old) = self.dirs.remove(dir) {
			self.count -= old.values().map(Vec::len).sum::<usize>();
		}
		if self.count > NAMES_MAX {
			(self.dirs, self.count) = (HashMap::new(), 0);
		}
		let mut names = HashMap::<_, Vec<String>>::new();
		for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
			if let Ok(n) = e.file_name().into_string() {
				names.entry(n.to_lowercase()).or_default().push(n);
				self.count += 1;
			}
		}
		self.dirs.insert(dir.into(), names);
	}
}

#[cfg(test)]
mod tests {
	use super::super::work::test_dir;
	use super::*;

	#[test]
	fn a_change_that_was_hidden_shows_in_the_change_time() {
		let d = test_dir("ex-ctime");
		let p = d.join("a");
		std::fs::write(&p, b"one").unwrap();
		let m = std::fs::metadata(&p).unwrap();
		// (Windows is asked for the time now, not when `m` was made.)
		let before = change_time(&p, &m);
		std::thread::sleep(Duration::from_millis(30));
		let f = File::options().write(true).open(&p).unwrap();
		std::io::Write::write_all(&mut &f, b"two").unwrap();
		f.set_modified(m.modified().unwrap()).unwrap();
		drop(f);
		let n = std::fs::metadata(&p).unwrap();
		assert!((mtime(&m) - mtime(&n)).abs() < time_step(&d));
		assert!(change_time(&p, &n) > before);
		assert!(placed(&p, &n) >= change_time(&p, &n));
	}

	#[test]
	fn names_as_they_really_are() {
		let d = test_dir("ex-names");
		std::fs::write(d.join("Data.pak"), b"").unwrap();
		let mut n = Names::default();
		assert_eq!(n.real(&d, "Data.pak").unwrap(), "Data.pak");
		// What a file system that ignores case would lead to.
		assert_eq!(n.real(&d, "DATA.PAK").unwrap(), "Data.pak");
		assert_eq!(n.real(&d, "DATA~1.PAK"), None);
		std::fs::write(d.join("new"), b"").unwrap();
		assert_eq!(n.real(&d, "new").unwrap(), "new", "read again");
	}

	/// Run it with `TMPDIR` on a disk that ignores case to see it work.
	#[test]
	fn many_names_in_another_case_do_not_read_the_folder_each_time() {
		let d = test_dir("ex-case");
		for i in 0..200 {
			std::fs::write(d.join(format!("Data{i}")), b"").unwrap();
		}
		if !d.join("DATA0").exists() {
			return;
		}
		let mut n = Names::default();
		for i in 0..200 {
			let got = n.real(&d, &format!("DATA{i}"));
			assert_eq!(got.unwrap(), format!("Data{i}"));
		}
		assert!(n.reads <= 2, "{}", n.reads);
	}

	#[test]
	fn the_step_of_the_clock_is_measured_and_leaves_nothing() {
		let d = test_dir("ex-step");
		assert!([1, 10, 100, 1000, 2000].contains(&time_step(&d)));
		assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
	}
}
