//! Windows command lines: an argument vector quoted so the child's C runtime
//! (`CommandLineToArgvW`, MSVCRT/UCRT `argv` parsing) recovers it exactly,
//! and the `cmd.exe /c` line that runs a batch file safely.
//!
//! Platform-neutral (UTF-16 output, tested everywhere); ported from std's
//! `sys::args::windows` (`append_arg`, `make_bat_command_line`) including
//! the batch-file hardening for CVE-2024-24576.

use bstr::{BStr, ByteSlice};

/// An argument vector Windows cannot represent.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CmdlineError {
	/// Arguments are UTF-16 on Windows; the engine's bytes must be UTF-8.
	#[error("argument is not valid UTF-8: {arg}")]
	NotUtf8 {
		/// The argument, lossily decoded.
		arg: String,
	},
	/// NUL cannot appear in a command line.
	#[error("argument contains a NUL byte")]
	Nul,
	/// `argv[0]` is always quoted verbatim, so it cannot hold `"`.
	#[error("program name contains `\"`: {name}")]
	QuoteInProgram {
		/// The name.
		name: String,
	},
	/// A batch file name cannot contain `"` or end with `\`.
	#[error("batch file name contains `\"` or ends with `\\`: {name}")]
	BatchName {
		/// The name.
		name: String,
	},
	/// `cmd.exe` would end the command at a line break.
	#[error("batch file arguments cannot contain line breaks")]
	BatchNewline,
}

fn text(arg: &BStr) -> Result<&str, CmdlineError> {
	let s = arg
		.to_str()
		.map_err(|_| CmdlineError::NotUtf8 { arg: arg.to_str_lossy().into_owned() })?;
	if s.contains('\0') {
		return Err(CmdlineError::Nul);
	}
	Ok(s)
}

fn push_str(out: &mut Vec<u16>, s: &str) {
	out.extend(s.encode_utf16());
}

/// Append one argument with MSVCRT quoting: quoted when empty or holding a
/// blank (or always with `force_quotes`); backslashes doubled only before a
/// `"` (escaped as `\"`) and before the closing quote.
fn append_arg(out: &mut Vec<u16>, arg: &str, force_quotes: bool) {
	let quote = force_quotes || arg.is_empty() || arg.contains([' ', '\t']);
	if quote {
		out.push(u16::from(b'"'));
	}
	let mut backslashes = 0usize;
	for unit in arg.encode_utf16() {
		if unit == u16::from(b'\\') {
			backslashes += 1;
		} else {
			if unit == u16::from(b'"') {
				// 2n+1 backslashes in total before an embedded quote.
				out.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes + 1));
			}
			backslashes = 0;
		}
		out.push(unit);
	}
	if quote {
		// 2n backslashes in total before the closing quote.
		out.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
		out.push(u16::from(b'"'));
	}
}

/// Append `argv[0]`, always quoted.
fn append_program(out: &mut Vec<u16>, prog: &str) -> Result<(), CmdlineError> {
	if prog.contains('"') {
		return Err(CmdlineError::QuoteInProgram { name: prog.to_owned() });
	}
	out.push(u16::from(b'"'));
	push_str(out, prog);
	out.push(u16::from(b'"'));
	Ok(())
}

/// The command line for `argv` (`argv[0]` first, always quoted), without a
/// trailing NUL. The program is spelled with `\`: `cmd.exe` looks for its
/// switches in all of the line, and finds `/c` in
/// `C:/Windows/System32/cmd.exe`.
pub fn command_line<A: AsRef<[u8]>>(argv: &[A]) -> Result<Vec<u16>, CmdlineError> {
	let mut out = Vec::new();
	let mut args = argv.iter();
	if let Some(prog) = args.next() {
		append_program(&mut out, &text(prog.as_ref().as_bstr())?.replace('/', "\\"))?;
	}
	for arg in args {
		out.push(u16::from(b' '));
		append_arg(&mut out, text(arg.as_ref().as_bstr())?, false);
	}
	Ok(out)
}

/// Append one argument for a program on the MSYS2 or Cygwin runtime. Started
/// by a program that is not, it takes its command line apart as if typed at a
/// prompt: `*`, `?`, `[`, `{`, `(`, `~` and `@file` outside quotes are
/// expanded, both kinds of quotes quote, and within them `\\` is `\`.
fn append_msys_arg(out: &mut Vec<u16>, mut arg: &str) {
	let plain = !arg.is_empty()
		&& !arg.starts_with(['~', '@'])
		&& !arg.contains([' ', '\t', '\r', '\n', '?', '*', '[', '"', '\'', '(', ')', '{', '}']);
	if plain {
		push_str(out, arg);
		return;
	}
	// In a word that starts with a drive `\` escapes nothing, not even a
	// quote: the letter goes in quotes of its own.
	if let [letter, b':', ..] = arg.as_bytes()
		&& letter.is_ascii_alphabetic()
	{
		push_str(out, &format!("'{}'", &arg[..1]));
		arg = &arg[1..];
	}
	out.push(u16::from(b'"'));
	for unit in arg.encode_utf16() {
		if unit == u16::from(b'\\') || unit == u16::from(b'"') {
			out.push(u16::from(b'\\'));
		}
		out.push(unit);
	}
	out.push(u16::from(b'"'));
}

/// [`command_line`] for a program on the MSYS2 or Cygwin runtime (Git's
/// `usr/bin`).
pub fn msys_command_line<A: AsRef<[u8]>>(argv: &[A]) -> Result<Vec<u16>, CmdlineError> {
	let mut out = Vec::new();
	if let Some(prog) = argv.first() {
		append_program(&mut out, text(prog.as_ref().as_bstr())?)?;
	}
	for arg in argv.iter().skip(1) {
		out.push(u16::from(b' '));
		append_msys_arg(&mut out, text(arg.as_ref().as_bstr())?);
	}
	Ok(out)
}

/// Append one batch-file argument: quoted when it holds anything `cmd.exe`
/// might interpret; `"` doubled; `%` and CR neutralized with the
/// `%%cd:~,%` no-op substring so `%VAR%` never expands.
fn append_bat_arg(out: &mut Vec<u16>, arg: &str) {
	// Unquoted ASCII known to be inert; everything else forces quotes. A
	// trailing `\` would escape the closing quote of `"%~1"` in the script.
	const UNQUOTED: &str = r"#$*+-./:?@\_";
	let quote = arg.is_empty()
		|| arg.ends_with('\\')
		|| arg.chars().any(|c| {
			(c.is_ascii() && !(c.is_ascii_alphanumeric() || UNQUOTED.contains(c))) || c.is_control()
		});
	if quote {
		out.push(u16::from(b'"'));
	}
	let mut backslashes = 0usize;
	for unit in arg.encode_utf16() {
		if unit == u16::from(b'\\') {
			backslashes += 1;
		} else {
			if unit == u16::from(b'"') {
				out.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
				out.push(u16::from(b'"'));
			} else if unit == u16::from(b'%') || unit == u16::from(b'\r') {
				push_str(out, "%%cd:~,");
			}
			backslashes = 0;
		}
		out.push(unit);
	}
	if quote {
		out.extend(std::iter::repeat_n(u16::from(b'\\'), backslashes));
		out.push(u16::from(b'"'));
	}
}

/// The `cmd.exe` command line that runs batch file `script` with `args`:
/// `cmd.exe /e:ON /v:OFF /d /c ""script" args…"`. Run it with
/// `%SystemRoot%\System32\cmd.exe` as the application.
pub fn batch_command_line<A: AsRef<[u8]>>(
	script: &BStr,
	args: &[A],
) -> Result<Vec<u16>, CmdlineError> {
	let script = text(script)?;
	if script.contains('"') || script.ends_with('\\') {
		return Err(CmdlineError::BatchName { name: script.to_owned() });
	}
	let mut out = Vec::new();
	push_str(&mut out, "cmd.exe /e:ON /v:OFF /d /c \"\"");
	push_str(&mut out, script);
	out.push(u16::from(b'"'));
	for arg in args {
		let arg = text(arg.as_ref().as_bstr())?;
		if arg.contains(['\r', '\n']) {
			return Err(CmdlineError::BatchNewline);
		}
		out.push(u16::from(b' '));
		append_bat_arg(&mut out, arg);
	}
	out.push(u16::from(b'"'));
	Ok(out)
}

/// The command line for System32's `find.exe`, which parses its own command
/// line rather than `argv`.
///
/// Its search string must be quoted (`FIND /C "x"`), with `""` for a literal
/// `"`. Its switches (`/C`) stay bare and every other argument is quoted, as
/// `cmd.exe` passes them: a bare `/api` would be refused as a switch.
pub fn find_command_line<A: AsRef<[u8]>>(argv: &[A]) -> Result<Vec<u16>, CmdlineError> {
	let Some((program, args)) = argv.split_first() else {
		return Ok(Vec::new());
	};
	let mut out = command_line(std::slice::from_ref(program))?;
	for arg in args {
		let arg = text(arg.as_ref().as_bstr())?;
		out.push(u16::from(b' '));
		if crate::cmd_dialect::is_switch(b"find", arg.as_bytes()) {
			push_str(&mut out, arg);
		} else {
			out.push(u16::from(b'"'));
			push_str(&mut out, &arg.replace('"', "\"\""));
			out.push(u16::from(b'"'));
		}
	}
	Ok(out)
}

/// Whether `path` names a batch file (`.bat`/`.cmd`, any case), which
/// `CreateProcessW` runs through `cmd.exe`.
pub fn is_batch(path: &[u8]) -> bool {
	let ext = path.rfind_byte(b'.').map_or(&[][..], |i| &path[i + 1..]);
	ext.eq_ignore_ascii_case(b"bat") || ext.eq_ignore_ascii_case(b"cmd")
}

#[cfg(test)]
mod tests {
	use super::*;

	fn line(argv: &[&str]) -> String {
		String::from_utf16(&command_line(argv).unwrap()).unwrap()
	}

	#[test]
	fn find_lines_quote_the_string_and_files_but_not_switches() {
		let find = |argv: &[&str]| String::from_utf16(&find_command_line(argv).unwrap()).unwrap();
		assert_eq!(find(&["find", "/c", "/v", ""]), r#""find" /c /v """#);
		assert_eq!(
			find(&["find", "/I", "say \"hi\"", "a b.txt"]),
			r#""find" /I "say ""hi""" "a b.txt""#
		);
		// A search string or file that starts with `/` is quoted, not a switch.
		assert_eq!(find(&["find", "/i", "/api", "log.txt"]), r#""find" /i "/api" "log.txt""#);
	}

	/// The post-2008 MSVCRT/UCRT rules (what `CommandLineToArgvW` and the C
	/// runtime apply to everything after the program name).
	fn parse_args(cmd: &str) -> Vec<String> {
		let mut out = Vec::new();
		let mut chars = cmd.chars().peekable();
		loop {
			while chars.next_if(|c| *c == ' ' || *c == '\t').is_some() {}
			if chars.peek().is_none() {
				return out;
			}
			let mut arg = String::new();
			let mut quoted = false;
			loop {
				let mut backslashes = 0;
				while chars.next_if_eq(&'\\').is_some() {
					backslashes += 1;
				}
				match chars.peek() {
					Some('"') => {
						arg.extend(std::iter::repeat_n('\\', backslashes / 2));
						if backslashes % 2 == 1 {
							arg.push('"');
						} else if quoted && chars.clone().nth(1) == Some('"') {
							arg.push('"');
							chars.next();
						} else {
							quoted = !quoted;
						}
						chars.next();
					},
					next => {
						arg.extend(std::iter::repeat_n('\\', backslashes));
						match next {
							None => break,
							Some(' ' | '\t') if !quoted => break,
							Some(&c) => {
								arg.push(c);
								chars.next();
							},
						}
					},
				}
			}
			out.push(arg);
		}
	}

	#[test]
	fn quoting_table() {
		let table: &[(&str, &str)] = &[
			("plain", "plain"),
			("", "\"\""),
			("two words", "\"two words\""),
			("tab\there", "\"tab\there\""),
			("a\"b", "a\\\"b"),
			("a\\b", "a\\b"),
			("a\\\\b", "a\\\\b"),
			("a\\\"b", "a\\\\\\\"b"),
			("trail\\", "trail\\"),
			("sp trail\\", "\"sp trail\\\\\""),
			("sp trail\\\\", "\"sp trail\\\\\\\\\""),
			("\"quoted\"", "\\\"quoted\\\""),
			("say \"hi\"", "\"say \\\"hi\\\"\""),
			("C:\\Program Files\\x\\", "\"C:\\Program Files\\x\\\\\""),
			("ünï cødé", "\"ünï cødé\""),
			("%PATH%", "%PATH%"),
		];
		for &(arg, want) in table {
			let got = line(&["p", arg]);
			assert_eq!(got, format!("\"p\" {want}"), "quoting {arg:?}");
			assert_eq!(parse_args(&got[4..]), vec![arg.to_owned()], "round trip of {arg:?}");
		}
	}

	#[test]
	fn whole_vectors_round_trip() {
		let argv = ["C:\\bin\\tool.exe", "", "a b", "\\\\server\\share\\", "x\"y\\\"z", " "];
		let got = line(&argv);
		assert!(got.starts_with("\"C:\\bin\\tool.exe\" "));
		let rest = &got[argv[0].len() + 3..];
		assert_eq!(
			parse_args(rest),
			argv[1..]
				.iter()
				.map(|s| (*s).to_owned())
				.collect::<Vec<_>>()
		);
	}

	#[test]
	fn unrepresentable_arguments_are_refused() {
		assert_eq!(command_line(&["p", "a\0b"]), Err(CmdlineError::Nul));
		assert_eq!(
			String::from_utf16(&command_line(&["C:/Windows/System32/cmd.exe", "/c"]).unwrap())
				.unwrap(),
			r#""C:\Windows\System32\cmd.exe" /c"#
		);
		assert!(matches!(command_line(&["p\"q"]), Err(CmdlineError::QuoteInProgram { .. })));
		assert!(matches!(
			command_line(&[&b"p"[..], &b"\xff"[..]]),
			Err(CmdlineError::NotUtf8 { .. })
		));
	}

	#[test]
	fn batch_lines_neutralize_cmd_metacharacters() {
		let bat = |args: &[&str]| {
			batch_command_line(b"C:\\s\\run.bat".as_bstr(), args)
				.map(|l| String::from_utf16(&l).unwrap())
		};
		assert_eq!(
			bat(&["plain"]).unwrap(),
			"cmd.exe /e:ON /v:OFF /d /c \"\"C:\\s\\run.bat\" plain\""
		);
		assert_eq!(
			bat(&["a&b"]).unwrap(),
			"cmd.exe /e:ON /v:OFF /d /c \"\"C:\\s\\run.bat\" \"a&b\"\""
		);
		assert_eq!(
			bat(&["%PATH%"]).unwrap(),
			"cmd.exe /e:ON /v:OFF /d /c \"\"C:\\s\\run.bat\" \"%%cd:~,%PATH%%cd:~,%\"\""
		);
		assert_eq!(
			bat(&["say \"x\""]).unwrap(),
			"cmd.exe /e:ON /v:OFF /d /c \"\"C:\\s\\run.bat\" \"say \"\"x\"\"\"\""
		);
		assert_eq!(
			bat(&["dir\\"]).unwrap(),
			"cmd.exe /e:ON /v:OFF /d /c \"\"C:\\s\\run.bat\" \"dir\\\\\"\""
		);
		assert_eq!(bat(&["a\nb"]), Err(CmdlineError::BatchNewline));
		assert!(matches!(
			batch_command_line(b"C:\\s\\".as_bstr(), &[] as &[&str]),
			Err(CmdlineError::BatchName { .. })
		));
	}

	#[test]
	fn msys_programs_get_their_arguments_whole() {
		let line = |arg: &str| {
			let line = msys_command_line(&["p", arg]).unwrap();
			String::from_utf16(&line).unwrap()
		};
		assert_eq!(line(r"a\b"), r#""p" a\b"#);
		assert_eq!(line("*.txt"), r#""p" "*.txt""#);
		assert_eq!(line(r"s/\(a\)/b/"), r#""p" "s/\\(a\\)/b/""#);
		assert_eq!(line("say \"x\""), r#""p" "say \"x\"""#);
		assert_eq!(line(r"C:\a b"), r#""p" 'C'":\\a b""#);
		assert_eq!(line(""), r#""p" """#);
	}

	#[test]
	fn batch_files_are_recognized_by_extension() {
		assert!(is_batch(b"C:\\x\\RUN.BAT"));
		assert!(is_batch(b"go.Cmd"));
		assert!(!is_batch(b"tool.exe"));
		assert!(!is_batch(b"bat"));
	}
}
