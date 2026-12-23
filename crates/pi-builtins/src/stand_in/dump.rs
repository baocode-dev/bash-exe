//! `xxd` and `hexdump`.

use std::{
	fmt::Write as _,
	io::{self, BufReader, BufWriter, Read, Write},
};

use super::{Args, Fail, Run, Takes, open};
use crate::host::Host;

/// A count as `strtol` with base 0 reads it: `16`, `0x10`, `020`; for
/// hexdump also with a `k`, `m` or `b` after it.
fn count(text: &str) -> Result<u64, Fail> {
	let bad = || Fail::new(format!("invalid number: '{text}'"));
	let (digits, unit) = match text.as_bytes().last() {
		Some(b'k' | b'K') => (&text[..text.len() - 1], 1024),
		Some(b'm' | b'M') => (&text[..text.len() - 1], 1024 * 1024),
		Some(b'b') if !text.starts_with("0x") => (&text[..text.len() - 1], 512),
		_ => (text, 1),
	};
	let value = if let Some(hex) = digits.strip_prefix("0x") {
		u64::from_str_radix(hex, 16)
	} else if digits.len() > 1 && digits.starts_with('0') {
		u64::from_str_radix(digits, 8)
	} else {
		digits.parse()
	};
	value.ok().and_then(|value| value.checked_mul(unit)).ok_or_else(bad)
}

/// Reads until `buf` is full or the input ends.
fn fill(input: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
	let mut n = 0;
	while n < buf.len() {
		match input.read(&mut buf[n..]) {
			Ok(0) => break,
			Ok(more) => n += more,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
			Err(error) => return Err(error),
		}
	}
	Ok(n)
}

const fn printable(byte: u8) -> char {
	if matches!(byte, 0x20..=0x7e) { byte as char } else { '.' }
}

/// `xxd`'s options are words with one dash (`-ps`, `-len 4`, `-l4`).
pub(super) fn xxd(host: &mut Host, argv: &[String]) -> Run {
	let (mut plain, mut reverse, mut bits, mut include, mut upper, mut little) =
		(false, false, false, false, false, false);
	let (mut columns, mut group, mut length, mut skip, mut offset) = (None, None, None, 0_i64, 0_u64);
	let mut name = None;
	let mut files = Vec::new();
	let mut rest = argv.iter();
	while let Some(arg) = rest.next() {
		if !arg.starts_with('-') || arg.len() == 1 || files.len() == 2 {
			files.push(arg.clone());
			continue;
		}
		let word = arg.trim_start_matches('-');
		match word {
			"p" | "ps" | "postscript" | "plain" => plain = true,
			"r" | "revert" => reverse = true,
			"b" | "bits" => bits = true,
			"i" | "include" => include = true,
			"u" => upper = true,
			"e" => little = true,
			"a" | "autoskip" | "C" | "capitalize" => {
				return Err(Fail::new(format!("option not supported here: {arg}")));
			},
			_ => {
				let letter = word.chars().next().unwrap_or_default();
				let digits = word.trim_start_matches(char::is_alphabetic);
				let attached = !digits.is_empty();
				let mut value = || {
					if attached {
						Ok(word[1..].to_owned())
					} else {
						rest.next().cloned().ok_or_else(|| Fail::new(format!("{arg} requires a value")))
					}
				};
				match letter {
					'c' => columns = Some(count(&value()?)? as usize),
					'g' => group = Some(count(&value()?)? as usize),
					'l' => length = Some(count(&value()?)?),
					'o' => offset = count(&value()?)?,
					'n' => name = Some(value()?),
					's' => {
						let text = value()?;
						let text = text.trim_start_matches('+');
						skip = match text.strip_prefix('-') {
							Some(back) => -(count(back)? as i64),
							None => count(text)? as i64,
						};
					},
					_ => return Err(Fail::new(format!("invalid option: {arg}"))),
				}
			},
		}
	}
	let input = files.first().map_or("-", String::as_str).to_owned();
	let mut output = Vec::new();
	let to_file = files.get(1).filter(|file| *file != "-").cloned();
	if reverse {
		let text = super::read(host, &input)?;
		let data = if plain { unhex(&text) } else { undump(&text, skip, bits)? };
		return super::write(host, to_file.as_deref().unwrap_or("-"), &data).map(|()| 0);
	}
	let mut reader = open(host, &input)?;
	if skip < 0 {
		let mut all = Vec::new();
		reader.read_to_end(&mut all)?;
		let start = all.len().saturating_sub(skip.unsigned_abs() as usize);
		skip = start as i64;
		reader = Box::new(io::Cursor::new(all.split_off(start)));
	} else {
		io::copy(&mut reader.by_ref().take(skip as u64), &mut io::sink())?;
	}
	let mut reader = BufReader::new(reader.take(length.unwrap_or(u64::MAX)));
	let mut out: Box<dyn Write + '_> =
		if to_file.is_some() { Box::new(&mut output) } else { Box::new(&mut host.stdout) };
	{
		let mut out = BufWriter::new(&mut out);
		if include {
			let name = name.or_else(|| (input != "-").then(|| input.clone())).map(|name| {
				let name: String =
					name.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
				if name.starts_with(|c: char| c.is_ascii_digit()) { format!("__{name}") } else { name }
			});
			write_include(&mut reader, &mut out, name.as_deref(), columns.unwrap_or(12), upper)?;
		} else if plain {
			let columns = columns.unwrap_or(30);
			let mut line = vec![0; if columns == 0 { 4096 } else { columns }];
			let mut any = false;
			loop {
				let n = fill(&mut reader, &mut line)?;
				if n == 0 {
					break;
				}
				any = true;
				out.write_all(hex(&line[..n], upper).as_bytes())?;
				if columns != 0 {
					out.write_all(b"\n")?;
				}
			}
			if columns == 0 && any {
				out.write_all(b"\n")?;
			}
		} else {
			let columns = columns.filter(|&c| c > 0).unwrap_or(if bits { 6 } else { 16 });
			let group = match group {
				Some(0) => columns,
				Some(group) => group,
				None if bits => 1,
				None if little => 4,
				None => 2,
			};
			let digits = if bits { 8 } else { 2 };
			let width = columns * digits + columns.div_ceil(group);
			let mut line = vec![0; columns];
			let mut at = skip as u64 + offset;
			loop {
				let n = fill(&mut reader, &mut line)?;
				if n == 0 {
					break;
				}
				let mut text = String::new();
				for chunk in line[..n].chunks(group) {
					let mut bytes = chunk.to_vec();
					if little {
						text.push_str(&" ".repeat((group - chunk.len()) * digits));
						bytes.reverse();
					}
					if bits {
						for byte in bytes {
							let _ = write!(text, "{byte:08b}");
						}
					} else {
						text.push_str(&hex(&bytes, upper));
					}
					text.push(' ');
				}
				let side: String = line[..n].iter().map(|&byte| printable(byte)).collect();
				writeln!(out, "{at:08x}: {text:<width$} {side}")?;
				at += n as u64;
			}
		}
		out.flush()?;
	}
	drop(out);
	if let Some(file) = to_file {
		super::write(host, &file, &output)?;
	}
	Ok(0)
}

fn hex(bytes: &[u8], upper: bool) -> String {
	if upper { ::hex::encode_upper(bytes) } else { ::hex::encode(bytes) }
}

fn write_include(
	input: &mut dyn Read,
	out: &mut dyn Write,
	name: Option<&str>,
	columns: usize,
	upper: bool,
) -> io::Result<()> {
	let mut data = Vec::new();
	input.read_to_end(&mut data)?;
	if let Some(name) = name {
		writeln!(out, "unsigned char {name}[] = {{")?;
	}
	let rows: Vec<String> = data
		.chunks(columns.max(1))
		.map(|row| {
			let row: Vec<String> = row
				.iter()
				.map(|byte| if upper { format!("0X{byte:02X}") } else { format!("0x{byte:02x}") })
				.collect();
			format!("  {}", row.join(", "))
		})
		.collect();
	if !rows.is_empty() {
		writeln!(out, "{}", rows.join(",\n"))?;
	}
	if let Some(name) = name {
		writeln!(out, "}};\nunsigned int {name}_len = {};", data.len())?;
	}
	Ok(())
}

/// The bytes of plain hex, whatever is between the digits.
fn unhex(text: &[u8]) -> Vec<u8> {
	let digits: Vec<u8> =
		text.iter().filter_map(|&byte| (byte as char).to_digit(16)).map(|d| d as u8).collect();
	digits.as_chunks::<2>().0.iter().map(|[high, low]| high << 4 | low).collect()
}

/// The bytes of a dump, each line's at its offset less `skip`.
fn undump(text: &[u8], skip: i64, bits: bool) -> Result<Vec<u8>, Fail> {
	let mut data: Vec<u8> = Vec::new();
	for line in super::lines(text, b'\n') {
		let line = String::from_utf8_lossy(line);
		let Some((at, rest)) = line.split_once(':') else { continue };
		let at = i64::from_str_radix(at.trim(), 16)
			.map_err(|_| Fail::new(format!("not a dump line: {line}")))?;
		let at = usize::try_from(at - skip).map_err(|_| Fail::new("offset before the start"))?;
		// Two spaces end the bytes.
		let rest = rest.strip_prefix(' ').unwrap_or(rest);
		let bytes = rest.split("  ").next().unwrap_or("");
		let row = if bits {
			bytes.split(' ').filter_map(|byte| u8::from_str_radix(byte, 2).ok()).collect()
		} else {
			unhex(bytes.as_bytes())
		};
		if data.len() < at + row.len() {
			data.resize(at + row.len(), 0);
		}
		data[at..at + row.len()].copy_from_slice(&row);
	}
	Ok(data)
}

pub(super) fn hexdump(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "bCcdovxn:s:e:f:", &[
		("canonical", Takes::Nothing, 'C'),
		("length", Takes::Value, 'n'),
		("skip", Takes::Value, 's'),
		("no-squeezing", Takes::Nothing, 'v'),
		("one-byte-octal", Takes::Nothing, 'b'),
		("one-byte-char", Takes::Nothing, 'c'),
		("two-bytes-decimal", Takes::Nothing, 'd'),
		("two-bytes-octal", Takes::Nothing, 'o'),
		("two-bytes-hex", Takes::Nothing, 'x'),
	])?;
	if args.has('e') || args.has('f') {
		return Err(Fail::new("format strings (-e, -f) are not supported here"));
	}
	let form = args
		.options
		.iter()
		.rev()
		.find_map(|(letter, _)| "bCcdox".contains(*letter).then_some(*letter))
		.unwrap_or(' ');
	let skip = args.value('s').map_or(Ok(0), count)?;
	let length = args.value('n').map_or(Ok(u64::MAX), count)?;
	let mut input: Box<dyn Read> = Box::new(io::empty());
	for file in args.files() {
		match open(host, &file) {
			Ok(next) => input = Box::new(input.chain(next)),
			Err(fail) => host.error(fail.message, 1),
		}
	}
	io::copy(&mut input.by_ref().take(skip), &mut io::sink())?;
	let mut input = BufReader::new(input.take(length));
	let mut out = BufWriter::new(&mut host.stdout);
	let mut at = skip;
	let mut line = [0; 16];
	let mut before: Option<[u8; 16]> = None;
	let mut starred = false;
	loop {
		let n = fill(&mut input, &mut line)?;
		if n == 0 {
			break;
		}
		if n == 16 && before == Some(line) && !args.has('v') {
			if !starred {
				out.write_all(b"*\n")?;
				starred = true;
			}
			at += 16;
			continue;
		}
		starred = false;
		before = (n == 16).then_some(line);
		let bytes = &line[..n];
		let mut text = String::new();
		match form {
			'C' => {
				for (index, byte) in bytes.iter().enumerate() {
					let _ = write!(text, "{}{byte:02x}", if index % 8 == 0 { "  " } else { " " });
				}
				let side: String = bytes.iter().map(|&byte| printable(byte)).collect();
				writeln!(out, "{at:08x}{text:<50}  |{side}|")?;
			},
			'b' | 'c' => {
				for &byte in bytes {
					let _ = match byte {
						_ if form == 'b' => write!(text, " {byte:03o}"),
						0 => write!(text, "  \\0"),
						7 => write!(text, "  \\a"),
						8 => write!(text, "  \\b"),
						9 => write!(text, "  \\t"),
						10 => write!(text, "  \\n"),
						11 => write!(text, "  \\v"),
						12 => write!(text, "  \\f"),
						13 => write!(text, "  \\r"),
						0x20..=0x7e => write!(text, "   {}", byte as char),
						_ => write!(text, " {byte:03o}"),
					};
				}
				writeln!(out, "{at:07x}{text:<64}")?;
			},
			_ => {
				for pair in bytes.chunks(2) {
					let value = u16::from_le_bytes([pair[0], pair.get(1).copied().unwrap_or(0)]);
					let _ = match form {
						'x' => write!(text, "    {value:04x}"),
						'd' => write!(text, "   {value:05}"),
						'o' => write!(text, "  {value:06o}"),
						_ => write!(text, " {value:04x}"),
					};
				}
				let width = if form == ' ' { 40 } else { 64 };
				writeln!(out, "{at:07x}{text:<width$}")?;
			},
		}
		at += n as u64;
	}
	if at > skip {
		if form == 'C' { writeln!(out, "{at:08x}") } else { writeln!(out, "{at:07x}") }?;
	}
	out.flush()?;
	drop(out);
	Ok(host.exit_code())
}
