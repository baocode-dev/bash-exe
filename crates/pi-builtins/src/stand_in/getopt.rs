//! `getopt` (util-linux).

use std::io::Write;

use super::{Args, Fail, Run, Takes, find_long, short_takes};
use crate::host::Host;

pub(super) fn run(host: &mut Host, argv: &[String]) -> Run {
	// `getopt OPTSTRING PARAMETERS`, the old form: nothing is quoted.
	let old = argv.first().is_some_and(|arg| !arg.starts_with('-'));
	let (short, long, name, quiet, no_output, unquoted, alternative, parameters);
	let own;
	if old {
		(short, long, name) = (argv[0].as_str(), Vec::new(), "getopt");
		(quiet, no_output, unquoted, alternative) = (false, false, true, false);
		parameters = &argv[1..];
	} else {
		// Its own options end at the first operand.
		let mut end = 0;
		while let Some(arg) = argv.get(end).filter(|arg| arg.len() > 1 && arg.starts_with('-')) {
			end += 1;
			if arg == "--" {
				break;
			}
			let takes_next = match arg.as_str() {
				"--options" | "--longoptions" | "--long" | "--name" | "--shell" => true,
				_ if arg.starts_with("--") => false,
				_ => arg.find(['o', 'l', 'n', 's']).is_some_and(|at| at + 1 == arg.len()),
			};
			end += usize::from(takes_next);
		}
		let end = end.min(argv.len());
		own = Args::parse(&argv[..end], "o:l:n:s:aqQTuV", &[
			("options", Takes::Value, 'o'),
			("longoptions", Takes::Value, 'l'),
			("name", Takes::Value, 'n'),
			("shell", Takes::Value, 's'),
			("alternative", Takes::Nothing, 'a'),
			("quiet", Takes::Nothing, 'q'),
			("quiet-output", Takes::Nothing, 'Q'),
			("test", Takes::Nothing, 'T'),
			("unquoted", Takes::Nothing, 'u'),
		])
		.map_err(|fail| Fail { code: 2, ..fail })?;
		if own.has('T') {
			return Ok(4);
		}
		let mut rest = &argv[end..];
		short = match own.value('o') {
			Some(short) => short,
			None => {
				let Some((first, others)) = rest.split_first() else {
					return Err(Fail { message: "missing optstring argument".into(), code: 2 });
				};
				rest = others;
				first
			},
		};
		long = own
			.options
			.iter()
			.filter(|(letter, _)| *letter == 'l')
			.flat_map(|(_, names)| names.split([',', ' ', '\t', '\n']))
			.filter(|name| !name.is_empty())
			.map(|name| {
				if let Some(name) = name.strip_suffix("::") {
					(name, Takes::Optional, ' ')
				} else if let Some(name) = name.strip_suffix(':') {
					(name, Takes::Value, ' ')
				} else {
					(name, Takes::Nothing, ' ')
				}
			})
			.collect::<Vec<_>>();
		name = own.value('n').unwrap_or("getopt");
		(quiet, no_output) = (own.has('q'), own.has('Q'));
		(unquoted, alternative) = (own.has('u'), own.has('a'));
		parameters = rest;
	}

	let quote = |text: &str| {
		if unquoted { text.to_owned() } else { format!("'{}'", text.replace('\'', r"'\''")) }
	};
	let (in_place, stop_early) = (short.starts_with('-'), short.starts_with('+'));
	let short = short.trim_start_matches(['-', '+']);
	let silent = quiet || short.starts_with(':');
	let mut out = String::new();
	let mut operands = Vec::new();
	let mut errors = Vec::new();
	let mut rest = parameters.iter();
	while let Some(arg) = rest.next() {
		if arg == "--" {
			operands.extend(rest.cloned());
			break;
		}
		let dashes = if arg.starts_with("--") { 2 } else { usize::from(arg.starts_with('-')) };
		let text = &arg[dashes..];
		let known_letter = text.chars().next().is_some_and(|c| short_takes(short, c).is_some());
		if dashes == 2 || (alternative && dashes == 1 && text.len() > 1 && !known_letter) {
			let (option, value) =
				text.split_once('=').map_or((text, None), |(name, value)| (name, Some(value)));
			match find_long(option, &long) {
				Err(fail) => errors.push(fail.message),
				Ok((full, Takes::Nothing, _)) if value.is_some() => {
					errors.push(format!("option '--{full}' doesn't allow an argument"));
				},
				Ok((full, Takes::Nothing, _)) => out.push_str(&format!(" --{full}")),
				Ok((full, takes, _)) => match value.or_else(|| {
					if takes == Takes::Value { rest.next().map(String::as_str) } else { Some("") }
				}) {
					Some(value) => out.push_str(&format!(" --{full} {}", quote(value))),
					None => errors.push(format!("option '--{full}' requires an argument")),
				},
			}
		} else if dashes == 1 && !text.is_empty() {
			let mut letters = text.chars();
			while let Some(letter) = letters.next() {
				match short_takes(short, letter) {
					None => errors.push(format!("invalid option -- '{letter}'")),
					Some(Takes::Nothing) => out.push_str(&format!(" -{letter}")),
					Some(takes) => {
						let attached = std::mem::replace(&mut letters, "".chars()).as_str();
						let value = if !attached.is_empty() || takes == Takes::Optional {
							Some(attached)
						} else {
							rest.next().map(String::as_str)
						};
						match value {
							Some(value) => out.push_str(&format!(" -{letter} {}", quote(value))),
							None => errors.push(format!("option requires an argument -- '{letter}'")),
						}
					},
				}
			}
		} else if in_place {
			out.push_str(&format!(" {}", quote(arg)));
		} else {
			operands.push(arg.clone());
			if stop_early || host.var("POSIXLY_CORRECT").is_some() {
				operands.extend(rest.cloned());
				break;
			}
		}
	}
	out.push_str(" --");
	for operand in &operands {
		out.push(' ');
		out.push_str(&quote(operand));
	}
	if !silent {
		for error in &errors {
			writeln!(host.stderr, "{name}: {error}")?;
		}
	}
	if !no_output {
		writeln!(host.stdout, "{out}")?;
	}
	Ok(i32::from(!errors.is_empty()))
}
