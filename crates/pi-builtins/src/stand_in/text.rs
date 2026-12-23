//! Tools on lines of text: `column`, `fmt`, `join`, `shuf`, `tsort`, `sum`,
//! `dos2unix`, `unix2dos`, `iconv` and `less`.

use std::{
	collections::HashMap,
	io::{self, Write},
};

use rand::{RngExt as _, seq::SliceRandom as _};

use super::{Args, Fail, Run, Takes, lines, open, read};
use crate::host::Host;

fn width(text: &str) -> usize {
	ansi_width::ansi_width(text)
}

/// The text of all `files`, one after the other.
fn read_all(host: &mut Host, files: &[String]) -> Result<Vec<u8>, Fail> {
	let mut all = Vec::new();
	for file in files {
		match read(host, file) {
			Ok(data) => all.extend(data),
			Err(fail) => host.error(fail.message, fail.code),
		}
	}
	Ok(all)
}

pub(super) fn column(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "tns:o:c:xN:R:eL", &[
		("table", Takes::Nothing, 't'),
		("separator", Takes::Value, 's'),
		("output-separator", Takes::Value, 'o'),
		("output-width", Takes::Value, 'c'),
		("fillrows", Takes::Nothing, 'x'),
		("table-columns", Takes::Value, 'N'),
		("table-right", Takes::Value, 'R'),
		("keep-empty-lines", Takes::Nothing, 'L'),
	])?;
	let text = read_all(host, &args.files())?;
	let text = String::from_utf8_lossy(&text);
	let keep = args.has('L');
	let rows = text.lines().filter(|line| keep || !line.trim().is_empty());
	if args.has('t') {
		let mut table: Vec<Vec<&str>> = Vec::new();
		if let Some(names) = args.value('N') {
			table.push(names.split(',').collect());
		}
		table.extend(rows.map(|line| match args.value('s') {
			// Each separator counts when given; runs of blanks otherwise.
			Some(separators) => line.split(|c| separators.contains(c)).collect(),
			None => line.split_whitespace().collect(),
		}));
		let columns = table.iter().map(Vec::len).max().unwrap_or(0);
		let widths: Vec<usize> = (0..columns)
			.map(|n| table.iter().filter_map(|row| row.get(n)).map(|cell| width(cell)).max().unwrap_or(0))
			.collect();
		let header = args.value('N').map(|names| names.split(',').collect::<Vec<_>>()).unwrap_or_default();
		let right: Vec<usize> = args
			.value('R')
			.map(|list| {
				list
					.split(',')
					.filter_map(|item| {
						let named = header.iter().position(|name| *name == item);
						named.or_else(|| item.parse::<usize>().ok()?.checked_sub(1))
					})
					.collect()
			})
			.unwrap_or_default();
		let gap = args.value('o').unwrap_or("  ");
		for row in &table {
			let mut line = String::new();
			for (n, cell) in row.iter().enumerate() {
				let pad = " ".repeat(widths[n] - width(cell));
				if n > 0 {
					line.push_str(gap);
				}
				if right.contains(&n) {
					line.push_str(&pad);
					line.push_str(cell);
				} else {
					line.push_str(cell);
					if n + 1 < row.len() {
						line.push_str(&pad);
					}
				}
			}
			writeln!(host.stdout, "{line}")?;
		}
		return Ok(host.exit_code());
	}
	let entries: Vec<&str> = rows.collect();
	let screen = args
		.number('c')?
		.or_else(|| host.var("COLUMNS")?.parse().ok())
		.unwrap_or(80);
	let widest = entries.iter().map(|entry| width(entry)).max().unwrap_or(0);
	// Columns start at tab stops.
	let cell = (widest / 8 + 1) * 8;
	let columns = (screen / cell).max(1);
	let rows = entries.len().div_ceil(columns);
	for row in 0..rows {
		let mut line = String::new();
		let picked: Vec<&str> = if args.has('x') {
			entries.iter().skip(row * columns).take(columns).copied().collect()
		} else {
			entries.iter().skip(row).step_by(rows).copied().collect()
		};
		for (n, entry) in picked.iter().enumerate() {
			line.push_str(entry);
			if n + 1 < picked.len() {
				let tabs = (cell - width(entry)).div_ceil(8);
				line.push_str(&"\t".repeat(tabs));
			}
		}
		writeln!(host.stdout, "{line}")?;
	}
	Ok(host.exit_code())
}

pub(super) fn fmt(host: &mut Host, argv: &[String]) -> Run {
	let argv: Vec<String> = argv
		.iter()
		.map(|arg| match arg.strip_prefix('-') {
			Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => format!("-w{n}"),
			_ => arg.clone(),
		})
		.collect();
	let args = Args::parse(&argv, "w:g:p:sutc", &[
		("width", Takes::Value, 'w'),
		("goal", Takes::Value, 'g'),
		("prefix", Takes::Value, 'p'),
		("split-only", Takes::Nothing, 's'),
		("uniform-spacing", Takes::Nothing, 'u'),
	])?;
	let limit: usize = args.number('w')?.unwrap_or(75);
	let goal: usize = args.number('g')?.unwrap_or(limit * 187 / 200);
	let prefix = args.value('p').unwrap_or("");
	let text = read_all(host, &args.files())?;
	let text = String::from_utf8_lossy(&text);
	let mut paragraph: Vec<&str> = Vec::new();
	let indent_of = |line: &str| line.len() - line.trim_start().len();
	let mut out = String::new();
	let flush = |paragraph: &mut Vec<&str>, out: &mut String| {
		let (Some(first), second) = (paragraph.first(), paragraph.get(1)) else { return };
		let lead = &first[..indent_of(first)];
		let rest = second.map_or(lead, |line| &line[..indent_of(line)]).to_owned();
		fill(&Word::all(paragraph, args.has('u')), [lead, &rest], prefix, limit, goal, out);
		paragraph.clear();
	};
	for line in text.lines() {
		let Some(body) = line.strip_prefix(prefix) else {
			flush(&mut paragraph, &mut out);
			out.push_str(line);
			out.push('\n');
			continue;
		};
		if body.trim().is_empty() {
			flush(&mut paragraph, &mut out);
			out.push_str(line.trim_end());
			out.push('\n');
			continue;
		}
		// Another indent begins another paragraph.
		if args.has('s') || paragraph.last().is_some_and(|last| indent_of(last) != indent_of(body)) {
			flush(&mut paragraph, &mut out);
		}
		paragraph.push(body);
	}
	flush(&mut paragraph, &mut out);
	host.stdout.write_all(out.as_bytes())?;
	Ok(host.exit_code())
}

/// A word, and what GNU fmt's choice of breaks asks of it.
struct Word<'a> {
	text:  &'a str,
	width: usize,
	/// Blanks after it, when no line ends there.
	space: usize,
	/// It ends in `.`, `?` or `!`, perhaps closed by a bracket or quote.
	stop:  bool,
	/// Its sentence ends there: two blanks or the line's end follow.
	last:  bool,
}

impl<'a> Word<'a> {
	fn all(lines: &[&'a str], uniform: bool) -> Vec<Self> {
		let mut words = Vec::new();
		for line in lines {
			let mut rest = line.trim_start();
			while !rest.is_empty() {
				let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
				let text = &rest[..end];
				let after = rest[end..].trim_start();
				let blanks = rest.len() - end - after.len();
				let stop = text.trim_end_matches([')', ']', '\'', '"']).ends_with(['.', '?', '!']);
				let last = stop && (after.is_empty() || blanks > 1);
				let space = if after.is_empty() || uniform { 1 + usize::from(last) } else { blanks };
				words.push(Self { text, width: width(text), space, stop, last });
				rest = after;
			}
		}
		if let Some(end) = words.last_mut() {
			end.last = true;
		}
		words
	}
}

/// Breaks `words` into lines as GNU fmt does: the least sum of how far each
/// line is from `goal` and from the next one's length, and of how bad a
/// place each break is.
fn fill(words: &[Word<'_>], [lead, rest]: [&str; 2], prefix: &str, limit: usize, goal: usize, out: &mut String) {
	let square = |n: i64| n * n;
	let count = words.len();
	// How bad a line's start at each word is.
	let start_cost = |at: usize| {
		let word = &words[at];
		let mut cost = square(70);
		if at > 0 {
			let before = &words[at - 1];
			if before.stop {
				cost += if before.last { -square(50) } else { square(600) };
			} else if before.text.ends_with(|c: char| c.is_ascii_punctuation()) {
				cost -= square(40);
			} else if at > 1 && words[at - 2].last {
				cost += square(200) / (before.width as i64 + 2);
			}
		}
		if word.text.starts_with(['(', '[', '\'', '`', '"']) {
			cost -= square(40);
		} else if word.last {
			cost += square(150) / (word.width as i64 + 2);
		}
		cost
	};
	// For the words from each on: their cost, where the first line ends, and
	// how long it is.
	let mut best = vec![(0_i64, count, 0_usize); count + 1];
	for start in (0..count).rev() {
		let mut length = width(prefix) + width(if start == 0 { lead } else { rest }) + words[start].width;
		best[start].0 = i64::MAX;
		let mut end = start + 1;
		loop {
			let mut cost = best[end].0;
			if end < count {
				cost += square((goal as i64 - length as i64) * 10);
				if best[end].1 < count {
					cost += square((length as i64 - best[end].2 as i64) * 10) / 2;
				}
			}
			if cost < best[start].0 {
				best[start] = (cost, end, length);
			}
			if end == count {
				break;
			}
			length += words[end - 1].space + words[end].width;
			end += 1;
			if length >= limit {
				break;
			}
		}
		best[start].0 += start_cost(start);
	}
	let mut start = 0;
	while start < count {
		let end = best[start].1;
		out.push_str(prefix);
		out.push_str(if start == 0 { lead } else { rest });
		for at in start..end {
			out.push_str(words[at].text);
			if at + 1 < end {
				out.push_str(&" ".repeat(words[at].space));
			}
		}
		out.push('\n');
		start = end;
	}
}

pub(super) fn join(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "a:e:ij:1:2:o:t:v:z", &[
		("ignore-case", Takes::Nothing, 'i'),
		("header", Takes::Nothing, 'H'),
		("check-order", Takes::Nothing, 'C'),
		("nocheck-order", Takes::Nothing, 'N'),
		("zero-terminated", Takes::Nothing, 'z'),
	])?;
	let [first, second] = args.operands.as_slice() else {
		return Err(Fail::new(if args.operands.len() < 2 { "missing operand" } else { "extra operand" }));
	};
	let field = |letter| -> Result<usize, Fail> {
		let value = args.number::<usize>(letter)?.or(args.number('j')?).unwrap_or(1);
		value.checked_sub(1).ok_or_else(|| Fail::new("invalid field number: '0'"))
	};
	let keys = [field('1')?, field('2')?];
	let end = if args.has('z') { 0 } else { b'\n' };
	let data = [read(host, first)?, read(host, second)?];
	let separator = args.value('t').map(|text| if text == "\\t" { "\t" } else { text }.to_owned());
	let parse = |data: &[u8]| -> Vec<Vec<String>> {
		lines(data, end)
			.map(|line| {
				let line = String::from_utf8_lossy(line);
				match separator.as_deref() {
					Some("") => vec![line.into_owned()],
					Some(separator) => line.split(separator).map(str::to_owned).collect(),
					None => line.split_whitespace().map(str::to_owned).collect(),
				}
			})
			.collect()
	};
	let tables = [parse(&data[0]), parse(&data[1])];
	let key = |side: usize, row: &[String]| {
		let key = row.get(keys[side]).cloned().unwrap_or_default();
		if args.has('i') { key.to_lowercase() } else { key }
	};
	let chosen = |letter: char, side: &str| args.options.iter().any(|(l, v)| *l == letter && v == side);
	let only = args.has('v');
	let unpaired = [chosen('a', "1") || chosen('v', "1"), chosen('a', "2") || chosen('v', "2")];
	let gap = separator.clone().unwrap_or_else(|| " ".into());
	let empty = args.value('e').unwrap_or("");
	// `auto`: as many fields as the first lines have.
	let auto = args.value('o') == Some("auto");
	let sizes = [0, 1].map(|side| tables[side].first().map_or(0, Vec::len));
	let format: Vec<(usize, usize)> = if auto {
		Vec::new()
	} else {
		args
			.options
			.iter()
			.filter(|(letter, _)| *letter == 'o')
			.flat_map(|(_, list)| list.split([',', ' ']))
			.map(|item| {
				let bad = || Fail::new(format!("invalid field specifier: '{item}'"));
				if item == "0" {
					return Ok((0, 0));
				}
				let (side, field) = item.split_once('.').ok_or_else(bad)?;
				let (side, field) = (side.parse().ok(), field.parse().ok());
				side.zip(field).filter(|&(s, f)| (1..=2).contains(&s) && f > 0).ok_or_else(bad)
			})
			.collect::<Result<_, _>>()?
	};
	let mut out = Vec::new();
	let mut emit = |a: Option<&Vec<String>>, b: Option<&Vec<String>>| {
		let rows = [a, b];
		let shared = a
			.and_then(|row| row.get(keys[0]))
			.or_else(|| b.and_then(|row| row.get(keys[1])))
			.map_or(empty, String::as_str);
		let mut cells = Vec::new();
		if format.is_empty() {
			cells.push(shared);
			for side in 0..2 {
				let size = if auto { sizes[side] } else { rows[side].map_or(0, Vec::len) };
				for n in (0..size).filter(|&n| n != keys[side]) {
					cells.push(rows[side].and_then(|row| row.get(n)).map_or(empty, String::as_str));
				}
			}
		} else {
			for &(side, field) in &format {
				cells.push(if side == 0 {
					shared
				} else {
					let cell = rows[side - 1].and_then(|row| row.get(field - 1));
					cell.map(String::as_str).filter(|cell| !cell.is_empty()).unwrap_or(empty)
				});
			}
		}
		out.extend_from_slice(cells.join(&gap).as_bytes());
		out.push(end);
	};
	let (mut a, mut b) = (0, 0);
	if args.has('H') {
		emit(tables[0].first(), tables[1].first());
		(a, b) = (1, 1);
	}
	let mut disorder = None;
	let matched = [a, b];
	for side in 0..2 {
		let rows = tables[side].get(matched[side]..).unwrap_or_default();
		if disorder.is_none()
			&& let Some(at) = rows.windows(2).position(|pair| key(side, &pair[0]) > key(side, &pair[1]))
		{
			disorder = Some((side, matched[side] + at + 1));
		}
	}
	while a < tables[0].len() || b < tables[1].len() {
		let (left, right) = (tables[0].get(a), tables[1].get(b));
		let order = match (left, right) {
			(Some(left), Some(right)) => key(0, left).cmp(&key(1, right)),
			(Some(_), None) => std::cmp::Ordering::Less,
			_ => std::cmp::Ordering::Greater,
		};
		match order {
			std::cmp::Ordering::Less => {
				if unpaired[0] {
					emit(left, None);
				}
				a += 1;
			},
			std::cmp::Ordering::Greater => {
				if unpaired[1] {
					emit(None, right);
				}
				b += 1;
			},
			std::cmp::Ordering::Equal => {
				let same = key(0, &tables[0][a]);
				let last_a = (a..tables[0].len()).find(|&n| key(0, &tables[0][n]) != same);
				let last_b = (b..tables[1].len()).find(|&n| key(1, &tables[1][n]) != same);
				let (last_a, last_b) =
					(last_a.unwrap_or(tables[0].len()), last_b.unwrap_or(tables[1].len()));
				if !only {
					for left in &tables[0][a..last_a] {
						for right in &tables[1][b..last_b] {
							emit(Some(left), Some(right));
						}
					}
				}
				(a, b) = (last_a, last_b);
			},
		}
	}
	host.stdout.write_all(&out)?;
	if let Some((side, at)) = disorder
		&& !args.has('N')
	{
		let name = &args.operands[side];
		let line = tables[side][at].join(&gap);
		return Err(Fail::new(format!("{name}:{}: is not sorted: {line}", at + 1)));
	}
	Ok(0)
}

pub(super) fn shuf(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "ei:n:o:rz", &[
		("echo", Takes::Nothing, 'e'),
		("input-range", Takes::Value, 'i'),
		("head-count", Takes::Value, 'n'),
		("output", Takes::Value, 'o'),
		("repeat", Takes::Nothing, 'r'),
		("zero-terminated", Takes::Nothing, 'z'),
		("random-source", Takes::Value, 'R'),
	])?;
	let end = if args.has('z') { 0 } else { b'\n' };
	let count: Option<usize> = args.number('n')?;
	let mut random = match args.value('R') {
		// The same source gives the same order (not GNU's).
		Some(source) => {
			use rand::SeedableRng as _;
			let data = read(host, source)?;
			let mut seed = [0_u8; 32];
			for (n, byte) in data.iter().take(4096).enumerate() {
				seed[n % 32] = seed[n % 32].rotate_left(3) ^ byte;
			}
			rand::rngs::StdRng::from_seed(seed)
		},
		None => rand::make_rng::<rand::rngs::StdRng>(),
	};
	let mut out = Vec::new();
	if let Some(range) = args.value('i') {
		let bad = || Fail::new(format!("invalid input range: '{range}'"));
		let (low, high) = range.split_once('-').ok_or_else(bad)?;
		let (low, high): (u64, u64) =
			low.parse().ok().zip(high.parse().ok()).filter(|(low, high)| *low <= high + 1).ok_or_else(bad)?;
		let size = (high + 1).saturating_sub(low);
		if args.has('r') {
			if size == 0 {
				return Err(Fail::new("no lines to repeat"));
			}
			for n in 0..count.unwrap_or(usize::MAX) {
				writeln!(host.stdout, "{}", random.random_range(low..=high))?;
				if n % 1024 == 0 && host.is_cancelled() {
					return Ok(130);
				}
			}
			return Ok(0);
		}
		// A few of many: only what moves is kept.
		let mut moved: HashMap<u64, u64> = HashMap::new();
		let take = count.map_or(size, |count| size.min(count as u64));
		for n in 0..take {
			let other = random.random_range(n..size);
			let picked = moved.get(&other).copied().unwrap_or(other);
			let own = moved.get(&n).copied().unwrap_or(n);
			moved.insert(other, own);
			out.extend_from_slice((low + picked).to_string().as_bytes());
			out.push(end);
		}
	} else {
		let data = if args.has('e') { Vec::new() } else { read(host, &args.files()[0])? };
		let mut items: Vec<&[u8]> = if args.has('e') {
			args.operands.iter().map(String::as_bytes).collect()
		} else {
			lines(&data, end).collect()
		};
		if args.has('r') {
			if items.is_empty() {
				return Err(Fail::new("no lines to repeat"));
			}
			for n in 0..count.unwrap_or(usize::MAX) {
				host.stdout.write_all(items[random.random_range(0..items.len())])?;
				host.stdout.write_all(&[end])?;
				if n % 1024 == 0 && host.is_cancelled() {
					return Ok(130);
				}
			}
			return Ok(0);
		}
		items.shuffle(&mut random);
		for item in items.into_iter().take(count.unwrap_or(usize::MAX)) {
			out.extend_from_slice(item);
			out.push(end);
		}
	}
	super::write(host, args.value('o').unwrap_or("-"), &out)?;
	Ok(0)
}

pub(super) fn tsort(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "", &[])?;
	let file = &args.files()[0];
	let text = read(host, file)?;
	let text = String::from_utf8_lossy(&text);
	let words: Vec<&str> = text.split_whitespace().collect();
	if words.len() % 2 == 1 {
		return Err(Fail::new(format!("{file}: input contains an odd number of tokens")));
	}
	let mut order: Vec<&str> = Vec::new();
	let mut index: HashMap<&str, usize> = HashMap::new();
	let mut after: Vec<Vec<usize>> = Vec::new();
	let mut before: Vec<usize> = Vec::new();
	for word in &words {
		index.entry(word).or_insert_with(|| {
			order.push(word);
			after.push(Vec::new());
			before.push(0);
			order.len() - 1
		});
	}
	for pair in words.as_chunks::<2>().0 {
		let (from, to) = (index[pair[0]], index[pair[1]]);
		if from != to {
			after[from].push(to);
			before[to] += 1;
		}
	}
	let mut ready: std::collections::VecDeque<usize> =
		(0..order.len()).filter(|&n| before[n] == 0).collect();
	let mut done = vec![false; order.len()];
	let mut left = order.len();
	while left > 0 {
		let Some(next) = ready.pop_front() else {
			// A loop: name it, and go on as if one of its ties were not there.
			let mut at = (0..order.len()).find(|&n| !done[n]).unwrap_or(0);
			let mut path = Vec::new();
			while !path.contains(&at) {
				path.push(at);
				at = (0..order.len()).find(|&n| !done[n] && after[n].contains(&at)).unwrap_or(at);
			}
			let from = path.iter().position(|&n| n == at).unwrap_or(0);
			host.error(format!("{file}: input contains a loop:"), 1);
			for &n in path[from..].iter().rev() {
				writeln!(host.stderr, "tsort: {}", order[n])?;
			}
			before[at] = 0;
			ready.push_back(at);
			continue;
		};
		if done[next] {
			continue;
		}
		done[next] = true;
		left -= 1;
		writeln!(host.stdout, "{}", order[next])?;
		for &other in &after[next] {
			before[other] = before[other].saturating_sub(1);
			if before[other] == 0 && !done[other] {
				ready.push_back(other);
			}
		}
	}
	Ok(host.exit_code())
}

pub(super) fn sum(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "rs", &[("sysv", Takes::Nothing, 's')])?;
	let named = !args.operands.is_empty();
	for file in args.files() {
		let data = match read(host, &file) {
			Ok(data) => data,
			Err(fail) => {
				host.error(fail.message, fail.code);
				continue;
			},
		};
		let line = if args.has('s') {
			let sum = data.iter().fold(0_u32, |sum, &byte| sum.wrapping_add(byte.into()));
			let sum = (sum & 0xffff) + (sum >> 16);
			format!("{} {}", (sum & 0xffff) + (sum >> 16), data.len().div_ceil(512))
		} else {
			let sum = data.iter().fold(0_u16, |sum, &b| sum.rotate_right(1).wrapping_add(b.into()));
			format!("{sum:05} {:>5}", data.len().div_ceil(1024))
		};
		let name = if named && (args.has('s') || args.operands.len() > 1) { format!(" {file}") } else { String::new() };
		writeln!(host.stdout, "{line}{name}")?;
	}
	Ok(host.exit_code())
}

pub(super) fn dos2unix(host: &mut Host, argv: &[String]) -> Run {
	line_ends(host, argv, false)
}

pub(super) fn unix2dos(host: &mut Host, argv: &[String]) -> Run {
	line_ends(host, argv, true)
}

fn line_ends(host: &mut Host, argv: &[String], to_dos: bool) -> Run {
	let args = Args::parse(argv, "kqnofbrmsF", &[
		("keepdate", Takes::Nothing, 'k'),
		("quiet", Takes::Nothing, 'q'),
		("newfile", Takes::Nothing, 'n'),
		("oldfile", Takes::Nothing, 'o'),
		("force", Takes::Nothing, 'f'),
		("remove-bom", Takes::Nothing, 'r'),
		("keep-bom", Takes::Nothing, 'b'),
		("add-bom", Takes::Nothing, 'm'),
		("follow-symlink", Takes::Nothing, 'F'),
	])?;
	let convert = |data: &[u8]| {
		let mut out = Vec::with_capacity(data.len() + data.len() / 16);
		let bom = b"\xef\xbb\xbf";
		// dos2unix drops a byte order mark; unix2dos keeps it.
		let had = data.starts_with(bom);
		let body = if had { &data[3..] } else { data };
		if args.has('m') || (had && !args.has('r') && (to_dos || args.has('b'))) {
			out.extend_from_slice(bom);
		}
		for (at, &byte) in body.iter().enumerate() {
			if to_dos {
				if byte == b'\n' && (at == 0 || body[at - 1] != b'\r') {
					out.push(b'\r');
				}
			} else if byte == b'\r' && body.get(at + 1) == Some(&b'\n') {
				continue;
			}
			out.push(byte);
		}
		out
	};
	if args.operands.is_empty() || args.operands == ["-"] {
		let data = read(host, "-")?;
		host.stdout.write_all(&convert(&data))?;
		return Ok(0);
	}
	let pairs: Vec<(String, String)> = if args.has('n') {
		if args.operands.len() % 2 == 1 {
			return Err(Fail::new("target of the last file is missing in new-file mode"));
		}
		args.operands.as_chunks::<2>().0.iter().map(|[from, to]| (from.clone(), to.clone())).collect()
	} else {
		args.operands.iter().map(|name| (name.clone(), name.clone())).collect()
	};
	let system = if to_dos { "DOS" } else { "Unix" };
	for (from, to) in pairs {
		let data = match read(host, &from) {
			Ok(data) => data,
			Err(fail) => {
				host.error(fail.message, 2);
				continue;
			},
		};
		if data.contains(&0) && !args.has('f') {
			if !args.has('q') {
				writeln!(host.stderr, "{}: Skipping binary file {from}", host.name().to_owned())?;
			}
			continue;
		}
		if !args.has('q') {
			let name = host.name().to_owned();
			if from == to {
				writeln!(host.stderr, "{name}: converting file {from} to {system} format...")?;
			} else {
				writeln!(host.stderr, "{name}: converting file {from} to file {to} in {system} format...")?;
			}
		}
		let new = convert(&data);
		if from == to && new == data {
			continue;
		}
		let times = host.fs().metadata(host.resolve(&from)).and_then(|meta| meta.modified());
		// Written in place: links to the file keep seeing it.
		super::write(host, &to, &new)?;
		if args.has('k')
			&& let Ok(time) = times
		{
			let _ = host.fs().set_times(host.resolve(&to), std::time::SystemTime::now(), time, true);
		}
	}
	Ok(host.exit_code())
}

/// An encoding by one of its names; `Utf16` for those with their own rules.
enum Charset {
	Known(&'static encoding_rs::Encoding),
	Latin1,
	Ascii,
	/// Big-endian, and with a byte order mark.
	Utf16(bool, bool),
	Utf32(bool, bool),
}

fn charset(name: &str) -> Result<Charset, Fail> {
	let plain = name.split("//").next().unwrap_or("").to_uppercase().replace('_', "-");
	Ok(match plain.as_str() {
		"" => Charset::Known(encoding_rs::UTF_8),
		"UTF-16" | "UTF16" | "UCS-2" | "UNICODE" => Charset::Utf16(false, true),
		"UTF-16LE" | "UTF16LE" | "UCS-2LE" => Charset::Utf16(false, false),
		"UTF-16BE" | "UTF16BE" | "UCS-2BE" => Charset::Utf16(true, false),
		"UTF-32" | "UTF32" | "UCS-4" => Charset::Utf32(false, true),
		"UTF-32LE" | "UTF32LE" | "UCS-4LE" => Charset::Utf32(false, false),
		"UTF-32BE" | "UTF32BE" | "UCS-4BE" => Charset::Utf32(true, false),
		"ASCII" | "US-ASCII" | "ANSI-X3.4-1968" | "C" => Charset::Ascii,
		"LATIN1" | "ISO-8859-1" | "ISO8859-1" | "L1" => Charset::Latin1,
		_ => {
			let label = match plain.as_str() {
				"UTF8" => "UTF-8",
				"CP936" | "GB2312" | "EUC-CN" => "GBK",
				"CP950" | "BIG-5" => "BIG5",
				"CP932" | "SJIS" => "SHIFT_JIS",
				"CP949" | "UHC" => "EUC-KR",
				"CP65001" => "UTF-8",
				other => other,
			};
			let label = label.strip_prefix("CP125").map_or(label.to_owned(), |n| format!("WINDOWS-125{n}"));
			let found = encoding_rs::Encoding::for_label(label.as_bytes());
			Charset::Known(found.ok_or_else(|| {
				Fail::new(format!("conversion from or to unsupported encoding '{name}'"))
			})?)
		},
	})
}

const CHARSETS: &str = "ASCII ISO-8859-1 ISO-8859-2 ISO-8859-5 ISO-8859-7 ISO-8859-15 UTF-8 UTF-16 \
	UTF-16LE UTF-16BE UTF-32 UTF-32LE UTF-32BE GBK GB2312 GB18030 CP936 BIG5 CP950 SHIFT_JIS CP932 \
	EUC-JP ISO-2022-JP EUC-KR CP949 KOI8-R KOI8-U CP866 CP1250 CP1251 CP1252 CP1253 CP1254 CP1255 \
	CP1256 CP1257 CP1258 MACINTOSH";

pub(super) fn iconv(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "cf:lo:st:", &[
		("from-code", Takes::Value, 'f'),
		("to-code", Takes::Value, 't'),
		("list", Takes::Nothing, 'l'),
		("output", Takes::Value, 'o'),
		("silent", Takes::Nothing, 's'),
	])?;
	if args.has('l') {
		for name in CHARSETS.split_whitespace() {
			writeln!(host.stdout, "{name}//")?;
		}
		return Ok(0);
	}
	let (from, to) = (charset(args.value('f').unwrap_or(""))?, charset(args.value('t').unwrap_or(""))?);
	let to_name = args.value('t').unwrap_or("").to_uppercase();
	let (ignore, translit) = (args.has('c') || to_name.contains("//IGNORE"), to_name.contains("//TRANSLIT"));
	let mut out = Vec::new();
	let mut failure = None;
	for (n, file) in args.files().iter().enumerate() {
		let data = read(host, file)?;
		let (text, bad) = decode(&data, &from);
		// Up to the first byte that is none, unless they are to be left out.
		let text = match bad {
			Some(at) if !ignore => {
				failure = Some(format!("illegal input sequence at position {at}"));
				decode(&data[..at], &from).0
			},
			Some(_) => text.replace('\u{fffd}', ""),
			None => text,
		};
		if let Err(c) = encode(&text, &to, n == 0, ignore, translit, &mut out) {
			failure = Some(format!("cannot convert '{c}' (U+{:04X})", c as u32));
		}
		if failure.is_some() {
			break;
		}
	}
	super::write(host, args.value('o').unwrap_or("-"), &out)?;
	failure.map_or(Ok(0), |message| Err(Fail::new(message)))
}

/// The text of `data`, and where its first byte is that means nothing.
fn decode(data: &[u8], from: &Charset) -> (String, Option<usize>) {
	match *from {
		Charset::Latin1 => (data.iter().map(|&byte| byte as char).collect(), None),
		Charset::Ascii => {
			(String::from_utf8_lossy(data).into_owned(), data.iter().position(|byte| !byte.is_ascii()))
		},
		Charset::Utf16(big, marked) => {
			let (data, big, skipped) = match data {
				[0xff, 0xfe, rest @ ..] if marked => (rest, false, 2),
				[0xfe, 0xff, rest @ ..] if marked => (rest, true, 2),
				_ => (data, big, 0),
			};
			let units = data.as_chunks::<2>().0.iter().map(|pair| {
				if big { u16::from_be_bytes(*pair) } else { u16::from_le_bytes(*pair) }
			});
			let (mut text, mut bad, mut at) = (String::new(), None, skipped);
			for unit in char::decode_utf16(units) {
				if unit.is_err() && bad.is_none() {
					bad = Some(at);
				}
				let c = unit.unwrap_or('\u{fffd}');
				at += c.len_utf16() * 2;
				text.push(c);
			}
			let odd = (data.len() % 2 == 1).then(|| skipped + data.len() - 1);
			(text, bad.or(odd))
		},
		Charset::Utf32(big, marked) => {
			let (data, big, skipped) = match data {
				[0xff, 0xfe, 0, 0, rest @ ..] if marked => (rest, false, 4),
				[0, 0, 0xfe, 0xff, rest @ ..] if marked => (rest, true, 4),
				_ => (data, big, 0),
			};
			let (mut text, mut bad) = (String::new(), None);
			for (n, unit) in data.as_chunks::<4>().0.iter().enumerate() {
				let value = if big { u32::from_be_bytes(*unit) } else { u32::from_le_bytes(*unit) };
				let c = char::from_u32(value);
				if c.is_none() && bad.is_none() {
					bad = Some(skipped + n * 4);
				}
				text.push(c.unwrap_or('\u{fffd}'));
			}
			(text, bad)
		},
		Charset::Known(encoding) => {
			if encoding == encoding_rs::UTF_8 {
				let bad = std::str::from_utf8(data).err().map(|error| error.valid_up_to());
				return (String::from_utf8_lossy(data).into_owned(), bad);
			}
			let mut decoder = encoding.new_decoder_without_bom_handling();
			let mut text = String::with_capacity(
				decoder.max_utf8_buffer_length_without_replacement(data.len()).unwrap_or(data.len() * 3),
			);
			let (mut at, mut bad) = (0, None);
			loop {
				let (result, read) =
					decoder.decode_to_string_without_replacement(&data[at..], &mut text, true);
				at += read;
				match result {
					encoding_rs::DecoderResult::InputEmpty => return (text, bad),
					encoding_rs::DecoderResult::OutputFull => text.reserve(data.len().max(64)),
					encoding_rs::DecoderResult::Malformed(length, extra) => {
						bad.get_or_insert(at.saturating_sub(usize::from(length + extra)));
						text.reserve(4);
						text.push('\u{fffd}');
					},
				}
			}
		},
	}
}

/// Appends `text` in `to`; the character that has no place there, if one.
fn encode(
	text: &str,
	to: &Charset,
	first: bool,
	ignore: bool,
	translit: bool,
	out: &mut Vec<u8>,
) -> Result<(), char> {
	let single = |limit: u32, out: &mut Vec<u8>| {
		for c in text.chars() {
			if (c as u32) < limit {
				out.push(c as u32 as u8);
			} else if translit {
				out.push(b'?');
			} else if !ignore {
				return Err(c);
			}
		}
		Ok(())
	};
	match *to {
		Charset::Ascii => return single(0x80, out),
		Charset::Latin1 => return single(0x100, out),
		Charset::Utf16(big, marked) => {
			let mark = (marked && first).then_some(0xfeff);
			for unit in mark.into_iter().chain(text.encode_utf16()) {
				out.extend(if big { unit.to_be_bytes() } else { unit.to_le_bytes() });
			}
		},
		Charset::Utf32(big, marked) => {
			let mark = (marked && first).then_some(0xfeff);
			for unit in mark.into_iter().chain(text.chars().map(|c| c as u32)) {
				out.extend(if big { unit.to_be_bytes() } else { unit.to_le_bytes() });
			}
		},
		Charset::Known(encoding) if encoding == encoding_rs::UTF_8 => out.extend(text.as_bytes()),
		Charset::Known(encoding) => {
			let mut encoder = encoding.new_encoder();
			let mut rest = text;
			let mut buffer = vec![0; 64 * 1024];
			loop {
				let (result, read, written) =
					encoder.encode_from_utf8_without_replacement(rest, &mut buffer, true);
				out.extend_from_slice(&buffer[..written]);
				rest = &rest[read..];
				match result {
					encoding_rs::EncoderResult::InputEmpty => break,
					encoding_rs::EncoderResult::OutputFull => {},
					encoding_rs::EncoderResult::Unmappable(_) if translit => out.push(b'?'),
					encoding_rs::EncoderResult::Unmappable(_) if ignore => {},
					encoding_rs::EncoderResult::Unmappable(c) => return Err(c),
				}
			}
		},
	}
	Ok(())
}

/// Nobody turns pages here: `less` writes everything, as it does itself when
/// its output is no terminal.
pub(super) fn less(host: &mut Host, argv: &[String]) -> Run {
	let files: Vec<&String> =
		argv.iter().filter(|arg| *arg == "-" || !arg.starts_with(['-', '+'])).collect();
	if files.is_empty() {
		let mut input = open(host, "-")?;
		io::copy(&mut input, &mut host.stdout)?;
	}
	for file in files {
		match open(host, file) {
			Ok(mut input) => {
				io::copy(&mut input, &mut host.stdout)?;
			},
			Err(fail) => host.error(fail.message, 1),
		}
	}
	Ok(host.exit_code())
}
