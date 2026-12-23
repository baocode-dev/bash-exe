//! `dirname` builtin: strip the last component from a file name.
//!
//! Ported from uutils coreutils 0.8.0.

use std::{ffi::OsString, io::Write};

use clap::{Arg, ArgAction, ArgMatches, Command};
use uucore::{display::Quotable, line_ending::LineEnding};

use crate::host::{Host, Utility, format_usage, matches_parser, os_bytes};

mod options {
	pub const ZERO: &str = "zero";
	pub const DIR: &str = "dir";
}

/// Parsed `dirname` invocation.
pub(crate) struct Dirname {
	matches: ArgMatches,
}

matches_parser!(Dirname, app);

impl Utility for Dirname {
	const NAME: &'static str = "dirname";

	fn run(self, host: &mut Host) -> i32 {
		let dirnames = self
			.matches
			.get_many::<OsString>(options::DIR)
			.unwrap_or_default()
			.collect::<Vec<_>>();

		if dirnames.is_empty() {
			host.error("missing operand", 1);
			return 1;
		}

		let line_ending = LineEnding::from_zero_flag(self.matches.get_flag(options::ZERO));
		for path in dirnames {
			let Some(path_bytes) = os_bytes(path.as_os_str()) else {
				host.error(
					format!(
						"invalid UTF-8 input {} encountered when converting to bytes on a platform that doesn't expose byte arguments",
						path.quote()
					),
					1,
				);
				return 1;
			};
			let result = pi_vfs::posix::dirname(path_bytes);

			if host.stdout.write_all(result).is_err()
				|| write!(host.stdout, "{line_ending}").is_err()
			{
				return 1;
			}
		}
		if host.stdout.flush().is_err() {
			return 1;
		}
		0
	}
}

/// The `dirname` argument model.
fn app() -> Command {
	Command::new(Dirname::NAME)
		.about("Strip last component from file name")
		.version("0.8.0")
		.override_usage(format_usage("dirname [OPTION] NAME..."))
		.args_override_self(true)
		.infer_long_args(true)
		.after_help(
			"Output each NAME with its last non-slash component and trailing slashes\n  removed; if \
			 NAME contains no /'s, output '.' (meaning the current directory).",
		)
		.arg(
			Arg::new(options::ZERO)
				.long(options::ZERO)
				.short('z')
				.help("separate output with NUL rather than newline")
				.action(ArgAction::SetTrue),
		)
		.arg(
			Arg::new(options::DIR)
				.hide(true)
				.action(ArgAction::Append)
				.value_hint(clap::ValueHint::AnyPath)
				.value_parser(clap::value_parser!(OsString)),
		)
}

#[cfg(test)]
mod tests {
	use super::Dirname;
	use crate::host::run_util;

	fn run_test(args: &[&str]) -> (i32, String, String) {
		let (code, capture) = run_util::<Dirname>(args, "", "/");
		(code, capture.out(), capture.err())
	}

	#[test]
	fn test_normal() {
		let (code, stdout, stderr) = run_test(&["foo/bar"]);
		assert_eq!(code, 0);
		assert_eq!(stdout, "foo\n");
		assert_eq!(stderr, "");
	}

	#[test]
	fn test_trailing_slash() {
		let (code, stdout, stderr) = run_test(&["foo/bar/"]);
		assert_eq!(code, 0);
		assert_eq!(stdout, "foo\n");
		assert_eq!(stderr, "");
	}

	#[test]
	fn test_root() {
		let (code, stdout, stderr) = run_test(&["/"]);
		assert_eq!(code, 0);
		assert_eq!(stdout, "/\n");
		assert_eq!(stderr, "");
	}

	#[test]
	fn test_multiple() {
		let (code, stdout, stderr) = run_test(&["a/b", "c/d/e"]);
		assert_eq!(code, 0);
		assert_eq!(stdout, "a\nc/d\n");
		assert_eq!(stderr, "");
	}

	#[test]
	fn test_zero_delimited() {
		let (code, stdout, stderr) = run_test(&["-z", "a/b", "c/d/e"]);
		assert_eq!(code, 0);
		assert_eq!(stdout, "a\0c/d\0");
		assert_eq!(stderr, "");
	}

	#[test]
	fn test_help() {
		let (code, stdout, stderr) = run_test(&["--help"]);
		assert_eq!(code, 0);
		assert!(stdout.contains("Usage:"));
		assert!(stdout.contains("Strip last component"));
		assert_eq!(stderr, "");
	}

	#[test]
	fn test_invalid_arg() {
		let (code, stdout, stderr) = run_test(&["--invalid-flag"]);
		assert_eq!(code, 1);
		assert_eq!(stdout, "");
		assert!(stderr.contains("unexpected argument"));
	}

	#[test]
	fn test_missing_operand() {
		let (code, stdout, stderr) = run_test(&[]);
		assert_eq!(code, 1);
		assert_eq!(stdout, "");
		assert!(stderr.contains("missing operand"));
	}
}
