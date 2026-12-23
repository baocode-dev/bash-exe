//! `patch`, for unified diffs (`diff -u`, `git diff`).

use std::io::Write;

use super::{Args, Fail, Run, Takes, join, read};
use crate::host::Host;

struct Hunk {
	/// First line of the old and of the new text, from 1.
	old_start: usize,
	new_start: usize,
	/// ` `, `-` or `+`, and the line with its end.
	lines:     Vec<(u8, Vec<u8>)>,
	header:    Vec<u8>,
}

impl Hunk {
	/// The lines before (`-`) or after (`+`) the change.
	fn side(&self, sign: u8) -> Vec<&[u8]> {
		self
			.lines
			.iter()
			.filter(|(kind, _)| *kind == b' ' || *kind == sign)
			.map(|(_, line)| line.as_slice())
			.collect()
	}

	fn reversed(mut self) -> Self {
		std::mem::swap(&mut self.old_start, &mut self.new_start);
		for (kind, _) in &mut self.lines {
			*kind = match *kind {
				b'-' => b'+',
				b'+' => b'-',
				other => other,
			};
		}
		self
	}
}

#[derive(Default)]
struct FilePatch {
	old:     String,
	new:     String,
	/// Its `---` and `+++` lines.
	header:  [Vec<u8>; 2],
	renamed: Option<(String, String)>,
	hunks:   Vec<Hunk>,
}

/// A file name in a header: up to a tab, out of git's quotes.
fn header_name(text: &[u8]) -> String {
	let text = String::from_utf8_lossy(text);
	let text = text.trim_end_matches(['\n', '\r']);
	if let Some(quoted) = text.strip_prefix('"') {
		// Git's C quoting: `\303\251`, `\"`.
		let mut bytes = Vec::new();
		let mut rest = quoted.bytes().peekable();
		while let Some(byte) = rest.next() {
			match byte {
				b'"' => break,
				b'\\' => {
					let mut value = 0_u32;
					let mut digits = 0;
					while digits < 3
						&& let Some(digit) = rest.peek().and_then(|b| (*b as char).to_digit(8))
					{
						value = value * 8 + digit;
						digits += 1;
						rest.next();
					}
					if digits > 0 {
						bytes.push(value as u8);
					} else {
						bytes.push(match rest.next() {
							Some(b'n') => b'\n',
							Some(b't') => b'\t',
							Some(other) => other,
							None => break,
						});
					}
				},
				_ => bytes.push(byte),
			}
		}
		return String::from_utf8_lossy(&bytes).into_owned();
	}
	text.split('\t').next().unwrap_or("").trim_end().to_owned()
}

/// `-12,3 +14,5 @@`: starts and counts.
fn ranges(header: &str) -> Option<[usize; 4]> {
	let mut words = header.split(' ');
	let mut range = |sign| {
		let word = words.next()?.strip_prefix(sign)?;
		let (start, count) = word.split_once(',').unwrap_or((word, "1"));
		Some((start.parse().ok()?, count.parse().ok()?))
	};
	let ((a, b), (c, d)) = (range('-')?, range('+')?);
	Some([a, b, c, d])
}

fn parse(patch: &[u8]) -> Result<Vec<FilePatch>, Fail> {
	let lines: Vec<&[u8]> = patch.split_inclusive(|&byte| byte == b'\n').collect();
	let mut files: Vec<FilePatch> = Vec::new();
	let mut at = 0;
	let mut from = None;
	while at < lines.len() {
		let line = lines[at];
		let next = lines.get(at + 1).copied().unwrap_or_default();
		if line.starts_with(b"--- ") && next.starts_with(b"+++ ") {
			let (old, new) = (header_name(&line[4..]), header_name(&next[4..]));
			let header = [line[4..].to_vec(), next[4..].to_vec()];
			// A rename's own entry takes the hunks that follow it.
			match files.last_mut() {
				Some(last) if last.renamed.is_some() && last.hunks.is_empty() => {
					(last.old, last.new, last.header) = (old, new, header);
				},
				_ => files.push(FilePatch { old, new, header, ..FilePatch::default() }),
			}
			at += 2;
		} else if let Some(name) = line.strip_prefix(b"rename from ") {
			from = Some(header_name(name));
			at += 1;
		} else if let Some(name) = line.strip_prefix(b"rename to ") {
			if let Some(from) = from.take() {
				let renamed = Some((from, header_name(name)));
				files.push(FilePatch { renamed, ..FilePatch::default() });
			}
			at += 1;
		} else if line.starts_with(b"GIT binary patch") {
			return Err(Fail { message: "git binary patches are not supported here".into(), code: 2 });
		} else if line.starts_with(b"*** ") && next.starts_with(b"--- ") {
			let message = "only unified diffs are supported here (diff -u)".into();
			return Err(Fail { message, code: 2 });
		} else if let Some(header) = line.strip_prefix(b"@@ ") {
			let malformed = |at: usize| Fail {
				message: format!("**** malformed patch at line {}", at + 1),
				code:    2,
			};
			let [old_start, mut old, new_start, mut new] =
				ranges(&String::from_utf8_lossy(header)).ok_or_else(|| malformed(at))?;
			let mut hunk = Hunk { old_start, new_start, lines: Vec::new(), header: line.to_vec() };
			at += 1;
			while old > 0 || new > 0 {
				let line = lines.get(at).copied().ok_or_else(|| malformed(at))?;
				// Mail and editors strip the blank of an empty context line.
				let (kind, text) = match line {
					[kind @ (b' ' | b'-' | b'+'), text @ ..] => (*kind, text),
					b"\n" | b"\r\n" => (b' ', line),
					_ if line.starts_with(b"\\") => {
						no_newline(&mut hunk);
						at += 1;
						continue;
					},
					_ => return Err(malformed(at)),
				};
				old = if kind == b'+' { old } else { old.checked_sub(1).ok_or_else(|| malformed(at))? };
				new = if kind == b'-' { new } else { new.checked_sub(1).ok_or_else(|| malformed(at))? };
				hunk.lines.push((kind, text.to_vec()));
				at += 1;
			}
			if lines.get(at).is_some_and(|line| line.starts_with(b"\\")) {
				no_newline(&mut hunk);
				at += 1;
			}
			if files.is_empty() {
				files.push(FilePatch::default());
			}
			files.last_mut().expect("pushed above").hunks.push(hunk);
		} else {
			at += 1;
		}
	}
	Ok(files)
}

/// `\ No newline at end of file`: about the line before.
fn no_newline(hunk: &mut Hunk) {
	if let Some((_, line)) = hunk.lines.last_mut()
		&& line.ends_with(b"\n")
	{
		line.pop();
	}
}

/// `path` less its first `count` components; without a count, its last.
fn strip(path: &str, count: Option<usize>) -> Option<String> {
	if path == "/dev/null" {
		return None;
	}
	let Some(count) = count else { return Some(super::base_name(path).to_owned()) };
	let mut rest = path;
	for _ in 0..count {
		rest = rest.split_once('/')?.1.trim_start_matches('/');
	}
	(!rest.is_empty()).then(|| rest.to_owned())
}

fn same(a: &[u8], b: &[u8], loose: bool) -> bool {
	if loose {
		// `-l`: any run of blanks matches any other.
		let words = |line: &[u8]| -> Vec<Vec<u8>> {
			line
				.split(u8::is_ascii_whitespace)
				.filter(|word| !word.is_empty())
				.map(<[u8]>::to_vec)
				.collect()
		};
		return words(a) == words(b);
	}
	// The patch or the file may have been saved with the other line ends.
	fn text(line: &[u8]) -> &[u8] {
		line.strip_suffix(b"\r\n").or_else(|| line.strip_suffix(b"\n")).unwrap_or(line)
	}
	a == b || (a.ends_with(b"\n") == b.ends_with(b"\n") && text(a) == text(b))
}

/// Where `hunk` fits in `file`, nearest to `expected` and not before `from`:
/// the place and how many context lines at each end were left out.
fn find(
	file: &[Vec<u8>],
	hunk: &Hunk,
	expected: usize,
	from: usize,
	fuzz: usize,
	loose: bool,
) -> Option<(usize, usize, usize)> {
	let old = hunk.side(b'-');
	let lead = hunk.lines.iter().take_while(|(kind, _)| *kind == b' ').count();
	let tail = hunk.lines.iter().rev().take_while(|(kind, _)| *kind == b' ').count();
	for fuzz in 0..=fuzz {
		let (cut_lead, cut_tail) = (fuzz.min(lead), fuzz.min(tail));
		if fuzz > 0 && cut_lead < fuzz && cut_tail < fuzz {
			break;
		}
		let part = old.get(cut_lead..old.len().saturating_sub(cut_tail)).unwrap_or_default();
		let last = file.len().checked_sub(part.len())?;
		let fits = |at: usize| {
			(from..=last).contains(&at)
				&& part.iter().zip(&file[at..]).all(|(a, b)| same(a, b, loose))
				// Less context after than before: the change is at the end.
				&& (fuzz > 0 || tail >= lead || at + part.len() == file.len() || part.is_empty())
		};
		let expected = expected + cut_lead;
		for distance in 0..=file.len() {
			if fits(expected + distance) {
				return Some((expected + distance, cut_lead, cut_tail));
			}
			if let Some(at) = expected.checked_sub(distance)
				&& fits(at)
			{
				return Some((at, cut_lead, cut_tail));
			}
		}
		// The same without that condition, before giving context up.
		if fuzz == 0 {
			let exact = |at: usize| part.iter().zip(&file[at..]).all(|(a, b)| same(a, b, loose));
			if let Some(at) =
				(from..=last).filter(|&at| exact(at)).min_by_key(|at| at.abs_diff(expected))
			{
				return Some((at, 0, 0));
			}
		}
	}
	None
}

pub(super) fn run(host: &mut Host, argv: &[String]) -> Run {
	let trouble = |fail: Fail| Fail { code: 2, ..fail };
	let args = Args::parse(argv, "p:RNEfstblF:d:i:o:r:uz:", &[
		("strip", Takes::Value, 'p'),
		("reverse", Takes::Nothing, 'R'),
		("forward", Takes::Nothing, 'N'),
		("remove-empty-files", Takes::Nothing, 'E'),
		("force", Takes::Nothing, 'f'),
		("batch", Takes::Nothing, 't'),
		("silent", Takes::Nothing, 's'),
		("quiet", Takes::Nothing, 's'),
		("backup", Takes::Nothing, 'b'),
		("ignore-whitespace", Takes::Nothing, 'l'),
		("fuzz", Takes::Value, 'F'),
		("directory", Takes::Value, 'd'),
		("input", Takes::Value, 'i'),
		("output", Takes::Value, 'o'),
		("reject-file", Takes::Value, 'r'),
		("suffix", Takes::Value, 'z'),
		("unified", Takes::Nothing, 'u'),
		("dry-run", Takes::Nothing, 'D'),
		("no-backup-if-mismatch", Takes::Nothing, 'M'),
		("binary", Takes::Nothing, 'B'),
		("verbose", Takes::Nothing, 'V'),
	])
	.map_err(trouble)?;
	let count = args.number::<usize>('p').map_err(trouble)?;
	let fuzz = args.number('F').map_err(trouble)?.unwrap_or(2);
	let dir = args.value('d').unwrap_or("");
	let in_dir = |name: &str| if name.starts_with('/') { name.to_owned() } else { join(dir, name) };
	let source = args.value('i').or_else(|| args.operands.get(1).map(String::as_str)).unwrap_or("-");
	let patch = read(host, source).map_err(trouble)?;
	let patches = parse(&patch)?;
	if patches.is_empty() {
		if patch.iter().all(u8::is_ascii_whitespace) {
			return Ok(0);
		}
		return Err(Fail { message: "**** Only garbage was found in the patch input.".into(), code: 2 });
	}
	let (dry, quiet, reverse) = (args.has('D'), args.has('s'), args.has('R'));
	let mut failed = false;
	for patch in patches {
		if host.is_cancelled() {
			return Ok(130);
		}
		let (mut old, mut new) = (patch.old, patch.new);
		let mut header = patch.header;
		let mut renamed = patch.renamed;
		let mut hunks = patch.hunks;
		if reverse {
			std::mem::swap(&mut old, &mut new);
			header.reverse();
			renamed = renamed.map(|(from, to)| (to, from));
			hunks = hunks.into_iter().map(Hunk::reversed).collect();
		}
		// Which file: the operand, a rename's source, or the name in the
		// header that exists; for a new file, the new name.
		let exists = |name: &String| host.fs().exists(host.resolve(in_dir(name)));
		// Git's names in a rename have no a/ or b/ before them.
		let target = if let Some(name) = args.operands.first() {
			Some(name.clone())
		} else if let Some((from, _)) = &renamed {
			Some(from.clone())
		} else {
			let names: Vec<String> =
				[strip(&old, count), strip(&new, count)].into_iter().flatten().collect();
			names.iter().find(|name| exists(name)).or_else(|| names.last()).cloned()
		};
		let Some(shown) = target else {
			let message = format!("can't find file to patch: '{old}' (try another -p)");
			writeln!(host.stdout, "{message}")?;
			failed = true;
			continue;
		};
		// A patch names files below this directory only; an operand, any.
		let below = |name: &str| {
			!name.starts_with(['/', '\\']) && !name.split(['/', '\\']).any(|part| part == ".." || part.contains(':'))
		};
		let from_patch = args.operands.is_empty().then_some(&shown);
		let names = from_patch.into_iter().chain(renamed.as_ref().map(|(_, to)| to));
		if let Some(name) = names.into_iter().find(|name| !below(name)) {
			return Err(Fail { message: format!("ignoring potentially dangerous file name {name}"), code: 2 });
		}
		let target = in_dir(&shown);
		let path = host.resolve(&target);
		let creates = old == "/dev/null" || hunks.first().is_some_and(|h| h.old_start == 0 && h.side(b'-').is_empty());
		let there = host.fs().exists(&path);
		if !there && !creates {
			writeln!(host.stdout, "can't find file to patch: {target}\n{} out of {} hunks ignored", hunks.len(), hunks.len())?;
			failed = true;
			continue;
		}
		if !quiet {
			let verb = if dry { "checking" } else { "patching" };
			match args.value('o') {
				Some(output) => writeln!(host.stdout, "{verb} file {output} (read from {shown})")?,
				None => writeln!(host.stdout, "{verb} file {shown}")?,
			}
		}
		let rejects = args.value('r').map_or_else(|| format!("{target}.rej"), str::to_owned);
		let rejected_text = |rejected: &[&Hunk]| {
			let mut text = Vec::new();
			for (mark, line) in [("---", &header[0]), ("+++", &header[1])] {
				text.extend_from_slice(mark.as_bytes());
				text.push(b' ');
				text.extend_from_slice(line);
			}
			for hunk in rejected {
				text.extend_from_slice(&hunk.header);
				for (kind, line) in &hunk.lines {
					text.push(*kind);
					text.extend_from_slice(line);
					if !line.ends_with(b"\n") {
						text.extend_from_slice(b"\n\\ No newline at end of file\n");
					}
				}
			}
			text
		};
		let before = if there { read(host, &target).map_err(trouble)? } else { Vec::new() };
		let mut file: Vec<Vec<u8>> =
			before.split_inclusive(|&byte| byte == b'\n').map(<[u8]>::to_vec).collect();
		// Lines the patch adds take the file's own ends.
		let crlf = file.first().is_some_and(|line| line.ends_with(b"\r\n"));
		// Already applied: it fits the other way round.
		let misfit = hunks.first().is_some_and(|first| {
			find(&file, first, first.old_start.saturating_sub(1), 0, 0, args.has('l')).is_none()
		});
		if misfit || (creates && there && !before.is_empty()) {
			let undone = hunks.iter().all(|hunk| {
				let new = hunk.side(b'+');
				!new.is_empty()
					&& file.windows(new.len()).any(|part| part.iter().zip(&new).all(|(a, b)| same(a, b, false)))
			});
			if undone && !args.has('f') {
				writeln!(host.stdout, "Reversed (or previously applied) patch detected!  Skipping patch.")?;
				let n = hunks.len();
				let s = if n == 1 { "" } else { "s" };
				let saved = if dry { String::new() } else { format!(" -- saving rejects to file {rejects}") };
				writeln!(host.stdout, "{n} out of {n} hunk{s} ignored{saved}")?;
				if !dry {
					let text = rejected_text(&hunks.iter().collect::<Vec<_>>());
					super::write(host, &rejects, &text).map_err(trouble)?;
				}
				failed = true;
				continue;
			}
		}
		let (mut offset, mut from) = (0_isize, 0);
		let mut rejected = Vec::new();
		// Whether a hunk went elsewhere than it says, or nowhere.
		let mut inexact = false;
		let total = hunks.len();
		for (index, hunk) in hunks.iter().enumerate() {
			let old_len = hunk.side(b'-').len();
			let line = if old_len == 0 { hunk.old_start } else { hunk.old_start.saturating_sub(1) };
			let expected = line.saturating_add_signed(offset);
			let Some((at, lead, tail)) = find(&file, hunk, expected, from, fuzz, args.has('l')) else {
				writeln!(host.stdout, "Hunk #{} FAILED at {}.", index + 1, hunk.old_start)?;
				rejected.push(hunk);
				continue;
			};
			let moved = at as isize - (expected + lead) as isize;
			inexact |= moved != 0 || lead + tail > 0;
			if !quiet && (moved != 0 || lead + tail > 0) {
				let fuzzed = match lead.max(tail) {
					0 => String::new(),
					n => format!(" with fuzz {n}"),
				};
				let lines = if moved.abs() == 1 { "line" } else { "lines" };
				let shifted =
					if moved == 0 { String::new() } else { format!(" (offset {moved} {lines})") };
				writeln!(host.stdout, "Hunk #{} succeeded at {}{fuzzed}{shifted}.", index + 1, at + 1 - lead.min(at))?;
			}
			// Context stays as the file has it.
			let inner = &hunk.lines[lead..hunk.lines.len() - tail];
			let mut place = at;
			let mut result = Vec::new();
			for (kind, line) in inner {
				if *kind == b'+' {
					let mut line = line.clone();
					if line.ends_with(b"\n") {
						line.pop();
						if line.ends_with(b"\r") {
							line.pop();
						}
						line.extend_from_slice(if crlf { b"\r\n" } else { b"\n" });
					}
					result.push(line);
					continue;
				}
				if *kind == b' ' {
					result.push(file[place].clone());
				}
				place += 1;
			}
			let (removed, added) = (place - at, result.len());
			file.splice(at..place, result);
			from = at + added;
			offset += moved + added as isize - removed as isize;
		}
		if !rejected.is_empty() {
			failed = true;
			inexact = true;
			let n = rejected.len();
			let s = if total == 1 { "" } else { "s" };
			let saved = if dry { String::new() } else { format!(" -- saving rejects to file {rejects}") };
			writeln!(host.stdout, "{n} out of {total} hunk{s} FAILED{saved}")?;
			if !dry {
				super::write(host, &rejects, &rejected_text(&rejected)).map_err(trouble)?;
			}
		}
		if dry {
			continue;
		}
		let after = file.concat();
		if let Some(output) = args.value('o') {
			super::write(host, output, &after).map_err(trouble)?;
			continue;
		}
		if there && (args.has('b') || (inexact && !args.has('M'))) {
			let suffix = args.value('z').unwrap_or(".orig");
			super::write(host, &format!("{target}{suffix}"), &before).map_err(trouble)?;
		}
		let goal = renamed.map_or_else(|| target.clone(), |(_, to)| in_dir(&to));
		if after.is_empty() && (new == "/dev/null" || args.has('E')) {
			host.fs().remove_file(&path).map_err(|error| trouble(Fail::file(&target, &error)))?;
			continue;
		}
		let goal_path = host.resolve(&goal);
		if !there || goal != target {
			if let Some(parent) = goal_path.parent() {
				host.fs().create_dir_all(parent).map_err(|error| trouble(Fail::file(&goal, &error)))?;
			}
		}
		super::write(host, &goal, &after).map_err(trouble)?;
		if goal != target {
			host.fs().remove_file(&path).map_err(|error| trouble(Fail::file(&target, &error)))?;
		}
	}
	Ok(i32::from(failed))
}
