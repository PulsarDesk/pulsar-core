//! Names that come from the other device. A received path is only ever a list of plain names below
//! the target folder; what a file system here cannot hold is replaced, what tries to leave the
//! folder ends the transfer.

use std::path::Path;

/// What the target file system cannot take.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rules {
	/// `<>:"|?*`, trailing dots / spaces and device names (Windows, and FAT / exFAT anywhere).
	pub windows: bool,
}

/// Deeper paths are refused.
const DEPTH_MAX: usize = 100;
/// Longest name kept, in bytes: file systems take 255 bytes or UTF-16 units; room for a number.
const NAME_MAX: usize = 240;

/// The names of a received path, or `None` for one that no honest sender makes: absolute, `.` or
/// `..`, an empty name, NUL, too deep.
pub fn split(path: &str) -> Option<Vec<&str>> {
	let names: Vec<&str> = path.split('/').collect();
	let bad = |n: &&str| n.is_empty() || *n == "." || *n == ".." || n.contains('\0');
	(names.len() <= DEPTH_MAX && !names.iter().any(bad)).then_some(names)
}

/// A name the target can hold, always one plain component.
pub fn local_name(name: &str, rules: Rules) -> String {
	let mut out: String = name
		.chars()
		.map(|c| match c {
			'/' | '\\' => '_',
			c if c.is_control() => '_',
			'<' | '>' | ':' | '"' | '|' | '?' | '*' if rules.windows => '_',
			c => c,
		})
		.collect();
	if rules.windows {
		// Windows drops these silently: another name would be opened.
		let keep = out.trim_end_matches(['.', ' ']).len();
		let cut = out[keep..].chars().count();
		out.truncate(keep);
		out.extend(std::iter::repeat_n('_', cut));
		if is_device(&out) {
			out.insert(0, '_');
		}
	}
	if out.is_empty() || out == "." || out == ".." {
		out = "_".into();
	}
	shorten(&out)
}

/// `CON`, `nul.txt`, `COM1 .x`: a device whatever the folder and the extension.
fn is_device(name: &str) -> bool {
	let stem = name
		.split('.')
		.next()
		.unwrap_or(name)
		.trim_end()
		.to_uppercase();
	if matches!(
		stem.as_str(),
		"CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
	) {
		return true;
	}
	let Some(n) = stem
		.strip_prefix("COM")
		.or_else(|| stem.strip_prefix("LPT"))
	else {
		return false;
	};
	let mut c = n.chars();
	matches!(
		(c.next(), c.next()),
		(Some('0'..='9' | '¹' | '²' | '³'), None)
	)
}

/// A long name keeps its start and its extension; a checksum keeps two such names apart.
pub fn shorten(name: &str) -> String {
	if name.len() <= NAME_MAX {
		return name.into();
	}
	let (stem, ext) = split_ext(name);
	let ext = if ext.len() <= 16 { ext } else { "" };
	let tag = format!("~{:08x}", hash(&[name.as_bytes()]) as u32);
	let mut end = (NAME_MAX - ext.len() - tag.len()).min(stem.len());
	while !stem.is_char_boundary(end) {
		end -= 1;
	}
	format!("{}{tag}{ext}", &stem[..end])
}

/// `a.tar.gz` -> `a.tar`, `.gz`; `.profile` -> `.profile`, nothing.
fn split_ext(name: &str) -> (&str, &str) {
	match name.rfind('.') {
		Some(i) if i > 0 => name.split_at(i),
		_ => (name, ""),
	}
}

/// `name (n).ext`, for a name that is taken.
pub fn numbered(name: &str, n: u32, dir: bool) -> String {
	let (stem, ext) = if dir { (name, "") } else { split_ext(name) };
	format!("{stem} ({n}){ext}")
}

/// 64 bits of SHA-256 over the parts, each with its length.
pub fn hash(parts: &[&[u8]]) -> u64 {
	use sha2::{Digest, Sha256};
	let mut h = Sha256::new();
	for p in parts {
		h.update((p.len() as u64).to_be_bytes());
		h.update(p);
	}
	let d = h.finalize();
	u64::from_be_bytes(d[..8].try_into().expect("32 bytes"))
}

/// Ask the file system of `dir` which names it takes: a FAT / exFAT stick on Linux or a console has
/// Windows' rules.
pub fn probe(dir: &Path) -> Rules {
	if cfg!(windows) {
		return Rules { windows: true };
	}
	let name = format!(".pulsar-{:016x}:?", rand::random::<u64>());
	let path = dir.join(name);
	let made = std::fs::File::options()
		.write(true)
		.create_new(true)
		.open(&path);
	let windows = matches!(&made, Err(e) if !matches!(e.kind(), std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::StorageFull));
	if made.is_ok() {
		let _ = std::fs::remove_file(&path);
	}
	Rules { windows }
}

#[cfg(test)]
mod tests {
	use super::*;

	const WIN: Rules = Rules { windows: true };
	const UNIX: Rules = Rules { windows: false };

	#[test]
	fn hostile_paths_are_refused() {
		for p in [
			"",
			"/",
			"/etc/passwd",
			"a//b",
			"a/",
			"../x",
			"a/../../x",
			"a/./b",
			"..",
			"a\0b",
			"//srv/share/x",
		] {
			assert_eq!(split(p), None, "{p:?}");
		}
		assert!(split(&vec!["d"; 101].join("/")).is_none());
		assert_eq!(split("a/b c/ü.txt"), Some(vec!["a", "b c", "ü.txt"]));
		assert_eq!(split("..."), Some(vec!["..."]));
	}

	#[test]
	fn every_local_name_is_one_plain_component() {
		use std::path::Component;
		for n in [
			"C:\\Windows\\x",
			"\\\\srv\\share",
			"..\\..\\x",
			"C:evil",
			"a:stream",
			"x\r\ny",
			"...",
			"..",
			".",
			"",
			" ",
			"con",
		] {
			for r in [WIN, UNIX] {
				// `probe` never finds the other rules on Windows.
				if cfg!(windows) && !r.windows {
					continue;
				}
				let l = local_name(n, r);
				let c: Vec<_> = Path::new(&l).components().collect();
				assert!(matches!(c[..], [Component::Normal(_)]), "{n:?} -> {l:?}");
				assert!(!l.contains(['\\', '/', '\n']), "{l:?}");
				assert!(!r.windows || !l.contains(':'), "{l:?}");
			}
		}
	}

	#[test]
	fn windows_names() {
		for (n, want) in [
			("CON", "_CON"),
			("nul.txt", "_nul.txt"),
			("Com1.tar.gz", "_Com1.tar.gz"),
			("LPT³", "_LPT³"),
			("aux .c", "_aux .c"),
			("COM10", "COM10"),
			("console", "console"),
			("a.", "a_"),
			("a. .", "a___"),
			("what?.txt", "what_.txt"),
			("Straße 😀.pak", "Straße 😀.pak"),
		] {
			assert_eq!(local_name(n, WIN), want);
		}
		// Ordinary names elsewhere.
		for n in ["CON", "a.", "what?.txt", "a:b"] {
			assert_eq!(local_name(n, UNIX), n);
		}
	}

	#[test]
	fn long_names_stay_apart_and_keep_the_extension() {
		let a = format!("{}1.pak", "ü".repeat(200));
		let b = format!("{}2.pak", "ü".repeat(200));
		let (x, y) = (local_name(&a, UNIX), local_name(&b, UNIX));
		assert!(
			x.len() <= NAME_MAX && x.ends_with(".pak") && x != y,
			"{x} {y}"
		);
		let no_ext = local_name(&"x".repeat(999), WIN);
		assert_eq!(no_ext.len(), NAME_MAX);
	}

	#[test]
	fn numbers_go_before_the_extension() {
		assert_eq!(numbered("a.tar.gz", 1, false), "a.tar (1).gz");
		assert_eq!(numbered(".profile", 2, false), ".profile (2)");
		assert_eq!(numbered("Game v1.5", 1, true), "Game v1.5 (1)");
	}
}
