//! Files that hold secrets (device identity, passwords, access keys): only their owner may read
//! them. On Unix they are created with mode 0600 and wider ones are tightened when they are
//! loaded. On Windows and other systems the folder's own access rules apply, unchanged.
//!
//! Exception: a folder that is shared with a group on purpose (setgid, group-writable, closed to
//! everybody else), as the desktop app's machine-wide mode sets up. Files there get 0660, or the
//! group's other members could not use them.

use std::io::Write;
use std::path::Path;

/// Write `bytes` to `path` in place, creating it if needed. The permissions are set before
/// anything is written.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
	let mut o = std::fs::OpenOptions::new();
	o.write(true).create(true).truncate(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
	let mut f = o.open(path)?;
	// The mode above is only for a new file. Best effort: some filesystems have no permissions.
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		let _ = f.set_permissions(std::fs::Permissions::from_mode(unix::allowed(path)));
	}
	f.write_all(bytes)
}

/// Take away the access that others have to an existing file (one written by an older version).
pub(crate) fn tighten(path: &Path) {
	#[cfg(unix)]
	unix::tighten(path);
	#[cfg(not(unix))]
	let _ = path;
}

#[cfg(unix)]
mod unix {
	use std::os::unix::fs::PermissionsExt;
	use std::path::Path;

	/// The widest mode a secret file in this folder may have.
	pub(super) fn allowed(path: &Path) -> u32 {
		let dir = path.parent().and_then(|d| std::fs::metadata(d).ok());
		match dir.map(|m| m.permissions().mode()) {
			Some(m) if m & 0o2067 == 0o2060 => 0o660,
			_ => 0o600,
		}
	}

	pub(super) fn tighten(path: &Path) {
		let Ok(meta) = std::fs::metadata(path) else { return };
		let mode = meta.permissions().mode() & 0o7777;
		let want = mode & allowed(path);
		if !meta.is_file() || mode == want {
			return;
		}
		match std::fs::set_permissions(path, std::fs::Permissions::from_mode(want)) {
			Ok(()) => tracing::info!(path = %path.display(), "tightened the permissions of a secret file"),
			Err(e) => tracing::warn!(path = %path.display(), error = %e, "a secret file is readable by others"),
		}
	}
}

#[cfg(all(test, unix))]
mod tests {
	use super::*;
	use crate::config::Config;
	use crate::crypto::Identity;
	use std::os::unix::fs::PermissionsExt;
	use std::path::PathBuf;

	fn dir(name: &str, mode: u32) -> PathBuf {
		let d = std::env::temp_dir().join(format!("pulsar-secret-{name}-{}", std::process::id()));
		let _ = std::fs::remove_dir_all(&d);
		std::fs::create_dir_all(&d).unwrap();
		chmod(&d, mode);
		d
	}

	fn chmod(p: &Path, mode: u32) {
		std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
	}

	fn mode(p: &Path) -> u32 {
		std::fs::metadata(p).unwrap().permissions().mode() & 0o777
	}

	/// The three files, as a first start creates them.
	fn create(d: &Path) -> [PathBuf; 3] {
		let key = d.join("identity.key");
		Identity::load_or_create(&key);
		let cfg = d.join("config.json");
		Config::default().save(&cfg).unwrap();
		[Identity::pq_path(&key), key, cfg]
	}

	fn load(d: &Path) {
		Identity::load_or_create(d.join("identity.key"));
		Config::load(d.join("config.json"));
	}

	#[test]
	fn secret_files_are_private_and_old_ones_are_tightened() {
		let d = dir("own", 0o755);
		let files = create(&d);
		let before = files.each_ref().map(|f| std::fs::read(f).unwrap());
		for f in &files {
			assert_eq!(mode(f), 0o600, "{}", f.display());
			chmod(f, 0o644);
		}
		load(&d);
		for (f, b) in files.iter().zip(before) {
			assert_eq!(mode(f), 0o600, "{}", f.display());
			assert_eq!(std::fs::read(f).unwrap(), b, "content unchanged");
		}
		// Saving over a wide file, and over a temp file that a crash left behind.
		chmod(&files[2], 0o666);
		let tmp = d.join(format!("config.json.{}.tmp", std::process::id()));
		std::fs::write(&tmp, "x").unwrap();
		chmod(&tmp, 0o666);
		Config::default().save(&files[2]).unwrap();
		assert_eq!(mode(&files[2]), 0o600);
		assert!(!tmp.exists());
		// A mode that is stricter already stays.
		chmod(&files[1], 0o400);
		load(&d);
		assert_eq!(mode(&files[1]), 0o400);
		let _ = std::fs::remove_dir_all(&d);
	}

	#[test]
	fn a_group_shared_folder_keeps_group_access() {
		let d = dir("shared", 0o2770);
		let files = create(&d);
		for f in &files {
			assert_eq!(mode(f), 0o660, "{}", f.display());
			chmod(f, 0o664);
		}
		load(&d);
		for f in &files {
			assert_eq!(mode(f), 0o660, "{}", f.display());
		}
		let _ = std::fs::remove_dir_all(&d);
		// Setgid alone is not enough: this folder is open to everybody.
		let d = dir("open", 0o2775);
		assert_eq!(mode(&create(&d)[2]), 0o600);
		let _ = std::fs::remove_dir_all(&d);
	}
}
