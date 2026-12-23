//! Windows as the POSIX system a shell and its tools expect: the one place
//! that knows how paths, errors, modes and line ends differ.
//!
//! The engine and every utility come here instead of deciding for themselves
//! what separates a path or what a failure is called. Elsewhere the functions
//! are the plain POSIX rules.

use std::{borrow::Cow, io};

use crate::path::msys_drive;

/// Whether `byte` separates path components: `/`, on Windows `\` too.
pub const fn is_separator(byte: u8) -> bool {
	byte == b'/' || (cfg!(windows) && byte == b'\\')
}

/// The length of the root of `path`, 0 when it is relative: `/`; on Windows
/// also `C:/`, `C:` (the drive's current directory) and `//server/share/`.
pub fn root_len(path: &[u8]) -> usize {
	if cfg!(windows) {
		if let [drive, b':', rest @ ..] = path
			&& drive.is_ascii_alphabetic()
		{
			return 2 + usize::from(rest.first().copied().is_some_and(is_separator));
		}
		if let [a, b, rest @ ..] = path
			&& is_separator(*a)
			&& is_separator(*b)
			&& rest.first().is_some_and(|&c| !is_separator(c))
		{
			let part = |from: usize| {
				let end = rest[from..].iter().position(|&c| is_separator(c));
				end.map_or(rest.len(), |at| from + at + 1)
			};
			return 2 + part(part(0));
		}
	}
	usize::from(path.first().copied().is_some_and(is_separator))
}

/// `path` without the separators at its end; a root keeps its own.
pub fn trim_end(path: &[u8]) -> &[u8] {
	let root = root_len(path);
	let end = path
		.iter()
		.rposition(|&b| !is_separator(b))
		.map_or(0, |last| last + 1);
	&path[..end.max(root)]
}

/// The part of `path` that names no file: [`root_len`], but of
/// `//server/share` only the `//`, as the two are names to `dirname` and
/// `basename`; and what is left without the separators at its end.
fn split_root(path: &[u8]) -> (usize, &[u8]) {
	let double = cfg!(windows) && path.iter().take_while(|&&b| is_separator(b)).count() == 2;
	let root = if double { 2 } else { root_len(path) };
	let end = path
		.iter()
		.rposition(|&b| !is_separator(b))
		.map_or(0, |last| last + 1);
	(root, &path[..end.max(root)])
}

/// POSIX `dirname`, on the spelling alone.
pub fn dirname(path: &[u8]) -> &[u8] {
	let (root, named) = split_root(path);
	match named[root..].iter().rposition(|&b| is_separator(b)) {
		Some(at) => {
			let dir = &path[..root + at];
			let end = dir
				.iter()
				.rposition(|&b| !is_separator(b))
				.map_or(0, |last| last + 1);
			&dir[..end.max(root)]
		},
		None if root == 0 => b".",
		None => &path[..root],
	}
}

/// POSIX `basename`, on the spelling alone: a root is its own.
pub fn basename(path: &[u8]) -> &[u8] {
	let (root, named) = split_root(path);
	let named = &named[root..];
	if named.is_empty() {
		return &path[..root];
	}
	let start = named
		.iter()
		.rposition(|&b| is_separator(b))
		.map_or(0, |at| at + 1);
	&named[start..]
}

/// Whether `path` ends in `.` or `..`, or is a bare `C:`: a directory the
/// caller is in or under, which `rm` must refuse.
pub fn names_current_or_parent(path: &[u8]) -> bool {
	let bare_drive = path.len() == 2 && root_len(path) == 2;
	bare_drive || matches!(basename(path), b"." | b"..")
}

/// What a POSIX path that Windows has under another name stands for, with `/`
/// separators: `/c/x` and `/mnt/c/x` are `C:/x`, `/tmp/x` is in `temp_dir`,
/// `/dev/null` is `NUL`, `/etc` and the network tables in it are the
/// system's own (`/etc/hosts`), as in Git Bash; for `/proc` see
/// `crate::proc`. `None` for any other path, and
/// for one that leaves `/tmp` through `..`.
pub fn alias(path: &[u8], temp_dir: impl FnOnce() -> String) -> Option<Vec<u8>> {
	if path == b"/dev/null" {
		return Some(b"NUL".to_vec());
	}
	if let Some(name) = path.strip_prefix(b"/etc") {
		let name: &[u8] = match name {
			b"" | b"/" => b"",
			b"/hosts" => b"/hosts",
			b"/networks" => b"/networks",
			b"/protocols" => b"/protocol",
			b"/services" => b"/services",
			_ => return None,
		};
		let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:/Windows".to_owned());
		let folder = format!("{}/System32/drivers/etc", root.replace('\\', "/"));
		return Some([folder.as_bytes(), name].concat());
	}
	#[cfg(windows)]
	if let Some(path) = crate::proc::alias(path) {
		return Some(path);
	}
	// Windows would take the directory last used on the drive.
	if let &[letter, b':'] = path
		&& letter.is_ascii_alphabetic()
	{
		return Some(vec![letter, b':', b'/']);
	}
	if let Some((letter, tail)) = msys_drive(path) {
		return Some([&[letter, b':', b'/'], tail].concat());
	}
	let inner = path.strip_prefix(b"/tmp")?;
	if inner.first().is_some_and(|&b| !is_separator(b)) {
		return None;
	}
	let mut depth = 0_usize;
	for name in inner.split(|&b| is_separator(b)) {
		match name {
			b"" | b"." => {},
			b".." => depth = depth.checked_sub(1)?,
			_ => depth += 1,
		}
	}
	let mut out = temp_dir().replace('\\', "/").into_bytes();
	out.truncate(trim_end(&out).len());
	out.extend_from_slice(inner);
	Some(out)
}

/// The POSIX text and kind of Windows error `code`; `None` for one without a
/// POSIX counterpart, and for a cancellation, which callers look for.
const fn windows_error(code: u32) -> Option<(io::ErrorKind, &'static str)> {
	use io::ErrorKind as K;
	Some(match code {
		// File, path, share or volume not found; a name no file can have; a
		// file being deleted.
		2 | 3 | 15 | 53 | 67 | 123 | 161 | 303 => (K::NotFound, "No such file or directory"),
		4 => (K::Other, "Too many open files"),
		5 => (K::PermissionDenied, "Permission denied"),
		8 | 14 => (K::OutOfMemory, "Cannot allocate memory"),
		17 => (K::CrossesDevices, "Invalid cross-device link"),
		19 => (K::ReadOnlyFilesystem, "Read-only file system"),
		21 => (K::Other, "No medium found"),
		// Sharing and lock violations, a mapped file.
		32 | 33 | 1224 => (K::ResourceBusy, "Device or resource busy (another program has it open)"),
		39 | 112 => (K::StorageFull, "No space left on device"),
		80 | 183 => (K::AlreadyExists, "File exists"),
		87 => (K::InvalidInput, "Invalid argument"),
		109 | 232 | 233 => (K::BrokenPipe, "Broken pipe"),
		145 => (K::DirectoryNotEmpty, "Directory not empty"),
		206 => (K::InvalidFilename, "File name too long"),
		267 => (K::NotADirectory, "Not a directory"),
		1142 => (K::TooManyLinks, "Too many links"),
		1314 => (K::PermissionDenied, "Operation not permitted"),
		1921 => (K::Other, "Too many levels of symbolic links"),
		4390 => (K::InvalidInput, "Invalid argument"),
		10051 => (K::NetworkUnreachable, "Network is unreachable"),
		10053 => (K::ConnectionAborted, "Software caused connection abort"),
		10054 => (K::ConnectionReset, "Connection reset by peer"),
		10060 => (K::TimedOut, "Connection timed out"),
		10061 => (K::ConnectionRefused, "Connection refused"),
		10065 => (K::HostUnreachable, "No route to host"),
		11001 | 11004 => (K::NotFound, "Name or service not known"),
		_ => return None,
	})
}

/// The POSIX `strerror` text of a Windows error, whatever the system's
/// language; `None` off Windows and for an error without one.
pub fn error_text(error: &io::Error) -> Option<&'static str> {
	if !cfg!(windows) {
		return None;
	}
	windows_error(error.raw_os_error()? as u32).map(|(_, text)| text)
}

/// `error` as POSIX has it: its text, and a kind callers can match. Off
/// Windows, and without a counterpart, it is returned as it is.
pub fn error(error: io::Error) -> io::Error {
	match error.raw_os_error() {
		Some(code) if cfg!(windows) => match windows_error(code as u32) {
			Some((kind, text)) => io::Error::new(kind, text),
			None => error,
		},
		_ => error,
	}
}

/// The error of opening `path`: Windows refuses access to a directory, where
/// POSIX says that it is one.
pub fn open_error(path: &std::path::Path, error: io::Error) -> io::Error {
	const ACCESS_DENIED: i32 = 5;
	if cfg!(windows) && error.raw_os_error() == Some(ACCESS_DENIED) && path.is_dir() {
		return crate::is_a_directory();
	}
	error
}

/// The permission bits of a Windows file, which has only a read-only
/// attribute (on a directory it means something else).
pub const fn permission_bits(dir: bool, symlink: bool, readonly: bool, program: bool) -> u32 {
	match (symlink, dir) {
		(true, _) => 0o777,
		(_, true) => 0o755,
		_ => (if readonly { 0o444 } else { 0o644 }) | (if program { 0o111 } else { 0 }),
	}
}

/// The extensions of programs (`PATHEXT`), without their dots.
#[cfg(windows)]
static PATHEXT: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
	let value = std::env::var("PATHEXT").unwrap_or_default();
	let listed: Vec<String> = value
		.split(';')
		.map(|entry| entry.trim().trim_start_matches('.').to_owned())
		.filter(|entry| !entry.is_empty())
		.collect();
	if listed.is_empty() {
		["com", "exe", "bat", "cmd"].map(str::to_owned).to_vec()
	} else {
		listed
	}
});
/// The program `path` names without its extension, as Windows' and Git Bash's
/// users do (`target/debug/tool` for `tool.exe`): only where no file has the
/// name itself.
#[cfg(windows)]
pub fn without_extension(path: &std::path::Path) -> Option<std::path::PathBuf> {
	let known = |ext: &std::ffi::OsStr| PATHEXT.iter().any(|known| ext.eq_ignore_ascii_case(known));
	if path.extension().is_some_and(known) || path.symlink_metadata().is_ok() {
		return None;
	}
	PATHEXT.iter().find_map(|ext| {
		let mut name = path.as_os_str().to_owned();
		name.push(".");
		name.push(ext.to_ascii_lowercase());
		let file = std::path::PathBuf::from(name);
		file.is_file().then_some(file)
	})
}

/// Whether Windows runs the file at `path` from a shell: its extension is one
/// `PATHEXT` lists, or it starts with `#!`.
#[cfg(windows)]
pub fn is_program(path: &std::path::Path) -> bool {
	use std::io::Read as _;

	if let Some(ext) = path.extension()
		&& PATHEXT.iter().any(|known| ext.eq_ignore_ascii_case(known))
	{
		return true;
	}
	let mut head = [0; 2];
	std::fs::File::open(path).is_ok_and(|mut file| file.read_exact(&mut head).is_ok())
		&& head == *b"#!"
}

/// `line`, read up to a `\n` that is no longer there, without the `\r` of a
/// Windows line end.
pub fn chop_cr(line: &[u8]) -> &[u8] {
	if cfg!(windows) {
		line.strip_suffix(b"\r").unwrap_or(line)
	} else {
		line
	}
}

/// `text` with each `\r\n` as `\n` on Windows.
pub fn unix_lines(text: &[u8]) -> Cow<'_, [u8]> {
	if !cfg!(windows) || !text.windows(2).any(|pair| pair == b"\r\n") {
		return Cow::Borrowed(text);
	}
	let mut out = Vec::with_capacity(text.len());
	for (at, &byte) in text.iter().enumerate() {
		if byte != b'\r' || text.get(at + 1) != Some(&b'\n') {
			out.push(byte);
		}
	}
	Cow::Owned(out)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn dirname_and_basename_split_as_posix_does() {
		for (path, dir, base) in [
			("", ".", ""),
			("a", ".", "a"),
			("a/", ".", "a"),
			("a/b", "a", "b"),
			("a//b//", "a", "b"),
			("a/.", "a", "."),
			("a/./b", "a/.", "b"),
			("/", "/", "/"),
			("/a", "/", "a"),
			("/a/b", "/a", "b"),
		] {
			assert_eq!(dirname(path.as_bytes()), dir.as_bytes(), "dirname {path}");
			assert_eq!(basename(path.as_bytes()), base.as_bytes(), "basename {path}");
		}
	}

	#[cfg(windows)]
	#[test]
	fn windows_spellings_split_too() {
		for (path, dir, base) in [
			(r"C:\a\b.txt", r"C:\a", "b.txt"),
			(r"C:\a", r"C:\", "a"),
			("C:/", "C:/", "C:/"),
			("C:/a", "C:/", "a"),
			("C:a", "C:", "a"),
			("C:", "C:", "C:"),
			(r"a\b/c", r"a\b", "c"),
			("//srv/share/x", "//srv/share", "x"),
			(r"\\srv\share\", r"\\srv", "share"),
			("//srv", "//", "srv"),
			("//", "//", "//"),
			("///a", "/", "a"),
		] {
			assert_eq!(dirname(path.as_bytes()), dir.as_bytes(), "dirname {path}");
			assert_eq!(basename(path.as_bytes()), base.as_bytes(), "basename {path}");
		}
	}

	/// Every spelling of up to five parts: `dirname` and `basename` never
	/// lose the name, and no spelling of `.` or `..` passes for a file.
	#[test]
	fn no_spelling_escapes_the_rules() {
		let parts: &[&str] = if cfg!(windows) {
			&["/", "\\", ".", "..", "a", "C:"]
		} else {
			&["/", ".", "..", "a"]
		};
		let mut spellings = vec![String::new()];
		for _ in 0..5 {
			let longer: Vec<String> = spellings
				.iter()
				.flat_map(|path| parts.iter().map(move |part| format!("{path}{part}")))
				.collect();
			for path in &longer {
				let bytes = path.as_bytes();
				let base = basename(bytes);
				assert!(!base.is_empty() && !dirname(bytes).is_empty(), "{path}");
				assert!(root_len(bytes) <= bytes.len(), "{path}");
				let last = path
					.split(|c| is_separator(c as u8))
					.rfind(|name| !name.is_empty());
				if root_len(bytes) <= 1 && matches!(last, Some("." | "..")) {
					assert!(names_current_or_parent(bytes), "{path}");
				}
			}
			spellings = longer;
		}
	}

	#[test]
	fn aliases_name_windows_paths() {
		let alias = |path: &str| {
			alias(path.as_bytes(), || r"D:\Temp\".to_owned()).map(|p| String::from_utf8(p).unwrap())
		};
		assert_eq!(alias("/c/x").as_deref(), Some("C:/x"));
		assert_eq!(alias("/mnt/d/x").as_deref(), Some("D:/x"));
		assert_eq!(alias("/tmp").as_deref(), Some("D:/Temp"));
		assert_eq!(alias("/tmp/a/../b").as_deref(), Some("D:/Temp/a/../b"));
		assert_eq!(alias("/dev/null").as_deref(), Some("NUL"));
		assert!(
			alias("/etc/protocols")
				.unwrap()
				.ends_with("/System32/drivers/etc/protocol")
		);
		for other in ["/etcx", "/etc/passwd", "/tmp/../x", "/tmpx", "/usr/bin", "tmp/x", "C:/x", ""] {
			assert_eq!(alias(other), None, "{other}");
		}
	}

	#[cfg(windows)]
	#[test]
	fn errors_read_as_posix_whatever_the_language() {
		let missing = error(std::fs::File::open("no such|file").unwrap_err());
		assert_eq!(missing.kind(), io::ErrorKind::NotFound);
		assert_eq!(missing.to_string(), "No such file or directory");
		let cancelled = error(crate::cancelled());
		assert!(crate::is_cancelled(&cancelled));
	}

	#[test]
	fn modes_and_line_ends() {
		assert_eq!(permission_bits(false, false, false, false), 0o644);
		assert_eq!(permission_bits(false, false, true, true), 0o555);
		assert_eq!(permission_bits(true, false, true, false), 0o755);
		let (line, text): (&[u8], &[u8]) = if cfg!(windows) {
			(b"a", b"a\n\rb\n")
		} else {
			(b"a\r", b"a\r\n\rb\r\n")
		};
		assert_eq!(chop_cr(b"a\r"), line);
		assert_eq!(&*unix_lines(b"a\r\n\rb\r\n"), text);
	}
}
