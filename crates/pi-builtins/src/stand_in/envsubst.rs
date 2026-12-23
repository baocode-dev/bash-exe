//! `envsubst`: `$NAME` and `${NAME}` replaced by the environment's values.

use std::io::{Read, Write};

use super::{Args, Fail, Run, Takes};
use crate::host::Host;

pub(super) fn run(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "v", &[("variables", Takes::Nothing, 'v')])?;
	let format = match args.operands.as_slice() {
		[] if args.has('v') => return Err(Fail::new("missing arguments")),
		[] => None,
		[format] => Some(format.as_bytes()),
		_ => return Err(Fail::new("too many arguments")),
	};
	let mut only = Vec::new();
	if let Some(mut rest) = format {
		while let Some((_, name, after)) = next(rest) {
			only.push(name);
			rest = after;
		}
	}
	let mut out = Vec::new();
	if args.has('v') {
		for name in only {
			out.extend_from_slice(name.as_bytes());
			out.push(b'\n');
		}
	} else {
		let mut input = Vec::new();
		host.stdin.read_to_end(&mut input)?;
		let mut rest = input.as_slice();
		while let Some((before, name, after)) = next(rest) {
			if format.is_none() || only.contains(&name) {
				out.extend_from_slice(before);
				out.extend_from_slice(host.var(name).unwrap_or_default().as_bytes());
			} else {
				out.extend_from_slice(&rest[..rest.len() - after.len()]);
			}
			rest = after;
		}
		out.extend_from_slice(rest);
	}
	host.stdout.write_all(&out)?;
	Ok(0)
}

/// The first variable in `text`: what is before it, its name, what follows.
fn next(text: &[u8]) -> Option<(&[u8], &str, &[u8])> {
	let mut from = 0;
	loop {
		let at = from + text[from..].iter().position(|&byte| byte == b'$')?;
		from = at + 1;
		let braced = text.get(from) == Some(&b'{');
		let start = from + usize::from(braced);
		let len = text[start..]
			.iter()
			.take_while(|byte| byte.is_ascii_alphanumeric() || **byte == b'_')
			.count();
		let end = start + len;
		if len == 0 || text[start].is_ascii_digit() || (braced && text.get(end) != Some(&b'}')) {
			continue;
		}
		let name = std::str::from_utf8(&text[start..end]).ok()?;
		return Some((&text[..at], name, &text[end + usize::from(braced)..]));
	}
}
