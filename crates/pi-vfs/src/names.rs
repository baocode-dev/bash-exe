//! File names POSIX allows and Windows does not.
//!
//! Cygwin, MSYS2 (Git Bash) and WSL keep a character no Windows name can have
//! (`: * ? " < > |`, a control character, a dot or space at the end) as the
//! private-use character U+F000 above it, and this does the same, so that all
//! of them see each other's files by the names they were given.
//!
//! Git Bash leaves a dot or space at the end of a name as it is, where hardly
//! any Windows program can open or delete the file. Those that are there are
//! found, through a verbatim path (`\\?\`); new ones are kept aside.
//!
//! Win32 also takes a few names for devices wherever they stand (`aux`,
//! `con.txt`, `nul`). The files that have such names all the same (Git Bash
//! and WSL make them) are reached through a verbatim path (`\\?\`). A new one
//! is refused: hardly any Windows program could open or delete it, and the
//! device would swallow what is written.
//!
//! Every host call takes its path from here: [`file`] for what is there,
//! [`to_open`] to open, [`to_create`] for a new name; [`from_host`] reads a
//! name back. Off Windows they all return what they are given.

use std::{
	borrow::Cow,
	ffi::{OsStr, OsString},
	io,
	path::{Path, PathBuf},
};

/// The host's spelling of `path`, whatever is there.
pub fn file(path: &Path) -> Cow<'_, Path> {
	#[cfg(windows)]
	return windows::file(path);
	#[cfg(not(windows))]
	Cow::Borrowed(path)
}

/// The host's spelling of `path` to open, `creating` the file when it is
/// missing. The names of devices that are of use (`nul`, `com1`, `lpt1`) open
/// the device, as everywhere on Windows.
pub fn to_open(path: &Path, creating: bool) -> io::Result<Cow<'_, Path>> {
	#[cfg(windows)]
	return windows::to_open(path, creating);
	#[cfg(not(windows))]
	{
		let _ = creating;
		Ok(Cow::Borrowed(path))
	}
}

/// The host's spelling of `path`, where something is about to be made; fails
/// for a name Windows reserves.
pub fn to_create(path: &Path) -> io::Result<Cow<'_, Path>> {
	#[cfg(windows)]
	return windows::to_create(path);
	#[cfg(not(windows))]
	Ok(Cow::Borrowed(path))
}

/// The host's spelling of a link's `target`, which stays relative.
pub fn target(target: &Path) -> Cow<'_, Path> {
	#[cfg(windows)]
	return windows::spelled(target);
	#[cfg(not(windows))]
	Cow::Borrowed(target)
}

/// The path the host spells `path`: one that is verbatim only for its names
/// ([`file`]) as it would be given.
pub fn from_host(path: PathBuf) -> PathBuf {
	let name = from_host_name(path.into_os_string());
	#[cfg(windows)]
	if let Some(given) = windows::without_verbatim(&name) {
		return given;
	}
	name.into()
}

/// The name the host spells `name`.
pub fn from_host_name(name: OsString) -> OsString {
	if cfg!(windows)
		&& name.as_encoded_bytes().contains(&PRIVATE_LEAD)
		&& let Some(text) = name.to_str()
	{
		return text.chars().map(char_from_host).collect::<String>().into();
	}
	name
}

/// The first byte of U+F000 to U+FFFF in UTF-8.
const PRIVATE_LEAD: u8 = 0xef;

/// The character a host name's `c` stands for.
pub const fn char_from_host(c: char) -> char {
	match c as u32 {
		code @ 0xf001..=0xf07f if is_kept_aside((code & 0x7f) as u8 as char) => {
			(code & 0x7f) as u8 as char
		},
		_ => c,
	}
}

/// The UTF-16 unit a host name's `unit` stands for.
pub const fn unit_from_host(unit: u16) -> u16 {
	match unit {
		0xf001..=0xf07f if is_kept_aside((unit & 0x7f) as u8 as char) => unit & 0x7f,
		_ => unit,
	}
}

/// Whether some name keeps `c` as a private-use character.
const fn is_kept_aside(c: char) -> bool {
	is_refused(c) || matches!(c, '.' | ' ')
}

/// Whether no Windows name can have `c`.
const fn is_refused(c: char) -> bool {
	matches!(c, '\x01'..='\x1f' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
}

/// The private-use character that stands for `c`.
const fn kept_aside(c: char) -> char {
	match char::from_u32(0xf000 + c as u32) {
		Some(kept) => kept,
		None => c,
	}
}

/// `part`, one component, with the characters no name can have kept aside but
/// a dot or space at its end left, as Git Bash spells it; `None` for a part
/// that does not end in one.
pub fn bare_component(part: &str) -> Option<String> {
	let ends = part.ends_with(['.', ' ']) && !matches!(part, "." | "..");
	ends.then(|| {
		part
			.chars()
			.map(|c| if is_refused(c) { kept_aside(c) } else { c })
			.collect()
	})
}

/// `part`, one component, as the host spells it; `None` when that is the
/// same.
pub fn component(part: &str) -> Option<String> {
	let body = part.trim_end_matches(['.', ' ']);
	if body.is_empty() && matches!(part, "" | "." | "..") {
		return None;
	}
	if body.len() == part.len() && !part.contains(is_refused) {
		return None;
	}
	let mut out = String::with_capacity(part.len() + 8);
	out.extend(
		body
			.chars()
			.map(|c| if is_refused(c) { kept_aside(c) } else { c }),
	);
	out.extend(part[body.len()..].chars().map(kept_aside));
	Some(out)
}

/// A name Win32 takes for a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(any(windows, test)), allow(dead_code, reason = "Windows' names"))]
enum Reserved {
	/// One worth opening: `nul`, `com1`, `lpt1`.
	Device,
	/// One that only stands in the way: `aux`, `con`, `prn`, or any with an
	/// extension.
	Name,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code, reason = "Windows' names"))]
fn reserved(part: &[u8]) -> Option<Reserved> {
	let stem = part
		.split(|&b| b == b'.')
		.next()
		.unwrap_or(part)
		.trim_ascii_end();
	let is = |name: &[u8]| stem.eq_ignore_ascii_case(name);
	let numbered = matches!(stem, [_, _, _, b'1'..=b'9'])
		&& (stem[..3].eq_ignore_ascii_case(b"com") || stem[..3].eq_ignore_ascii_case(b"lpt"));
	if is(b"nul") || numbered {
		return Some(if stem.len() == part.len() {
			Reserved::Device
		} else {
			Reserved::Name
		});
	}
	(is(b"aux") || is(b"con") || is(b"prn")).then_some(Reserved::Name)
}

#[cfg(windows)]
mod windows {
	use super::*;
	use crate::posix::{is_separator, root_len};

	/// Whether `path` goes to the system as it is: verbatim (`\\?\`), a device
	/// (`\\.\`), or `NUL` alone, what `/dev/null` is given as.
	fn is_final(bytes: &[u8]) -> bool {
		matches!(bytes, [a, b, b'?' | b'.', c, ..] if is_separator(*a) && is_separator(*b) && is_separator(*c))
			|| bytes == b"NUL"
	}

	/// `path` with the characters its components cannot have kept aside.
	pub(super) fn spelled(path: &Path) -> Cow<'_, Path> {
		let bytes = path.as_os_str().as_encoded_bytes();
		if is_final(bytes) {
			return Cow::Borrowed(path);
		}
		let root = root_len(bytes);
		// Nearly every path is plain: no refused character, and no component
		// that ends in a dot or a space (`.` and `..` do, and are left).
		let mut before = b'/';
		let plain = bytes[root..].iter().all(|&b| {
			let ends = is_separator(b) && matches!(before, b'.' | b' ');
			before = b;
			!ends && !(b < 0x80 && is_refused(b as char))
		}) && !matches!(before, b'.' | b' ');
		if plain {
			return Cow::Borrowed(path);
		}
		let Some(text) = path.to_str() else {
			return Cow::Borrowed(path);
		};
		let mut out = text[..root].to_owned();
		let mut changed = false;
		for part in text[root..].split_inclusive(['/', '\\']) {
			let name = part.trim_end_matches(['/', '\\']);
			match component(name) {
				Some(host) => {
					changed = true;
					out.push_str(&host);
				},
				None => out.push_str(name),
			}
			out.push_str(&part[name.len()..]);
		}
		if changed {
			Cow::Owned(out.into())
		} else {
			Cow::Borrowed(path)
		}
	}

	/// [`spelled`], but through the names that end in a dot or a space on the
	/// disk itself where there are any.
	fn found(path: &Path) -> Cow<'_, Path> {
		let spelled = spelled(path);
		if matches!(spelled, Cow::Owned(_))
			&& let Some(there) = with_bare_ends(path)
		{
			return Cow::Owned(there);
		}
		spelled
	}

	fn with_bare_ends(path: &Path) -> Option<PathBuf> {
		let ends = |part: &str| bare_component(part).is_some();
		if !path.to_str()?.split(['/', '\\']).any(ends) {
			return None;
		}
		let mut found = false;
		let mut out = PathBuf::new();
		for part in verbatim(path).ok()?.components() {
			let std::path::Component::Normal(name) = part else {
				out.push(part);
				continue;
			};
			let name = name.to_str()?;
			if let Some(bare) = bare_component(name).map(|bare| out.join(bare))
				&& std::fs::symlink_metadata(&bare).is_ok()
			{
				found = true;
				out = bare;
			} else {
				out.push(component(name).as_deref().unwrap_or(name));
			}
		}
		found.then_some(out)
	}

	/// The path `name` is given as, when it is verbatim only because of its
	/// names.
	pub(super) fn without_verbatim(name: &OsStr) -> Option<PathBuf> {
		let rest = name.to_str()?.strip_prefix(r"\\?\")?;
		let given = PathBuf::from(match rest.strip_prefix(r"UNC\") {
			Some(share) => format!(r"\\{share}"),
			None => rest.to_owned(),
		});
		let needed = matches!(file(&given), Cow::Owned(_));
		needed.then_some(given)
	}

	/// Where the last component of `path` that Win32 takes for a device ends,
	/// and what it is.
	fn last_reserved(bytes: &[u8]) -> Option<(usize, Reserved)> {
		if is_final(bytes) {
			return None;
		}
		let mut end = bytes.len();
		let root = root_len(bytes);
		loop {
			let start = bytes[root..end]
				.iter()
				.rposition(|&b| is_separator(b))
				.map_or(root, |at| root + at + 1);
			if let Some(kind) = reserved(&bytes[start..end]) {
				return Some((end, kind));
			}
			if start == root {
				return None;
			}
			end = start - 1;
		}
	}

	/// `path`, which has a reserved name, spelled so that Win32 takes it for
	/// a file.
	fn verbatim(path: &Path) -> io::Result<PathBuf> {
		let absolute = if path.is_absolute() {
			path.to_path_buf()
		} else {
			std::env::current_dir()?.join(path)
		};
		let mut out = PathBuf::new();
		for part in absolute.components() {
			use std::path::{Component, Prefix};
			match part {
				Component::Prefix(prefix) => out.push(match prefix.kind() {
					Prefix::Disk(letter) => format!(r"\\?\{}:", char::from(letter)).into(),
					Prefix::UNC(server, share) => {
						let mut unc = OsString::from(r"\\?\UNC\");
						unc.push(server);
						unc.push(r"\");
						unc.push(share);
						unc
					},
					_ => prefix.as_os_str().to_owned(),
				}),
				Component::RootDir => out.push(r"\"),
				Component::CurDir => {},
				Component::ParentDir => {
					out.pop();
				},
				Component::Normal(name) => out.push(name),
			}
		}
		Ok(out)
	}

	pub(super) fn file(path: &Path) -> Cow<'_, Path> {
		let path = found(path);
		if last_reserved(path.as_os_str().as_encoded_bytes()).is_some()
			&& let Ok(verbatim) = verbatim(&path)
		{
			return Cow::Owned(verbatim);
		}
		path
	}

	pub(super) fn to_open(path: &Path, creating: bool) -> io::Result<Cow<'_, Path>> {
		let bytes = path.as_os_str().as_encoded_bytes();
		if let Some((end, Reserved::Device)) = last_reserved(bytes)
			&& end == bytes.len()
		{
			let name = bytes.rsplit(|&b| is_separator(b)).next().unwrap_or(bytes);
			return Ok(Cow::Owned(format!(r"\\.\{}", String::from_utf8_lossy(name)).into()));
		}
		if creating {
			to_create(path)
		} else {
			Ok(file(path))
		}
	}

	pub(super) fn to_create(path: &Path) -> io::Result<Cow<'_, Path>> {
		let path = found(path);
		let Some((end, _)) = last_reserved(path.as_os_str().as_encoded_bytes()) else {
			return Ok(path);
		};
		let text = path.to_string_lossy();
		let there = text.get(..end).is_some_and(|named| {
			verbatim(Path::new(named)).is_ok_and(|named| std::fs::symlink_metadata(named).is_ok())
		});
		if !there {
			return Err(io::Error::new(
				io::ErrorKind::InvalidFilename,
				"Windows reserves this name for a device",
			));
		}
		verbatim(&path).map(Cow::Owned)
	}

	/// Whether opening `path` opens a device by its reserved name.
	pub fn is_device(path: &Path) -> bool {
		let bytes = path.as_os_str().as_encoded_bytes();
		matches!(last_reserved(bytes), Some((end, Reserved::Device)) if end == bytes.len())
	}
}

#[cfg(windows)]
pub(crate) use windows::is_device;

/// Whether `path` is the null device's, as `/dev/null` is given.
pub fn is_null_device(path: &Path) -> bool {
	let name: &OsStr = path.as_os_str();
	cfg!(windows)
		&& (name == "NUL"
			|| name.eq_ignore_ascii_case(r"\\.\NUL")
			|| name.eq_ignore_ascii_case("//./NUL"))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn components_keep_aside_what_windows_refuses() {
		for name in ["a", "a.b", ".", "..", "", ".git", "a b", "目录", "a\u{f03a}b"] {
			assert_eq!(component(name), None, "{name:?}");
		}
		for (name, host) in [
			("a:b", "a\u{f03a}b"),
			("q?", "q\u{f03f}"),
			("dot.", "dot\u{f02e}"),
			("...", "\u{f02e}\u{f02e}\u{f02e}"),
			("a. .", "a\u{f02e}\u{f020}\u{f02e}"),
			(" a ", " a\u{f020}"),
			("\t", "\u{f009}"),
		] {
			assert_eq!(component(name).as_deref(), Some(host), "{name:?}");
			assert_eq!(host.chars().map(char_from_host).collect::<String>(), name);
		}
	}

	#[test]
	fn reserved_names_are_known_with_and_without_an_extension() {
		for (name, kind) in [
			("nul", Some(Reserved::Device)),
			("NUL", Some(Reserved::Device)),
			("com1", Some(Reserved::Device)),
			("nul.txt", Some(Reserved::Name)),
			("Aux", Some(Reserved::Name)),
			("con.tar.gz", Some(Reserved::Name)),
			("null", None),
			("com10", None),
			("com0", None),
			("auxiliary", None),
			("conf", None),
			(".nul", None),
		] {
			assert_eq!(reserved(name.as_bytes()), kind, "{name}");
		}
	}

	#[cfg(windows)]
	#[test]
	fn paths_are_respelled_only_where_they_must_be() {
		for path in
			[r"C:\a\b", "C:/a/../b", "a/./b", "/a", r"\\?\C:\a?", r"\\.\NUL", "NUL", r"\\srv\s\a"]
		{
			assert!(matches!(file(Path::new(path)), Cow::Borrowed(_)), "{path}");
		}
		assert_eq!(file(Path::new("C:/a:b/c?")), Path::new("C:/a\u{f03a}b/c\u{f03f}"));
		assert_eq!(file(Path::new("C:/x/../aux")).as_os_str(), r"\\?\C:\aux");
		assert_eq!(file(Path::new("//srv/s/nul/a")).as_os_str(), r"\\?\UNC\srv\s\nul\a");
		assert_eq!(to_open(Path::new("C:/x/nul"), true).unwrap().as_os_str(), r"\\.\nul");
		assert!(to_create(Path::new("C:/no such/aux.c")).is_err());
	}

	#[cfg(windows)]
	#[test]
	fn names_that_end_in_a_dot_on_the_disk_are_found() {
		let dir = std::env::temp_dir().join(format!("names-{}", std::process::id()));
		let raw = |rest: &str| PathBuf::from(format!(r"\\?\{}\{rest}", dir.display()));
		std::fs::create_dir_all(raw("d.")).unwrap();
		std::fs::write(raw("d.\\f "), "x").unwrap();
		for given in ["d.", "d./f ", "./d./../d./f "] {
			assert!(file(&dir.join(given)).exists(), "{given}");
			assert!(to_create(&dir.join(given)).unwrap().exists(), "{given}");
		}
		assert_eq!(from_host(raw("d.\\f ")), dir.join(r"d.\f "));
		// A new one is kept aside, in such a folder too.
		assert_eq!(to_create(&dir.join("new.")).unwrap(), dir.join("new\u{f02e}"));
		assert_eq!(to_create(&dir.join("d./new.")).unwrap(), raw("d.\\new\u{f02e}"));
		// A path that is verbatim for no such reason stays so.
		assert_eq!(from_host(raw("plain")), raw("plain"));
		std::fs::remove_dir_all(raw("")).unwrap();
	}
}
