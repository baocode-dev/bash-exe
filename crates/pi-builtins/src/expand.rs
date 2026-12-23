//! `expand` and `unexpand`: tabs to spaces and back.

use std::{
	ffi::OsString,
	io::{self, BufRead, BufReader, Read, Write},
};

use clap::Parser;

use crate::host::{Host, SIGPIPE_EXIT_CODE, Utility, strip_errno};

/// Convert tabs in each FILE to spaces, writing to standard output.
#[derive(Parser)]
#[command(name = "expand", version)]
pub(crate) struct Expand {
	/// Do not convert tabs after non blanks.
	#[arg(short, long)]
	initial: bool,

	/// Have tabs N characters apart, not 8, or at each of a LIST of
	/// positions; a last one of /N goes on at multiples of N, of +N every N.
	#[arg(short, long, value_name = "N|LIST")]
	tabs: Vec<String>,

	/// Files to read; standard input without any or for -.
	files: Vec<OsString>,
}

/// Convert blanks in each FILE to tabs, writing to standard output.
#[derive(Parser)]
#[command(name = "unexpand", version)]
pub(crate) struct Unexpand {
	/// Convert all blanks, instead of just initial blanks.
	#[arg(short, long)]
	all: bool,

	/// Convert only leading sequences of blanks (overrides -a).
	#[arg(long)]
	first_only: bool,

	/// Have tabs N characters apart, not 8, or at each of a LIST of
	/// positions (enables -a).
	#[arg(short, long, value_name = "N|LIST")]
	tabs: Vec<String>,

	/// Files to read; standard input without any or for -.
	files: Vec<OsString>,
}

impl Utility for Expand {
	const NAME: &'static str = "expand";

	fn rewrite_argv(argv: Vec<OsString>) -> Result<Vec<OsString>, String> {
		Ok(name_tabs(argv))
	}

	fn run(self, host: &mut Host) -> i32 {
		let initial = self.initial;
		each_line(host, Self::NAME, &self.tabs, self.files, |line, stops, out| {
			expand(line, stops, initial, out);
		})
	}
}

impl Utility for Unexpand {
	const NAME: &'static str = "unexpand";

	fn rewrite_argv(argv: Vec<OsString>) -> Result<Vec<OsString>, String> {
		Ok(name_tabs(argv))
	}

	fn run(self, host: &mut Host) -> i32 {
		let all = (self.all || !self.tabs.is_empty()) && !self.first_only;
		each_line(host, Self::NAME, &self.tabs, self.files, |line, stops, out| {
			unexpand(line, stops, all, out);
		})
	}
}

/// The obsolete `-4` and `-4,8` as `--tabs=4`, `--tabs=4,8`.
fn name_tabs(argv: Vec<OsString>) -> Vec<OsString> {
	let mut options = true;
	argv
		.into_iter()
		.map(|arg| {
			options &= arg != "--";
			match arg.to_str().and_then(|arg| arg.strip_prefix('-')) {
				Some(list)
					if options
						&& list.starts_with(|c: char| c.is_ascii_digit())
						&& list.chars().all(|c| c.is_ascii_digit() || c == ',') =>
				{
					format!("--tabs={list}").into()
				},
				_ => arg,
			}
		})
		.collect()
}

/// Runs `convert` on every line of `files`, the `\n` with it.
fn each_line(
	host: &mut Host,
	name: &str,
	tabs: &[String],
	mut files: Vec<OsString>,
	convert: impl Fn(&[u8], &Stops, &mut Vec<u8>),
) -> i32 {
	let stops = match Stops::parse(tabs) {
		Ok(stops) => stops,
		Err(message) => {
			host.error(message, 1);
			return 1;
		},
	};
	if files.is_empty() {
		files.push("-".into());
	}
	let mut out = host.stdout_writer();
	let mut code = 0;
	for file in files {
		let input: io::Result<Box<dyn Read + '_>> = if file == "-" {
			Ok(Box::new(&mut host.stdin))
		} else {
			host.fs().open(host.resolve(&file)).map(|file| Box::new(file) as _)
		};
		let read = || -> io::Result<Result<(), io::Error>> {
			let mut input = BufReader::new(input?);
			let (mut line, mut converted) = (Vec::new(), Vec::new());
			loop {
				line.clear();
				if input.read_until(b'\n', &mut line)? == 0 {
					return Ok(Ok(()));
				}
				converted.clear();
				convert(&line, &stops, &mut converted);
				if let Err(error) = out.write_all(&converted) {
					return Ok(Err(error));
				}
			}
		};
		match read() {
			Ok(Ok(())) => {},
			Ok(Err(error)) => return write_failure(host, name, &error),
			Err(error) => {
				let _ = writeln!(host.stderr, "{name}: {}: {}", file.to_string_lossy(), strip_errno(&error));
				code = 1;
			},
		}
	}
	match out.flush() {
		Ok(()) => code,
		Err(error) => write_failure(host, name, &error),
	}
}

fn write_failure(host: &mut Host, name: &str, error: &io::Error) -> i32 {
	if error.kind() == io::ErrorKind::BrokenPipe {
		return SIGPIPE_EXIT_CODE;
	}
	let _ = writeln!(host.stderr, "{name}: write error: {}", strip_errno(error));
	1
}

/// Where the tab stops are.
struct Stops {
	/// The listed ones, ascending.
	listed: Vec<usize>,
	/// How they go on after the last.
	then:   Then,
}

enum Then {
	/// Not at all.
	End,
	/// At the multiples of it.
	Multiples(usize),
	/// This far apart from the last.
	Every(usize),
}

impl Stops {
	fn parse(tabs: &[String]) -> Result<Self, String> {
		let mut listed: Vec<usize> = Vec::new();
		let mut then = Then::End;
		let items = tabs.iter().flat_map(|list| list.split([',', ' '])).filter(|item| !item.is_empty());
		for item in items {
			if !matches!(then, Then::End) {
				return Err("'/' or '+' specifier only allowed with the last value".to_owned());
			}
			let digits = item.trim_start_matches(['/', '+']);
			let number: usize = digits
				.parse()
				.map_err(|_| format!("tab size contains invalid character(s): '{item}'"))?;
			if number == 0 {
				return Err("tab size cannot be 0".to_owned());
			}
			match item.as_bytes()[0] {
				b'/' => then = Then::Multiples(number),
				b'+' => then = Then::Every(number),
				_ if listed.last().is_some_and(|&last| last >= number) => {
					return Err("tab sizes must be ascending".to_owned());
				},
				_ => listed.push(number),
			}
		}
		if matches!(then, Then::End) && listed.len() < 2 {
			then = Then::Multiples(listed.pop().unwrap_or(8));
		}
		Ok(Self { listed, then })
	}

	/// The first stop after `column`.
	fn after(&self, column: usize) -> Option<usize> {
		if let Some(&stop) = self.listed.iter().find(|&&stop| stop > column) {
			return Some(stop);
		}
		match self.then {
			Then::End => None,
			Then::Multiples(apart) => Some(column - column % apart + apart),
			Then::Every(apart) => {
				let last = self.listed.last().copied().unwrap_or(0);
				Some(column + apart - (column - last) % apart)
			},
		}
	}
}

/// The length of the character `text` starts with and the columns it takes: a
/// byte that is no UTF-8 takes one.
fn character(text: &[u8]) -> (usize, usize) {
	if text[0] < 0x80 {
		return (1, usize::from(text[0] >= b' '));
	}
	let len = match text[0] {
		0xC2..=0xDF => 2,
		0xE0..=0xEF => 3,
		0xF0..=0xF4 => 4,
		_ => 1,
	};
	let ch = text.get(..len).and_then(|bytes| std::str::from_utf8(bytes).ok()).and_then(|text| text.chars().next());
	ch.map_or((1, 1), |ch| (len, xutf::width_char(ch)))
}

/// Appends `line` to `out` with its tabs, or the `initial` ones, as spaces.
fn expand(line: &[u8], stops: &Stops, initial: bool, out: &mut Vec<u8>) {
	let (mut at, mut column) = (0_usize, 0_usize);
	let mut convert = true;
	while at < line.len() {
		let (len, width) = character(&line[at..]);
		match line[at] {
			b'\t' if convert => {
				let stop = stops.after(column).unwrap_or(column + 1);
				out.extend(std::iter::repeat_n(b' ', stop - column));
				column = stop;
			},
			byte => {
				convert &= !initial || byte == b' ';
				out.extend_from_slice(&line[at..at + len]);
				column = if byte == 8 { column.saturating_sub(1) } else { column + width };
			},
		}
		at += len;
	}
}

/// Appends `line` to `out` with its blanks, or the leading ones, as tabs as
/// far as they reach a stop. One space alone stays.
fn unexpand(line: &[u8], stops: &Stops, all: bool, out: &mut Vec<u8>) {
	let (mut at, mut column) = (0_usize, 0_usize);
	while at < line.len() {
		let blanks = line[at..].iter().take_while(|byte| matches!(byte, b' ' | b'\t')).count();
		if blanks == 0 {
			let (len, width) = character(&line[at..]);
			out.extend_from_slice(&line[at..at + len]);
			column = if line[at] == 8 { column.saturating_sub(1) } else { column + width };
			at += len;
			if !all {
				break;
			}
			continue;
		}
		// The column the blanks end at; past the last stop they stay.
		let mut end = column;
		for (index, byte) in line[at..at + blanks].iter().enumerate() {
			let Some(stop) = stops.after(end) else {
				if line[at..at + index] == *b" " && column > 0 {
					out.push(b' ');
				} else {
					put_blanks(column, end, stops, out);
				}
				out.extend_from_slice(&line[at + index..]);
				return;
			};
			end = if *byte == b'\t' { stop } else { end + 1 };
		}
		if line[at..at + blanks] == *b" " && column > 0 {
			out.push(b' ');
		} else {
			put_blanks(column, end, stops, out);
		}
		column = end;
		at += blanks;
	}
	out.extend_from_slice(&line[at..]);
}

/// Appends the tabs, then spaces, from column `from` to `to`.
fn put_blanks(mut from: usize, to: usize, stops: &Stops, out: &mut Vec<u8>) {
	while let Some(stop) = stops.after(from).filter(|&stop| stop <= to) {
		out.push(b'\t');
		from = stop;
	}
	out.extend(std::iter::repeat_n(b' ', to - from));
}

#[cfg(test)]
mod tests {
	use super::{Expand, Unexpand};
	use crate::host::run_util;

	#[test]
	fn tabs_become_spaces() {
		for (args, input, expected) in [
			(&[][..], "a\tb\n\tc", "a       b\n        c"),
			(&["-t", "4"], "ab\tc\n", "ab  c\n"),
			(&["-4"], "ab\tc\n", "ab  c\n"),
			(&["-i"], " \ta\tb\n", "        a\tb\n"),
			(&["-t", "2,5"], "\ta\tb\tc\n", "  a  b c\n"),
			(&["-t", "2,/4"], "\ta\tb\n", "  a b\n"),
			(&["-t", "1,+4"], "\ta\tb\n", " a   b\n"),
			(&[], "你\tb\r\n", "你      b\r\n"),
		] {
			let (code, capture) = run_util::<Expand>(args, input, ".");
			assert_eq!((code, capture.out().as_str()), (0, expected), "{args:?} {input:?}");
		}
	}

	#[test]
	fn blanks_become_tabs() {
		for (args, input, expected) in [
			(&[][..], "         a        b\n", "\t a        b\n"),
			(&["-a"], "a       b c\n", "a\tb c\n"),
			(&["-a"], "1234567 b\n", "1234567 b\n"),
			(&["-a"], "123456  b\n", "123456\tb\n"),
			(&["-t", "4"], "ab  c   d\n", "ab\tc\td\n"),
			(&["-t", "2,4"], "  a       b\n", "\ta       b\n"),
			(&["-t", "1,4"], " a  b\n", "\ta\tb\n"),
			(&["--first-only", "-t", "4"], "    a   b\n", "\ta   b\n"),
		] {
			let (code, capture) = run_util::<Unexpand>(args, input, ".");
			assert_eq!((code, capture.out().as_str()), (0, expected), "{args:?} {input:?}");
		}
	}

	#[test]
	fn a_bad_list_is_refused() {
		for (list, message) in [("0", "cannot be 0"), ("4,2", "ascending"), ("x", "invalid character"), ("/2,3", "last value")] {
			let (code, capture) = run_util::<Expand>(&["-t", list], "", ".");
			assert!(code == 1 && capture.err().contains(message), "{list}: {}", capture.err());
		}
	}
}
