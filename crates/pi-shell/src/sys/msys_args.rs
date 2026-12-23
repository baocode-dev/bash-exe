//! The arguments of a Windows program as Git Bash (MSYS2) would pass them.
//!
//! Commands an agent writes on Windows are written for Git Bash, whose
//! runtime rewrites the arguments of every non-MSYS program it starts: a
//! POSIX path becomes a Windows one, and `//x` becomes `/x` (the way to pass
//! a `/x` switch through it). Passed as written, `git -C /c/repo` fails and
//! `cmd //c dir` opens an interactive `cmd`. This does the same for the
//! paths the shell itself understands ([`pi_vfs::msys_drive`], `/tmp`):
//!
//! - `/c/x/y` and `/mnt/c/x/y` → `C:/x/y`, `/c/` → `C:/`, when drive `C:`
//!   exists. A bare `/c` stays: a switch (`cmd /c`), as no Windows program
//!   takes a drive's root spelled that way.
//! - `/tmp` and `/tmp/x` → the temporary directory, `/` separated.
//! - `//x` → `/x`, when no other `/` follows (`//server/share` stays).
//! - `/dev/null` → `nul`.
//! - The value of `--name=PATH`, `name=PATH`, and of a one-letter option
//!   `-XPATH` (`-I/c/include`), converted as a whole argument is, and the file
//!   of `@PATH` (`curl -d @/c/x`, `-F f=@/c/x`).
//! - A `:`-separated list of such paths → `;`-separated. One with any other
//!   entry is none: `docker run -v /c/src:/app` gets `C:/src:/app`.
//!
//! Anything else is passed as written: Windows switches (`/s`, `/nologo`),
//! URLs, relative paths, and POSIX paths with nothing behind them here
//! (`/usr/bin`). So are, unlike in Git Bash, paths of another system: all of
//! `wsl`'s arguments, and `/tmp` and `/dev/null` in the command `ssh`,
//! `docker exec` and the like run there ([`Foreign`]). As in Git Bash,
//! `MSYS_NO_PATHCONV` (set, not empty) turns it off, and `MSYS2_ARG_CONV_EXCL`
//! lists `;`-separated prefixes of arguments to leave alone (`*` for all).

use std::borrow::Cow;

/// What converting needs to know of the system.
pub(crate) trait Paths {
	/// Whether drive `letter` (uppercase) exists.
	fn drive_exists(&self, letter: u8) -> bool;
	/// The temporary directory `/tmp` stands for, `/` separated, without a
	/// trailing `/`.
	fn temp_dir(&self) -> String;
}

/// The running system's drives and temporary directory.
pub(crate) struct System;

impl Paths for System {
	fn drive_exists(&self, letter: u8) -> bool {
		std::path::Path::new(&format!("{}:\\", char::from(letter))).exists()
	}

	fn temp_dir(&self) -> String {
		let dir = std::env::temp_dir().to_string_lossy().replace('\\', "/");
		dir.trim_end_matches('/').to_owned()
	}
}

/// Which arguments to leave alone, from the environment's
/// `MSYS_NO_PATHCONV` and `MSYS2_ARG_CONV_EXCL`.
pub(crate) struct Exclusions {
	all:      bool,
	prefixes: Vec<String>,
}

impl Exclusions {
	pub(crate) fn new(no_pathconv: Option<&str>, conv_excl: Option<&str>) -> Self {
		let conv_excl = conv_excl.unwrap_or_default();
		let all = no_pathconv.is_some_and(|value| !value.is_empty())
			|| conv_excl.split(';').any(|prefix| prefix == "*");
		let prefixes = conv_excl
			.split(';')
			.filter(|prefix| !prefix.is_empty() && *prefix != "*")
			.map(str::to_owned)
			.collect();
		Self { all, prefixes }
	}

	fn excludes(&self, arg: &str) -> bool {
		self.all
			|| self
				.prefixes
				.iter()
				.any(|prefix| arg.starts_with(prefix.as_str()))
	}
}

/// `arg` as Git Bash would pass it to a Windows program.
pub(crate) fn convert<'a>(
	arg: &'a str,
	paths: &dyn Paths,
	exclusions: &Exclusions,
) -> Cow<'a, str> {
	if !arg.contains('/') || exclusions.excludes(arg) {
		return Cow::Borrowed(arg);
	}
	if let Some(rest) = arg.strip_prefix("//") {
		if !rest.is_empty() && !rest.contains('/') {
			return Cow::Borrowed(&arg[1..]);
		}
		return Cow::Borrowed(arg);
	}
	if let Some(converted) = value(arg, paths) {
		return Cow::Owned(converted);
	}
	// `--name=PATH`, `name=PATH`.
	if let Some(eq) = arg.find('=') {
		let name = arg[..eq].trim_start_matches('-');
		let is_name = !name.is_empty()
			&& name
				.bytes()
				.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
		if is_name && let Some(path) = value(&arg[eq + 1..], paths) {
			return Cow::Owned(format!("{}{path}", &arg[..=eq]));
		}
		return Cow::Borrowed(arg);
	}
	// `-XPATH`.
	let bytes = arg.as_bytes();
	if bytes.len() > 2
		&& bytes[0] == b'-'
		&& bytes[1].is_ascii_alphabetic()
		&& matches!(bytes[2], b'/' | b'@')
		&& let Some(path) = value(&arg[2..], paths)
	{
		return Cow::Owned(format!("{}{path}", &arg[..2]));
	}
	Cow::Borrowed(arg)
}

/// `text` converted as a whole: `PATH`, `@PATH` or a list of paths.
fn value(text: &str, paths: &dyn Paths) -> Option<String> {
	if let Some(file) = text.strip_prefix('@') {
		return path(file, paths).map(|path| format!("@{path}"));
	}
	if text == "/dev/null" {
		return Some("nul".to_owned());
	}
	for separator in [':', ';'] {
		if text.contains(separator)
			&& let Some(entries) = text
				.split(separator)
				.map(|entry| path(entry, paths))
				.collect::<Option<Vec<_>>>()
		{
			return Some(entries.join(";"));
		}
	}
	path(text, paths)
}

/// Programs whose arguments are, in part, for another system.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Foreign {
	/// None of them: a Windows program.
	No,
	/// All of them: `wsl`.
	All,
	/// Those of the command it runs there, `/tmp` and `/dev/null` among
	/// them; drives are this system's still.
	Command,
}

impl Foreign {
	/// What `argv`, a run of the program named `argv[0]`, passes on.
	pub(crate) fn of<'a>(name: &str, mut args: impl Iterator<Item = &'a str>) -> Self {
		let mut runs = |words: &[&str]| args.by_ref().take(8).any(|arg| words.contains(&arg));
		match name.to_ascii_lowercase().trim_end_matches(".exe") {
			"wsl" => Self::All,
			"ssh" => Self::Command,
			"docker" | "podman" | "nerdctl" | "kubectl" if runs(&["exec", "run"]) => Self::Command,
			"adb" if runs(&["shell"]) => Self::Command,
			_ => Self::No,
		}
	}

	/// Whether `arg`, which follows `before`, is left as written. The value
	/// of an option (`-i /tmp/key`) is this system's, but `sh -c`'s.
	pub(crate) fn keeps(self, before: &str, arg: &str) -> bool {
		match self {
			Self::No => false,
			Self::All => true,
			Self::Command => {
				let theirs = arg == "/dev/null" || arg == "/tmp" || arg.starts_with("/tmp/");
				theirs && !arg.contains(':') && (!before.starts_with('-') || before == "-c")
			},
		}
	}
}

/// The value of variable `name` as Git Bash would pass it to a Windows
/// program: a POSIX path as a Windows one, a `:`-separated list of them
/// `;`-separated. None: as it is.
pub(crate) fn convert_value(
	name: &str,
	value: &str,
	paths: &dyn Paths,
	exclusions: &Exclusions,
) -> Option<String> {
	if !value.starts_with('/') || exclusions.excludes(&format!("{name}=")) {
		return None;
	}
	let converted: Option<Vec<String>> = value.split(':').map(|entry| path(entry, paths)).collect();
	converted.map(|entries| entries.join(";"))
}

/// The Windows spelling of the POSIX path `text`, or `None` when it is none
/// the shell knows (or a bare `/c`).
fn path(text: &str, paths: &dyn Paths) -> Option<String> {
	if !text.starts_with('/') || text.starts_with("//") {
		return None;
	}
	if let Some((letter, tail)) = pi_vfs::msys_drive(text.as_bytes()) {
		// `/c`: a switch. `/mnt/c` is a drive however written.
		let bare = text.len() == 2;
		if bare || !paths.drive_exists(letter) {
			return None;
		}
		// `tail` is a suffix of `text`, cut after an ASCII `/`.
		let tail = std::str::from_utf8(tail).ok()?;
		return Some(format!("{}:/{tail}", char::from(letter)));
	}
	let rest = text.strip_prefix("/tmp")?;
	if !(rest.is_empty() || rest.starts_with('/')) {
		return None;
	}
	Some(format!("{}{rest}", paths.temp_dir()))
}

#[cfg(test)]
mod tests {
	use super::*;

	struct Fake;

	impl Paths for Fake {
		fn drive_exists(&self, letter: u8) -> bool {
			matches!(letter, b'C' | b'D')
		}

		fn temp_dir(&self) -> String {
			"C:/Users/me/AppData/Local/Temp".to_owned()
		}
	}

	fn convert_all(arg: &str) -> String {
		convert(arg, &Fake, &Exclusions::new(None, None)).into_owned()
	}

	#[test]
	fn drive_paths_become_windows_paths() {
		assert_eq!(convert_all("/c/repo/src"), "C:/repo/src");
		assert_eq!(convert_all("/d/"), "D:/");
		assert_eq!(convert_all("/mnt/c/x"), "C:/x");
		assert_eq!(convert_all("/mnt/d"), "D:/");
		assert_eq!(convert_all("/c/中文/文件.txt"), "C:/中文/文件.txt");
	}

	#[test]
	fn switches_stay() {
		assert_eq!(convert_all("/c"), "/c");
		assert_eq!(convert_all("/s"), "/s");
		assert_eq!(convert_all("/nologo"), "/nologo");
		assert_eq!(convert_all("/C:x"), "/C:x");
		assert_eq!(convert_all("/v:q"), "/v:q");
	}

	#[test]
	fn a_drive_that_is_not_there_is_no_path() {
		assert_eq!(convert_all("/z/x"), "/z/x");
		// A pattern, not a path.
		assert_eq!(convert_all("/a/"), "/a/");
	}

	#[test]
	fn tmp_is_the_temporary_directory() {
		assert_eq!(convert_all("/tmp"), "C:/Users/me/AppData/Local/Temp");
		assert_eq!(convert_all("/tmp/x.log"), "C:/Users/me/AppData/Local/Temp/x.log");
		assert_eq!(convert_all("/tmpdir"), "/tmpdir");
	}

	#[test]
	fn a_doubled_slash_passes_one() {
		assert_eq!(convert_all("//c"), "/c");
		assert_eq!(convert_all("//nologo"), "/nologo");
		assert_eq!(convert_all("//server/share"), "//server/share");
		assert_eq!(convert_all("//"), "//");
	}

	#[test]
	fn option_values() {
		assert_eq!(convert_all("--file=/c/x"), "--file=C:/x");
		assert_eq!(convert_all("--out=/tmp/o"), "--out=C:/Users/me/AppData/Local/Temp/o");
		assert_eq!(convert_all("PREFIX=/d/opt"), "PREFIX=D:/opt");
		assert_eq!(convert_all("-I/c/include"), "-IC:/include");
		assert_eq!(convert_all("--file=/usr/x"), "--file=/usr/x");
		assert_eq!(convert_all("a b=/c/x"), "a b=/c/x");
		assert_eq!(convert_all("-cx/c/y"), "-cx/c/y");
	}

	#[test]
	fn the_rest_stays() {
		for arg in [
			"/usr/bin",
			"/dev/nullx",
			"@/usr/x",
			"@scope/pkg",
			"user@host:/c/x",
			"https://example.com/c/x",
			"src/c/x",
			"C:/x",
			r"C:\x",
			"a:b/c",
			"x//y",
			"plain",
			"",
		] {
			assert_eq!(convert_all(arg), arg);
		}
	}

	#[test]
	fn lists_files_and_the_null_device() {
		assert_eq!(convert_all("/c/a:/d/b"), "C:/a;D:/b");
		assert_eq!(convert_all("--path=/c/a:/d/b"), "--path=C:/a;D:/b");
		assert_eq!(convert_all("/c/a;/d/b"), "C:/a;D:/b");
		assert_eq!(convert_all("/c/src:/app"), "C:/src:/app");
		assert_eq!(convert_all("/c/src/a.rs:12"), "C:/src/a.rs:12");
		assert_eq!(convert_all("@/c/x"), "@C:/x");
		assert_eq!(convert_all("file=@/c/x"), "file=@C:/x");
		assert_eq!(convert_all("-d@/c/x"), "-d@C:/x");
		assert_eq!(convert_all("/dev/null"), "nul");
		assert_eq!(convert_all("UserKnownHostsFile=/dev/null"), "UserKnownHostsFile=nul");
	}

	#[test]
	fn arguments_for_another_system() {
		let of = |line: &str| {
			let mut words = line.split(' ');
			Foreign::of(words.next().unwrap(), words)
		};
		assert!(of("WSL.exe ls /mnt/c/x") == Foreign::All);
		assert!(of("docker exec c cat /tmp/x") == Foreign::Command);
		assert!(of("docker cp c:/x /tmp/x") == Foreign::No);
		assert!(of("ssh host ls /tmp") == Foreign::Command);
		assert!(of("curl -o /tmp/x") == Foreign::No);
		assert!(Foreign::Command.keeps("cat", "/tmp/x"));
		assert!(Foreign::Command.keeps("-c", "/tmp/x"));
		assert!(!Foreign::Command.keeps("-i", "/tmp/key"));
		assert!(!Foreign::Command.keeps("x", "/tmp/a:/b"));
		assert!(!Foreign::Command.keeps("x", "/c/a"));
	}

	#[test]
	fn variables() {
		let value = |value| convert_value("P", value, &Fake, &Exclusions::new(None, None));
		assert_eq!(value("/c/x").as_deref(), Some("C:/x"));
		assert_eq!(value("/c/x:/d/y").as_deref(), Some("C:/x;D:/y"));
		for stays in ["/c/x:rel", "/usr/lib", "/c", "C:/x", "x:/c/y", ""] {
			assert_eq!(value(stays), None, "{stays}");
		}
		let raw = Exclusions::new(None, Some("P="));
		assert_eq!(convert_value("P", "/c/x", &Fake, &raw), None);
		assert_eq!(convert_value("PP", "/c/x", &Fake, &raw).as_deref(), Some("C:/x"));
	}

	#[test]
	fn exclusions() {
		let off = Exclusions::new(Some("1"), None);
		assert_eq!(convert("/c/x", &Fake, &off), "/c/x");
		let empty = Exclusions::new(Some(""), None);
		assert_eq!(convert("/c/x", &Fake, &empty), "C:/x");
		let star = Exclusions::new(None, Some("*"));
		assert_eq!(convert("//c", &Fake, &star), "//c");
		let some = Exclusions::new(None, Some("/c/keep;--raw="));
		assert_eq!(convert("/c/keep/x", &Fake, &some), "/c/keep/x");
		assert_eq!(convert("--raw=/c/x", &Fake, &some), "--raw=/c/x");
		assert_eq!(convert("/c/other", &Fake, &some), "C:/other");
	}
}
