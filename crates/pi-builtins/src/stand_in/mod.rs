//! Stand-ins for common Unix tools a system may lack (Windows without Git's
//! `usr/bin`): `gzip`, `unzip`, `patch`, `xxd`, `file`, `bc`, `split`, ….
//!
//! They run only when `PATH` has no program of the name
//! ([`crate::extras::is_stand_in`]), so an installed tool always wins. Each
//! covers the options scripts use and refuses the others by name, rather
//! than doing something else than asked.

use std::{
	ffi::OsString,
	io::{self, Read, Write},
	path::PathBuf,
};

use crate::host::{Host, strip_errno};

mod archive;
mod calc;
mod compress;
mod dump;
mod envsubst;
mod files;
mod flock;
mod getopt;
mod net;
mod patch;
mod split;
mod system;
mod text;

/// Why a tool stops: what it says after its name, and its status.
pub(crate) struct Fail {
	message: String,
	code:    i32,
}

impl Fail {
	fn new(message: impl Into<String>) -> Self {
		Self { message: message.into(), code: 1 }
	}

	/// An error about the file `name`.
	fn file(name: &str, error: &io::Error) -> Self {
		Self::new(format!("{name}: {}", strip_errno(error)))
	}
}

impl From<io::Error> for Fail {
	fn from(error: io::Error) -> Self {
		Self::new(strip_errno(&error))
	}
}

type Run = Result<i32, Fail>;

/// Whether an option takes a value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Takes {
	Nothing,
	Value,
	/// Only attached (`-ofile`, `--opt=value`).
	Optional,
}

/// A command line taken apart as getopt(3) does.
struct Args {
	/// The options in order, by letter, with their values.
	options:  Vec<(char, String)>,
	operands: Vec<String>,
}

impl Args {
	/// Parses `argv` (without the command's name). `short` is getopt's
	/// (`"ab:c::"`); each of `long` maps to a letter, which need not be one
	/// of `short`.
	fn parse(argv: &[String], short: &str, long: &[(&str, Takes, char)]) -> Result<Self, Fail> {
		let mut args = Self { options: Vec::new(), operands: Vec::new() };
		let mut rest = argv.iter();
		while let Some(arg) = rest.next() {
			if arg == "--" {
				args.operands.extend(rest.cloned());
				break;
			}
			if let Some(name) = arg.strip_prefix("--") {
				let (name, value) = name.split_once('=').map_or((name, None), |(n, v)| (n, Some(v)));
				let (full, takes, letter) = find_long(name, long)?;
				let value = match (takes, value) {
					(Takes::Nothing, Some(_)) => {
						return Err(Fail::new(format!("option '--{full}' doesn't allow an argument")));
					},
					(Takes::Value, None) => rest.next().cloned().ok_or_else(|| {
						Fail::new(format!("option '--{full}' requires an argument"))
					})?,
					(_, value) => value.unwrap_or_default().to_owned(),
				};
				args.options.push((letter, value));
			} else if arg.len() > 1 && arg.starts_with('-') {
				let mut letters = arg[1..].chars();
				while let Some(letter) = letters.next() {
					let takes = short_takes(short, letter)
						.ok_or_else(|| Fail::new(format!("invalid option -- '{letter}'")))?;
					let value = match takes {
						Takes::Nothing => String::new(),
						_ if !letters.as_str().is_empty() => {
							std::mem::replace(&mut letters, "".chars()).as_str().to_owned()
						},
						Takes::Optional => String::new(),
						Takes::Value => rest.next().cloned().ok_or_else(|| {
							Fail::new(format!("option requires an argument -- '{letter}'"))
						})?,
					};
					args.options.push((letter, value));
				}
			} else {
				args.operands.push(arg.clone());
			}
		}
		Ok(args)
	}

	fn has(&self, letter: char) -> bool {
		self.options.iter().any(|(l, _)| *l == letter)
	}

	/// The last value given for `letter`.
	fn value(&self, letter: char) -> Option<&str> {
		self
			.options
			.iter()
			.rev()
			.find(|(l, _)| *l == letter)
			.map(|(_, value)| value.as_str())
	}

	/// [`Self::value`] as a number.
	fn number<T: std::str::FromStr>(&self, letter: char) -> Result<Option<T>, Fail> {
		self
			.value(letter)
			.map(|v| v.parse().map_err(|_| Fail::new(format!("invalid number: '{v}'"))))
			.transpose()
	}

	/// The operands, or standard input when there are none.
	fn files(&self) -> Vec<String> {
		if self.operands.is_empty() { vec!["-".to_owned()] } else { self.operands.clone() }
	}
}

fn short_takes(short: &str, letter: char) -> Option<Takes> {
	if letter == ':' {
		return None;
	}
	let after = &short[short.find(letter)? + letter.len_utf8()..];
	Some(if after.starts_with("::") {
		Takes::Optional
	} else if after.starts_with(':') {
		Takes::Value
	} else {
		Takes::Nothing
	})
}

/// The long option `name` names, in full or by a prefix only it has.
fn find_long<'a>(
	name: &str,
	long: &[(&'a str, Takes, char)],
) -> Result<(&'a str, Takes, char), Fail> {
	if let Some(found) = long.iter().find(|(full, ..)| *full == name) {
		return Ok(*found);
	}
	let mut starting = long.iter().filter(|(full, ..)| full.starts_with(name));
	match (starting.next(), starting.next()) {
		(Some(found), None) => Ok(*found),
		(Some(_), Some(_)) => Err(Fail::new(format!("option '--{name}' is ambiguous"))),
		_ => Err(Fail::new(format!("unrecognized option '--{name}'"))),
	}
}

/// The file `name`, or standard input for `-`.
fn open(host: &Host, name: &str) -> Result<Box<dyn Read>, Fail> {
	let opened: io::Result<Box<dyn Read>> = if name == "-" {
		host.stdin.try_clone().map(|stdin| Box::new(stdin) as _)
	} else {
		let path = host.resolve(name);
		if host.fs().is_dir(&path) {
			return Err(Fail::new(format!("{name}: Is a directory")));
		}
		host.fs().open(path).map(|file| Box::new(file) as _)
	};
	opened.map_err(|error| Fail::file(name, &error))
}

/// All of the file `name`, or of standard input for `-`.
fn read(host: &Host, name: &str) -> Result<Vec<u8>, Fail> {
	let mut data = Vec::new();
	open(host, name)?
		.read_to_end(&mut data)
		.map_err(|error| Fail::file(name, &error))?;
	Ok(data)
}

/// Writes the file `name`, or standard output for `-`.
fn write(host: &mut Host, name: &str, data: &[u8]) -> Result<(), Fail> {
	if name == "-" {
		return Ok(host.stdout.write_all(data)?);
	}
	host
		.fs()
		.write(host.resolve(name), data)
		.map_err(|error| Fail::file(name, &error))
}

/// The lines of `data`, without their ends; one missing at the end is no
/// line of its own.
fn lines(data: &[u8], end: u8) -> impl Iterator<Item = &[u8]> {
	data
		.split_inclusive(move |&byte| byte == end)
		.map(move |line| line.strip_suffix(&[end]).unwrap_or(line))
}

/// `dir` joined with `name`, for display and [`Host::resolve`] alike.
fn join(dir: &str, name: &str) -> String {
	match dir {
		"" | "." => name.to_owned(),
		_ => format!("{}/{name}", dir.trim_end_matches('/')),
	}
}

/// The last component of `path`.
fn base_name(path: &str) -> &str {
	let path = path.trim_end_matches(['/', '\\']);
	path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// Runs a tool's body and reports how it ended.
fn finish(host: &mut Host, argv: Vec<OsString>, usage: &str, run: fn(&mut Host, &[String]) -> Run) -> i32 {
	let argv: Vec<String> = argv
		.into_iter()
		.map(|arg| arg.to_string_lossy().into_owned())
		.collect();
	if argv.first().is_some_and(|arg| arg == "--help") {
		let _ = writeln!(host.stdout, "Usage: {} {usage}", host.name().to_owned());
		return 0;
	}
	if argv.first().is_some_and(|arg| arg == "--version") {
		let name = host.name().to_owned();
		let _ = writeln!(host.stdout, "{name} (BaoCode Bash) {}", env!("CARGO_PKG_VERSION"));
		return 0;
	}
	let result = run(host, &argv).and_then(|code| {
		host.stdout.flush()?;
		Ok(code)
	});
	match result {
		Ok(code) => code.max(host.exit_code()),
		Err(_) if host.is_cancelled() => 130,
		Err(_) if host.sigpipe_hit() => host.exit_code(),
		Err(fail) => {
			let _ = host.stdout.flush();
			host.error(fail.message, fail.code);
			fail.code
		},
	}
}

/// Declares the utilities: type, name, usage after the name, body.
macro_rules! stand_ins {
	($($ty:ident $name:literal $usage:literal $run:path $(, runs $commands:literal)?;)*) => {$(
		/// The arguments, as given.
		#[derive(clap::Parser)]
		#[command(disable_help_flag = true, disable_version_flag = true)]
		pub(crate) struct $ty {
			#[arg(num_args = 0..)]
			argv: Vec<std::ffi::OsString>,
		}

		impl crate::host::Utility for $ty {
			const NAME: &'static str = $name;
			$(const RUNS_COMMANDS: bool = $commands;)?

			/// Past a `--`, clap takes every argument as it is.
			fn rewrite_argv(mut argv: Vec<OsString>) -> Result<Vec<OsString>, String> {
				argv.insert(argv.len().min(1), "--".into());
				Ok(argv)
			}

			fn run(self, host: &mut Host) -> i32 {
				finish(host, self.argv, $usage, $run)
			}
		}
	)*};
}

stand_ins! {
	Gzip "gzip" "[-cdfklnqrtv1-9] [-S SUFFIX] [FILE]..." compress::gzip;
	Gunzip "gunzip" "[-cfklnqrtv] [-S SUFFIX] [FILE]..." compress::gunzip;
	Zcat "zcat" "[FILE]..." compress::zcat;
	Bzip2 "bzip2" "[-cdfkqtvz1-9] [FILE]..." compress::bzip2;
	Bunzip2 "bunzip2" "[-cfkqtv] [FILE]..." compress::bunzip2;
	Bzcat "bzcat" "[FILE]..." compress::bzcat;
	Xz "xz" "[-cdfkqtvz0-9e] [-T N] [FILE]..." compress::xz;
	Unxz "unxz" "[-cfkqtv] [FILE]..." compress::unxz;
	Xzcat "xzcat" "[FILE]..." compress::xzcat;
	Zstd "zstd" "[-cdfkqrtvz1-19] [--rm] [--ultra] [--fast[=N]] [--long[=N]] [-T N] [-o FILE] [FILE]..." compress::zstd;
	Unzstd "unzstd" "[-cfkqrtv] [--rm] [-o FILE] [FILE]..." compress::unzstd;
	Zstdcat "zstdcat" "[FILE]..." compress::zstdcat;
	Zip "zip" "[-0-9jmqruX] [-x PATTERN...] ARCHIVE FILE..." archive::zip;
	Unzip "unzip" "[-cjlnopqtZ1] ARCHIVE [MEMBER]... [-x MEMBER...] [-d DIR]" archive::unzip;
	Xxd "xxd" "[-bcegilprsu] [INFILE [OUTFILE]]" dump::xxd;
	Hexdump "hexdump" "[-bCcdovx] [-n LENGTH] [-s OFFSET] [FILE]..." dump::hexdump;
	FileType "file" "[-bikLz0] [--mime-type] [-f NAMES] FILE..." files::file;
	Install "install" "[-bCDcpv] [-m MODE] [-t DIR] SOURCE... DEST | -d DIR..." files::install;
	Shred "shred" "[-fuvz] [-n N] FILE..." files::shred;
	Sync "sync" "[FILE]..." files::sync;
	Chown "chown" "[-Rhvcf] [OWNER][:[GROUP]] FILE..." files::chown;
	Chgrp "chgrp" "[-Rhvcf] GROUP FILE..." files::chown;
	Flock "flock" "[-sxunoF] [-w SECONDS] [-E STATUS] FILE (COMMAND [ARG]... | -c COMMAND) | DESCRIPTOR" flock::run, runs true;
	Bc "bc" "[-lq] [FILE]..." calc::bc;
	Expr "expr" "EXPRESSION" calc::expr;
	Factor "factor" "[NUMBER]..." calc::factor;
	Numfmt "numfmt" "[--from UNIT] [--to UNIT] [OPTION]... [NUMBER]..." calc::numfmt;
	Getopt "getopt" "[-o SHORT] [-l LONG] [-n NAME] [-aqQTu] -- PARAMETERS" getopt::run;
	Patch "patch" "[-p N] [-RNEfstb] [-d DIR] [-i PATCH] [-o OUT] [--dry-run] [FILE [PATCH]]" patch::run;
	Split "split" "[-l N | -b SIZE | -C SIZE | -n N] [-d] [-a N] [FILE [PREFIX]]" split::split;
	Csplit "csplit" "[-ksz] [-f PREFIX] [-n DIGITS] [-b FORMAT] FILE PATTERN..." split::csplit;
	Column "column" "[-tn] [-s SEPARATORS] [-o SEPARATOR] [-c WIDTH] [FILE]..." text::column;
	Fmt "fmt" "[-su] [-w WIDTH] [FILE]..." text::fmt;
	Join "join" "[-a N] [-e TEXT] [-i] [-j N] [-1 N] [-2 N] [-o FORMAT] [-t CHAR] [-v N] FILE1 FILE2" text::join;
	Shuf "shuf" "[-erz] [-i LOW-HIGH] [-n COUNT] [-o FILE] [FILE | ARG...]" text::shuf;
	Tsort "tsort" "[FILE]" text::tsort;
	Sum "sum" "[-rs] [FILE]..." text::sum;
	Envsubst "envsubst" "[-v] ['$NAME ${NAME}...']" envsubst::run;
	Dos2unix "dos2unix" "[-kq] [-n IN OUT] [FILE]..." text::dos2unix;
	Unix2dos "unix2dos" "[-kq] [-n IN OUT] [FILE]..." text::unix2dos;
	Iconv "iconv" "[-cl] [-f FROM] [-t TO] [-o FILE] [FILE]..." text::iconv;
	Less "less" "[FILE]..." text::less;
	Wget "wget" "[-cqS] [-O FILE] [-P DIR] [--header TEXT] [--post-data TEXT] [--spider] URL..." net::wget;
	Nc "nc" "[-vz] [-w SECONDS] HOST PORT[-PORT]" net::nc;
	Start "start" "[//WAIT] [//B] FILE | PROGRAM [ARG]..." system::start;
	OpenFile "open" "FILE | URL" system::start;
	XdgOpen "xdg-open" "FILE | URL" system::start;
	Clear "clear" "" system::clear;
	Tput "tput" "CAPABILITY [PARAMETER]..." system::tput;
	Tty "tty" "[-s]" system::tty;
	Stty "stty" "[size | -a | SETTING...]" system::stty;
	Free "free" "[-bkmgh]" system::free;
	Groups "groups" "[USER]..." system::groups;
	Logname "logname" "" system::logname;
	Who "who" "" system::who;
	Locale "locale" "[-a | charmap]" system::locale;
	Killall "killall" "[-SIGNAL] [-qvw] NAME..." system::killall;
	Pstree "pstree" "[-ap] [PID]" system::pstree;
}

/// `egrep` and `fgrep`: grep with `-E` and `-F`.
macro_rules! greps {
	($($ty:ident $name:literal $option:literal;)*) => {$(
		pub(crate) struct $ty(crate::grep::Grep);

		impl clap::FromArgMatches for $ty {
			fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
				crate::grep::Grep::from_arg_matches(matches).map(Self)
			}

			fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
				self.0.update_from_arg_matches(matches)
			}
		}

		impl clap::CommandFactory for $ty {
			fn command() -> clap::Command {
				<crate::grep::Grep as clap::CommandFactory>::command()
			}

			fn command_for_update() -> clap::Command {
				<crate::grep::Grep as clap::CommandFactory>::command_for_update()
			}
		}

		impl clap::Parser for $ty {}

		impl crate::host::AsyncUtility for $ty {
			const NAME: &'static str = $name;
			const USAGE_ERROR: u8 = 2;
			const CHECKS_STDOUT_PATH: bool = true;

			fn rewrite_argv(mut argv: Vec<OsString>) -> Result<Vec<OsString>, String> {
				argv.insert(argv.len().min(1), $option.into());
				<crate::grep::Grep as crate::host::AsyncUtility>::rewrite_argv(argv)
			}

			async fn run(self, host: &mut Host) -> i32 {
				crate::host::AsyncUtility::run(self.0, host).await
			}
		}
	)*};
}

greps! {
	Egrep "egrep" "-E";
	Fgrep "fgrep" "-F";
}

/// The absolute path of `name`, as a Windows program can take it.
fn native(host: &Host, name: &str) -> PathBuf {
	host.resolve(name)
}

#[cfg(test)]
mod tests;
