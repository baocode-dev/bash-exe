//! `split` and `csplit`.

use std::io::{BufRead as _, BufReader, Write};

use super::{Args, Fail, Run, Takes, open, read};
use crate::{
	bre::{Backrefs, bre_to_ere},
	host::Host,
};

/// `10`, `4k`, `1MB`, `512b`.
fn size(text: &str) -> Result<usize, Fail> {
	let digits = text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len());
	let (number, unit) = text.split_at(digits);
	let power = |base: usize, unit: &str| {
		"KMGTPE".find(&unit[..1].to_uppercase()).and_then(|at| base.checked_pow(at as u32 + 1))
	};
	let unit = match unit {
		"" => Some(1),
		"b" => Some(512),
		_ if !unit.is_ascii() => None,
		_ if unit.len() == 1 || unit.ends_with("iB") && unit.len() == 3 => power(1024, unit),
		_ if unit.ends_with('B') && unit.len() == 2 => power(1000, unit),
		_ => None,
	};
	let number = if number.is_empty() { Some(1) } else { number.parse::<usize>().ok() };
	number
		.zip(unit)
		.and_then(|(number, unit)| number.checked_mul(unit))
		.filter(|&size| size > 0)
		.ok_or_else(|| Fail::new(format!("invalid number: '{text}'")))
}

/// The output files, named one after the other.
struct Pieces<'a> {
	args:   &'a Args,
	prefix: String,
	index:  usize,
	/// Letters or digits in a suffix, when fixed.
	width:  Option<usize>,
}

impl Pieces<'_> {
	fn name(&self) -> Result<String, Fail> {
		let base = if self.args.has('x') {
			16
		} else if self.args.has('d') {
			10
		} else {
			26
		};
		let digit = |value: usize| {
			if base == 26 {
				(b'a' + value as u8) as char
			} else {
				char::from_digit(value as u32, 16).unwrap_or('0')
			}
		};
		let spell = |mut index: usize, width: usize| {
			let mut suffix = vec!['0'; width];
			for place in suffix.iter_mut().rev() {
				*place = digit(index % base);
				index /= base;
			}
			(index == 0).then(|| suffix.into_iter().collect::<String>())
		};
		let start = ['d', 'x']
			.iter()
			.find_map(|&letter| self.args.value(letter).filter(|value| !value.is_empty()))
			.map_or(Ok(0), |value| usize::from_str_radix(value, base as u32))
			.map_err(|_| Fail::new("invalid start value"))?;
		let index = self.index + start;
		let suffix = if let Some(width) = self.width {
			spell(index, width).ok_or_else(|| Fail::new("output file suffixes exhausted"))?
		} else {
			// Longer ones begin where the short end: aa..yz, zaaa..zyzz, ….
			let (mut index, mut width, mut lead) = (index, 2, String::new());
			loop {
				let room = base.pow(width as u32) - base.pow(width as u32 - 1);
				if index < room {
					break format!("{lead}{}", spell(index, width).unwrap_or_default());
				}
				index -= room;
				lead.push(digit(base - 1));
				width += 1;
			}
		};
		let extra = self.args.value('A').unwrap_or("");
		Ok(format!("{}{suffix}{extra}", self.prefix))
	}

	fn write(&mut self, host: &mut Host, data: &[u8]) -> Result<(), Fail> {
		if data.is_empty() && self.args.has('e') {
			return Ok(());
		}
		let name = self.name()?;
		self.index += 1;
		if self.args.has('V') {
			writeln!(host.stdout, "creating file '{name}'")?;
		}
		super::write(host, &name, data)
	}
}

pub(super) fn split(host: &mut Host, argv: &[String]) -> Run {
	// `split -100`: lines.
	let argv: Vec<String> = argv
		.iter()
		.map(|arg| match arg.strip_prefix('-') {
			Some(count) if !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()) => {
				format!("-l{count}")
			},
			_ => arg.clone(),
		})
		.collect();
	let args = Args::parse(&argv, "a:b:C:dl:n:t:ex", &[
		("suffix-length", Takes::Value, 'a'),
		("bytes", Takes::Value, 'b'),
		("line-bytes", Takes::Value, 'C'),
		("lines", Takes::Value, 'l'),
		("number", Takes::Value, 'n'),
		("numeric-suffixes", Takes::Optional, 'd'),
		("hex-suffixes", Takes::Optional, 'x'),
		("additional-suffix", Takes::Value, 'A'),
		("elide-empty-files", Takes::Nothing, 'e'),
		("separator", Takes::Value, 't'),
		("verbose", Takes::Nothing, 'V'),
	])?;
	let source = args.operands.first().map_or("-", String::as_str);
	let prefix = args.operands.get(1).map_or("x", String::as_str).to_owned();
	let end = match args.value('t') {
		None => b'\n',
		Some("\\0") => 0,
		Some(text) if text.len() == 1 => text.as_bytes()[0],
		Some(text) => return Err(Fail::new(format!("multi-character separator '{text}'"))),
	};
	let mut pieces = Pieces { args: &args, prefix, index: 0, width: args.number('a')?.filter(|&n| n > 0) };
	if let Some(chunks) = args.value('n') {
		return split_number(host, &args, &mut pieces, source, chunks, end);
	}
	let mut input = BufReader::with_capacity(256 * 1024, open(host, source)?);
	let mut piece = Vec::new();
	let limit = match (args.value('b'), args.value('C')) {
		(Some(bytes), _) | (None, Some(bytes)) => Some(size(bytes)?),
		_ => None,
	};
	let whole_lines = args.has('C');
	let per_file = args.value('l').map_or(Ok(1000), size)?;
	let mut count = 0;
	loop {
		if host.is_cancelled() {
			return Ok(130);
		}
		if let (Some(limit), false) = (limit, whole_lines) {
			let ready = input.fill_buf()?;
			if ready.is_empty() {
				break;
			}
			let take = ready.len().min(limit - piece.len());
			piece.extend_from_slice(&ready[..take]);
			input.consume(take);
			if piece.len() == limit {
				pieces.write(host, &piece)?;
				piece.clear();
			}
			continue;
		}
		let mut line = Vec::new();
		if input.read_until(end, &mut line)? == 0 {
			break;
		}
		if let Some(limit) = limit {
			if !piece.is_empty() && piece.len() + line.len() > limit {
				pieces.write(host, &piece)?;
				piece.clear();
			}
			let mut line = line.as_slice();
			while line.len() > limit {
				pieces.write(host, &line[..limit])?;
				line = &line[limit..];
			}
			piece.extend_from_slice(line);
			continue;
		}
		piece.extend_from_slice(&line);
		count += 1;
		if count == per_file {
			pieces.write(host, &piece)?;
			piece.clear();
			count = 0;
		}
	}
	if !piece.is_empty() {
		pieces.write(host, &piece)?;
	}
	Ok(0)
}

/// `-n N`, `K/N`, `l/N`, `l/K/N`, `r/N`, `r/K/N`.
fn split_number(
	host: &mut Host,
	args: &Args,
	pieces: &mut Pieces<'_>,
	source: &str,
	chunks: &str,
	end: u8,
) -> Run {
	let bad = || Fail::new(format!("invalid number of chunks: '{chunks}'"));
	let (kind, rest) = match chunks.split_once('/') {
		Some((kind @ ("l" | "r"), rest)) => (kind, rest),
		_ => ("", chunks),
	};
	let (only, total) = match rest.split_once('/') {
		Some((only, total)) => (Some(only.parse::<usize>().map_err(|_| bad())?), total),
		None => (None, rest),
	};
	let total: usize = total.parse().ok().filter(|&n| n > 0).ok_or_else(bad)?;
	if only.is_some_and(|only| only == 0 || only > total) {
		return Err(bad());
	}
	let data = read(host, source)?;
	let mut parts = vec![Vec::new(); total];
	let chunk = data.len() / total;
	match kind {
		"r" => {
			for (index, line) in data.split_inclusive(|&byte| byte == end).enumerate() {
				parts[index % total].extend_from_slice(line);
			}
		},
		"l" => {
			// A line belongs to the chunk its first byte is in.
			let mut at = 0_usize;
			for line in data.split_inclusive(|&byte| byte == end) {
				let index = at.checked_div(chunk).unwrap_or(at).min(total - 1);
				parts[index].extend_from_slice(line);
				at += line.len();
			}
		},
		_ => {
			let extra = data.len() % total;
			let mut rest = data.as_slice();
			for (index, part) in parts.iter_mut().enumerate() {
				let (own, after) = rest.split_at(chunk + usize::from(index < extra));
				part.extend_from_slice(own);
				rest = after;
			}
		},
	}
	if let Some(only) = only {
		host.stdout.write_all(&parts[only - 1])?;
		return Ok(0);
	}
	// As many letters as the last name needs.
	if pieces.width.is_none() {
		let base: usize = if args.has('d') { 10 } else if args.has('x') { 16 } else { 26 };
		let mut width = 2;
		while base.pow(width) < total {
			width += 1;
		}
		pieces.width = Some(width as usize);
	}
	for part in &parts {
		pieces.write(host, part)?;
	}
	Ok(0)
}

pub(super) fn csplit(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "f:b:n:ksqz", &[
		("prefix", Takes::Value, 'f'),
		("suffix-format", Takes::Value, 'b'),
		("digits", Takes::Value, 'n'),
		("keep-files", Takes::Nothing, 'k'),
		("quiet", Takes::Nothing, 's'),
		("silent", Takes::Nothing, 's'),
		("elide-empty-files", Takes::Nothing, 'z'),
	])?;
	let [source, patterns @ ..] = args.operands.as_slice() else {
		return Err(Fail::new("missing operand"));
	};
	if patterns.is_empty() {
		return Err(Fail::new(format!("missing operand after '{source}'")));
	}
	let data = read(host, source)?;
	let lines: Vec<&[u8]> = data.split_inclusive(|&byte| byte == b'\n').collect();
	let digits = args.number('n')?.unwrap_or(2);
	let prefix = args.value('f').unwrap_or("xx");
	let name = |index: usize| match args.value('b') {
		// `%02d.txt` and the like.
		Some(format) => {
			let (before, rest) = format.split_once('%').unwrap_or((format, ""));
			let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
			let (width, after) = rest.split_at(end);
			let after = after.get(1..).unwrap_or("");
			let size = width.trim_start_matches('0').parse().unwrap_or(0);
			if width.starts_with('0') {
				format!("{prefix}{before}{index:0size$}{after}")
			} else {
				format!("{prefix}{before}{index:size$}{after}")
			}
		},
		None => format!("{prefix}{index:0digits$}"),
	};
	// The pieces, as ranges of lines.
	let mut pieces: Vec<(usize, usize)> = Vec::new();
	let mut at = 0;
	let mut failure = None;
	let mut index = 0;
	// After a match, the next search starts past the line it was on.
	let mut search_from = 0;
	'patterns: while index < patterns.len() {
		let pattern = &patterns[index];
		index += 1;
		let repeat = patterns.get(index).and_then(|next| {
			let count = next.strip_prefix('{')?.strip_suffix('}')?;
			Some(if count == "*" { usize::MAX } else { count.parse().ok()? })
		});
		index += usize::from(repeat.is_some());
		let first = pattern.chars().next().unwrap_or_default();
		if first == '/' || first == '%' {
			let end = pattern.rfind(first).filter(|&end| end > 0);
			let end = end.ok_or_else(|| Fail::new(format!("{pattern}: closing delimiter missing")))?;
			let offset: isize = match pattern[end + 1..].trim_start_matches('+') {
				"" => 0,
				text => text.parse().map_err(|_| Fail::new(format!("{pattern}: integer expected after delimiter")))?,
			};
			let regex = bre_to_ere(&pattern[1..end], Backrefs::Supported)
				.map_err(|error| error.message().to_owned())
				.and_then(|ere| fancy_regex::Regex::new(&ere).map_err(|error| error.to_string()))
				.map_err(|error| Fail::new(format!("{pattern}: invalid regular expression: {error}")))?;
			let mut times = repeat.map_or(1, |n| n.saturating_add(1));
			while times > 0 {
				let found = (search_from..lines.len()).find(|&line| {
					let text = String::from_utf8_lossy(lines[line]);
					regex.is_match(text.trim_end_matches(['\n', '\r'])).unwrap_or(false)
				});
				let Some(line) = found else {
					if repeat != Some(usize::MAX) {
						failure = Some(format!("'{pattern}': match not found"));
					}
					break;
				};
				let cut = line.saturating_add_signed(offset).min(lines.len());
				if cut < at {
					failure = Some(format!("'{pattern}': line number out of range"));
					break 'patterns;
				}
				if first == '/' {
					pieces.push((at, cut));
				}
				at = cut;
				search_from = line + 1;
				times -= 1;
			}
			if failure.is_some() {
				break;
			}
		} else {
			let step: usize = pattern
				.parse()
				.ok()
				.filter(|&n| n > 0)
				.ok_or_else(|| Fail::new(format!("'{pattern}': invalid pattern")))?;
			let times = repeat.map_or(1, |n| n.saturating_add(1));
			for time in 1..=times {
				let cut = (step * time) - 1;
				if cut > lines.len() || (cut == lines.len() && repeat == Some(usize::MAX)) || cut < at {
					if repeat != Some(usize::MAX) {
						failure = Some(format!("'{pattern}': line number out of range"));
					}
					break;
				}
				pieces.push((at, cut));
				at = cut;
				search_from = search_from.max(cut);
			}
			if failure.is_some() {
				break;
			}
		}
	}
	pieces.push((at, lines.len()));
	if let Some(message) = &failure
		&& !args.has('k')
	{
		// The sizes, as GNU tells them before it takes the pieces back.
		for &(from, to) in pieces.iter().filter(|_| !args.has('s') && !args.has('q')) {
			writeln!(host.stdout, "{}", lines[from..to].concat().len())?;
		}
		return Err(Fail::new(message.clone()));
	}
	let mut count = 0;
	for (from, to) in pieces {
		let piece = lines[from..to].concat();
		if piece.is_empty() && args.has('z') {
			continue;
		}
		super::write(host, &name(count), &piece)?;
		count += 1;
		if !args.has('s') && !args.has('q') {
			writeln!(host.stdout, "{}", piece.len())?;
		}
	}
	failure.map_or(Ok(0), |message| Err(Fail::new(message)))
}
