//! `zip` and `unzip`.

use std::{
	io::{self, Cursor, Write},
	time::SystemTime,
};

use chrono::{DateTime, Datelike as _, Local, NaiveDate, TimeZone as _, Timelike as _};
use globset::{GlobBuilder, GlobMatcher};
use ::zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

use super::{Args, Fail, Run, Takes, base_name, join};
use crate::host::{Host, strip_errno};

/// Info-ZIP's wildcards: `*` crosses `/`.
fn matcher(pattern: &str) -> Result<GlobMatcher, Fail> {
	GlobBuilder::new(pattern)
		.literal_separator(false)
		.build()
		.map(|glob| glob.compile_matcher())
		.map_err(|error| Fail::new(error.to_string()))
}

/// Takes the values after `-x` (and `-i`) out of `argv`: all up to the next
/// option.
fn take_list(argv: &[String], option: &str) -> (Vec<String>, Vec<String>) {
	let (mut rest, mut list) = (Vec::new(), Vec::new());
	let mut inside = false;
	for arg in argv {
		if arg == option {
			inside = true;
		} else if inside && !arg.starts_with('-') {
			list.push(arg.clone());
		} else {
			inside = false;
			rest.push(arg.clone());
		}
	}
	(rest, list)
}

fn bad_archive(name: &str, error: impl std::fmt::Display) -> Fail {
	Fail { message: format!("cannot read {name}: {error}"), code: 9 }
}

pub(super) fn zip(host: &mut Host, argv: &[String]) -> Run {
	let (argv, excluded) = take_list(argv, "-x");
	let args = Args::parse(&argv, "0123456789jmqruXyD@", &[
		("recurse-paths", Takes::Nothing, 'r'),
		("junk-paths", Takes::Nothing, 'j'),
		("quiet", Takes::Nothing, 'q'),
		("move", Takes::Nothing, 'm'),
		("update", Takes::Nothing, 'u'),
		("symlinks", Takes::Nothing, 'y'),
	])?;
	let [archive, files @ ..] = args.operands.as_slice() else {
		return Err(Fail { message: "nothing to do".into(), code: 16 });
	};
	let archive = if archive == "-" || base_name(archive).contains('.') {
		archive.clone()
	} else {
		format!("{archive}.zip")
	};
	let mut files = files.to_vec();
	if args.has('@') {
		let names = super::read(host, "-")?;
		files.extend(super::lines(&names, b'\n').map(|l| String::from_utf8_lossy(l).trim_end().to_owned()));
	}
	let excluded: Vec<GlobMatcher> = excluded.iter().map(|p| matcher(p)).collect::<Result<_, _>>()?;
	let mut entries = Vec::new();
	let own = host.resolve(&archive);
	let plain = |path: &std::path::Path| {
		pi_vfs::normalize_lexically(path).to_string_lossy().replace('\\', "/").to_lowercase()
	};
	for file in &files {
		if !host.fs().exists(host.resolve(file)) {
			writeln!(host.stderr, "\tzip warning: name not matched: {file}")?;
			continue;
		}
		collect(host, file, args.has('r'), &mut entries);
	}
	entries.retain(|(name, is_dir)| {
		let stored = stored_name(name, *is_dir);
		// By any spelling (`./a.zip`): `-m` deletes what goes in.
		let itself = plain(&host.resolve(name)) == plain(&own);
		!itself && !excluded.iter().any(|glob| glob.is_match(&stored))
	});
	if entries.is_empty() {
		return Err(Fail { message: format!("Nothing to do! ({archive})"), code: 12 });
	}
	let level = args.options.iter().rev().find_map(|(letter, _)| letter.to_digit(10));
	let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
	let quiet = args.has('q') || archive == "-";
	// Members already there stay, unless they are given again.
	let mut old = Vec::new();
	if archive != "-" && host.fs().exists(&own) {
		let data = super::read(host, &archive)?;
		let mut existing = ZipArchive::new(Cursor::new(data)).map_err(|e| bad_archive(&archive, e))?;
		for index in 0..existing.len() {
			let member = existing.by_index_raw(index).map_err(|e| bad_archive(&archive, e))?;
			let name = member.name().map_err(|e| bad_archive(&archive, e))?.into_owned();
			old.push(name.clone());
			if !entries.iter().any(|(entry, dir)| target_name(&args, entry, *dir) == name) {
				writer.raw_copy_file(member).map_err(|e| bad_archive(&archive, e))?;
			}
		}
	}
	for (name, is_dir) in &entries {
		if host.is_cancelled() {
			return Ok(130);
		}
		if *is_dir && (args.has('j') || args.has('D')) {
			continue;
		}
		let stored = target_name(&args, name, *is_dir);
		let path = host.resolve(name);
		let modified = host.fs().metadata(&path).and_then(|meta| meta.modified()).ok();
		let mut options = SimpleFileOptions::default()
			.unix_permissions(if *is_dir { 0o755 } else { 0o644 })
			.compression_method(CompressionMethod::Deflated);
		if let Some(time) = modified.and_then(dos_time) {
			options = options.last_modified_time(time);
		}
		let verb = if old.contains(&stored) { "updating" } else { "  adding" };
		if *is_dir {
			writer.add_directory(stored.as_str(), options).map_err(|e| bad_archive(&archive, e))?;
			if !quiet {
				writeln!(host.stdout, "{verb}: {stored} (stored 0%)")?;
			}
			continue;
		}
		let data = super::read(host, name)?;
		options = match level {
			Some(0) => options.compression_method(CompressionMethod::Stored),
			Some(level) => options.compression_level(Some(i64::from(level))),
			None => options,
		};
		if data.is_empty() {
			options = options.compression_method(CompressionMethod::Stored);
		}
		options = options.large_file(data.len() >= u32::MAX as usize);
		writer.start_file(stored.as_str(), options).map_err(|e| bad_archive(&archive, e))?;
		writer.write_all(&data)?;
		if !quiet {
			let how = if level == Some(0) || data.is_empty() { "stored" } else { "deflated" };
			writeln!(host.stdout, "{verb}: {stored} ({how})")?;
		}
	}
	let data = writer.finish().map_err(|e| bad_archive(&archive, e))?.into_inner();
	if archive == "-" {
		host.stdout.write_all(&data)?;
	} else {
		crate::atomic_write::replace(host.fs(), &own, &data, "zip")
			.map_err(|error| Fail::file(&archive, &error))?;
	}
	if args.has('m') {
		for (name, is_dir) in entries.iter().rev() {
			let path = host.resolve(name);
			let removed =
				if *is_dir { host.fs().remove_dir(path) } else { host.fs().remove_file(path) };
			removed.map_err(|error| Fail::file(name, &error))?;
		}
	}
	Ok(host.exit_code())
}

/// `name` and, when `recurse`, all below it, each with whether it is a
/// directory.
fn collect(host: &mut Host, name: &str, recurse: bool, entries: &mut Vec<(String, bool)>) {
	let path = host.resolve(name);
	if !host.fs().is_dir(&path) {
		entries.push((name.to_owned(), false));
		return;
	}
	if !stored_name(name, true).is_empty() {
		entries.push((name.to_owned(), true));
	}
	if !recurse {
		return;
	}
	let listing = match host.fs().read_dir(&path) {
		Ok(listing) => listing,
		Err(error) => {
			host.error(format!("{name}: {}", strip_errno(&error)), 18);
			return;
		},
	};
	let mut names: Vec<String> = listing
		.flatten()
		.map(|entry| join(name, &entry.file_name().to_string_lossy()))
		.collect();
	names.sort_unstable();
	for name in names {
		collect(host, &name, true, entries);
	}
}

/// The member name of `path`: relative, with `/`.
fn stored_name(path: &str, is_dir: bool) -> String {
	let path = path.replace('\\', "/");
	let path = match path.as_bytes() {
		[_, b':', ..] => &path[2..],
		_ => &path,
	};
	let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
	let mut name = parts.join("/");
	if is_dir && !name.is_empty() {
		name.push('/');
	}
	name
}

fn target_name(args: &Args, path: &str, is_dir: bool) -> String {
	if args.has('j') { base_name(path).to_owned() } else { stored_name(path, is_dir) }
}

fn dos_time(time: SystemTime) -> Option<::zip::DateTime> {
	let time = DateTime::<Local>::from(time);
	::zip::DateTime::from_date_and_time(
		u16::try_from(time.year()).ok()?,
		time.month() as u8,
		time.day() as u8,
		time.hour() as u8,
		time.minute() as u8,
		time.second() as u8,
	)
	.ok()
}

fn local_time(time: ::zip::DateTime) -> Option<DateTime<Local>> {
	let date = NaiveDate::from_ymd_opt(time.year().into(), time.month().into(), time.day().into())?;
	let naive = date.and_hms_opt(time.hour().into(), time.minute().into(), time.second().into())?;
	Local.from_local_datetime(&naive).earliest()
}

pub(super) fn unzip(host: &mut Host, argv: &[String]) -> Run {
	let (argv, excluded) = take_list(argv, "-x");
	let args = Args::parse(&argv, "cd:fjlnopqtuvZ1aCO:P:", &[])?;
	if let Some(letter) = ['f', 'u', 'P'].into_iter().find(|&letter| args.has(letter)) {
		return Err(Fail { message: format!("option not supported here: -{letter}"), code: 10 });
	}
	let [archive, members @ ..] = args.operands.as_slice() else {
		if args.has('v') {
			writeln!(host.stdout, "UnZip 6.00 (BaoCode Bash {})", env!("CARGO_PKG_VERSION"))?;
			return Ok(0);
		}
		return Err(Fail { message: "no archive given".into(), code: 10 });
	};
	let name = if host.fs().is_file(host.resolve(archive)) {
		archive.clone()
	} else {
		format!("{archive}.zip")
	};
	if !host.fs().is_file(host.resolve(&name)) {
		let message = format!("cannot find or open {archive}, {archive}.zip or {archive}.ZIP.");
		return Err(Fail { message, code: 9 });
	}
	let file = host.fs().open(host.resolve(&name)).map_err(|error| Fail::file(&name, &error))?;
	let mut zip = ZipArchive::new(io::BufReader::new(file)).map_err(|e| bad_archive(&name, e))?;
	let wanted: Vec<GlobMatcher> = members.iter().map(|p| matcher(p)).collect::<Result<_, _>>()?;
	let excluded: Vec<GlobMatcher> = excluded.iter().map(|p| matcher(p)).collect::<Result<_, _>>()?;
	let quiet = args.has('q') || args.has('p');
	let listing = args.has('l') || args.has('v') || args.has('Z') || args.has('1');
	let bare = args.has('Z') || args.has('1');
	if !quiet && !bare {
		writeln!(host.stdout, "Archive:  {name}")?;
	}
	if listing && !bare {
		writeln!(host.stdout, "  Length      Date    Time    Name\n---------  ---------- -----   ----")?;
	}
	let (mut total, mut count, mut bad) = (0, 0_usize, 0);
	for index in 0..zip.len() {
		if host.is_cancelled() {
			return Ok(130);
		}
		let mut member = match zip.by_index(index) {
			Ok(member) => member,
			Err(error) => {
				host.error(format!("member {index}: {error}"), 81);
				continue;
			},
		};
		// Old Windows tools write names in the system's code page.
		let raw = member.name_raw().to_vec();
		let stored = match String::from_utf8(raw) {
			Ok(name) => name.replace('\\', "/"),
			Err(raw) => encoding_rs::GB18030.decode(raw.as_bytes()).0.replace('\\', "/"),
		};
		if !wanted.is_empty() && !wanted.iter().any(|glob| glob.is_match(&stored))
			|| excluded.iter().any(|glob| glob.is_match(&stored))
		{
			continue;
		}
		count += 1;
		total += member.size();
		if listing {
			if bare {
				writeln!(host.stdout, "{stored}")?;
			} else {
				let time = member.last_modified().and_then(local_time);
				let time = time.map_or_else(
					|| "1980-01-01 00:00".to_owned(),
					|time| time.format("%Y-%m-%d %H:%M").to_string(),
				);
				writeln!(host.stdout, "{:>9}  {time}   {stored}", member.size())?;
			}
			continue;
		}
		if args.has('t') {
			let result = io::copy(&mut member, &mut io::sink());
			if !quiet || result.is_err() {
				let state = result.as_ref().map_or_else(ToString::to_string, |_| "OK".to_owned());
				writeln!(host.stdout, "    testing: {stored:<22}  {state}")?;
			}
			bad += usize::from(result.is_err());
			continue;
		}
		if args.has('p') || args.has('c') {
			if args.has('c') {
				writeln!(host.stdout, "  inflating: {stored}")?;
			}
			io::copy(&mut member, &mut host.stdout)?;
			continue;
		}
		// Nothing outside the target directory, whatever the name says.
		let parts: Vec<&str> =
			stored.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
		if parts.iter().any(|part| *part == ".." || part.contains(':')) {
			host.error(format!("{stored}: unsafe name, skipped"), 1);
			continue;
		}
		let Some(last) = parts.last() else { continue };
		let relative = if args.has('j') { (*last).to_owned() } else { parts.join("/") };
		let target = join(args.value('d').unwrap_or(""), &relative);
		let path = host.resolve(&target);
		if member.is_dir() {
			if !args.has('j') {
				host.fs().create_dir_all(&path).map_err(|error| Fail::file(&target, &error))?;
				if !quiet {
					writeln!(host.stdout, "   creating: {target}/")?;
				}
			}
			continue;
		}
		if host.fs().exists(&path) && !args.has('o') {
			if !args.has('n') {
				// Info-ZIP asks; nobody answers here.
				host.error(format!("{target} already exists; not replaced (-o replaces)"), 1);
			}
			continue;
		}
		if let Some(dir) = path.parent() {
			host.fs().create_dir_all(dir).map_err(|error| Fail::file(&target, &error))?;
		}
		let mut out = host.fs().create(&path).map_err(|error| Fail::file(&target, &error))?;
		if let Err(error) = io::copy(&mut member, &mut out) {
			host.error(format!("{target}: {}", strip_errno(&error)), 2);
			continue;
		}
		if let Some(time) = member.last_modified().and_then(local_time) {
			let _ = out.set_times(SystemTime::now(), SystemTime::from(time));
		}
		out.close().map_err(|error| Fail::file(&target, &error))?;
		if !quiet {
			let verb = if member.compression() == CompressionMethod::Stored {
				" extracting"
			} else {
				"  inflating"
			};
			writeln!(host.stdout, "{verb}: {target}")?;
		}
	}
	if count == 0 && !wanted.is_empty() {
		return Err(Fail { message: format!("filename not matched:  {}", members.join(" ")), code: 11 });
	}
	if listing && !bare {
		writeln!(host.stdout, "---------                     -------")?;
		let s = if count == 1 { "" } else { "s" };
		writeln!(host.stdout, "{total:>9}                     {count} file{s}")?;
	}
	if args.has('t') {
		if bad > 0 {
			return Err(Fail { message: format!("{bad} bad members in {name}"), code: 2 });
		}
		writeln!(host.stdout, "No errors detected in compressed data of {name}.")?;
	}
	Ok(host.exit_code())
}
