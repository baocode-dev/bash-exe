//! `file`, `install`, `shred`, `sync`, `chown` and `chgrp`.

use std::{
	io::{Read as _, Seek as _, SeekFrom, Write},
	time::SystemTime,
};

use rand::Rng as _;

use super::{Args, Fail, Run, Takes, base_name, join, open, read};
use crate::host::Host;

// ── file ────────────────────────────────────────────────────────────────────

/// How much of a file is looked at.
const SAMPLE: u64 = 256 * 1024;

pub(super) fn file(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "bikLhz0f:sNnrpE", &[
		("brief", Takes::Nothing, 'b'),
		("mime", Takes::Nothing, 'i'),
		("mime-type", Takes::Nothing, 'm'),
		("mime-encoding", Takes::Nothing, 'e'),
		("dereference", Takes::Nothing, 'L'),
		("no-dereference", Takes::Nothing, 'h'),
		("files-from", Takes::Value, 'f'),
		("print0", Takes::Nothing, '0'),
		("no-pad", Takes::Nothing, 'N'),
	])?;
	let mut names = Vec::new();
	if let Some(list) = args.value('f') {
		let list = read(host, list)?;
		names.extend(super::lines(&list, b'\n').map(|l| String::from_utf8_lossy(l).trim_end().to_owned()));
	}
	names.extend(args.operands.iter().cloned());
	if names.is_empty() {
		return Err(Fail::new("no file given"));
	}
	let shown = |name: &str| if name == "-" { "/dev/stdin".to_owned() } else { name.to_owned() };
	let widest = names.iter().map(|name| shown(name).chars().count()).max().unwrap_or(0);
	for name in &names {
		let (text, mime, charset) = look(host, name, args.has('L'));
		let answer = if args.has('m') {
			mime
		} else if args.has('e') {
			charset
		} else if args.has('i') {
			format!("{mime}; charset={charset}")
		} else {
			text
		};
		if args.has('b') {
			writeln!(host.stdout, "{answer}")?;
		} else {
			let name = shown(name);
			let pad = if args.has('N') { 0 } else { widest - name.chars().count() };
			let end = if args.has('0') { "\0" } else { ":" };
			writeln!(host.stdout, "{name}{end} {}{answer}", " ".repeat(pad))?;
		}
	}
	Ok(host.exit_code())
}

/// Description, MIME type and charset.
fn look(host: &Host, name: &str, follow: bool) -> (String, String, String) {
	let kind = |text: &str, mime: &str| (text.to_owned(), mime.to_owned(), "binary".to_owned());
	let mut size = None;
	if name != "-" {
		let path = host.resolve(name);
		let meta = host.fs().symlink_metadata(&path);
		if let Ok(meta) = &meta
			&& meta.is_symlink()
			&& !follow
		{
			let target = host.fs().read_link(&path).unwrap_or_default();
			let broken = if host.fs().exists(&path) { "" } else { "broken " };
			let target = target.display().to_string().replace('\\', "/");
			return kind(&format!("{broken}symbolic link to {target}"), "inode/symlink");
		}
		match host.fs().metadata(&path) {
			Ok(meta) if meta.is_dir() => return kind("directory", "inode/directory"),
			Ok(meta) => size = Some(meta.len()),
			Err(error) => {
				let why = crate::host::strip_errno(&error);
				return kind(&format!("cannot open `{name}' ({why})"), "cannot open");
			},
		}
	}
	let mut data = Vec::new();
	match open(host, name) {
		Ok(input) => {
			if let Err(error) = input.take(SAMPLE).read_to_end(&mut data) {
				return kind(&format!("cannot read ({error})"), "cannot read");
			}
		},
		Err(fail) => return kind(&format!("cannot open ({})", fail.message), "cannot open"),
	}
	if data.is_empty() {
		return kind("empty", "inode/x-empty");
	}
	if let Some((text, mime)) = magic(&data) {
		return kind(&text, mime);
	}
	let whole = size.map_or(data.len() as u64 != SAMPLE, |size| size <= data.len() as u64);
	describe_text(&data, whole).unwrap_or_else(|| kind("data", "application/octet-stream"))
}

fn u16_at(data: &[u8], at: usize) -> u16 {
	data.get(at..at + 2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(data: &[u8], at: usize) -> u32 {
	data.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u32_be(data: &[u8], at: usize) -> u32 {
	u32_at(data, at).swap_bytes()
}

fn magic(data: &[u8]) -> Option<(String, &'static str)> {
	let starts = |magic: &[u8]| data.starts_with(magic);
	let has = |at: usize, magic: &[u8]| data.get(at..).is_some_and(|rest| rest.starts_with(magic));
	let plain: &[(&[u8], &str, &'static str)] = &[
		(b"BZh", "bzip2 compressed data", "application/x-bzip2"),
		(b"\xfd7zXZ\0", "XZ compressed data", "application/x-xz"),
		(b"\x28\xb5\x2f\xfd", "Zstandard compressed data (v0.8+)", "application/zstd"),
		(b"7z\xbc\xaf\x27\x1c", "7-zip archive data", "application/x-7z-compressed"),
		(b"Rar!\x1a\x07\x01\0", "RAR archive data, v5", "application/x-rar"),
		(b"Rar!\x1a\x07\0", "RAR archive data, v4", "application/x-rar"),
		(b"MSCF\0\0\0\0", "Microsoft Cabinet archive data", "application/vnd.ms-cab-compressed"),
		(b"\0asm", "WebAssembly (wasm) binary module", "application/wasm"),
		(b"\xca\xfe\xba\xbe", "compiled Java class data", "application/x-java-applet"),
		(b"!<arch>\n", "current ar archive", "application/x-archive"),
		(b"\xff\xd8\xff", "JPEG image data", "image/jpeg"),
		(b"II*\0", "TIFF image data, little-endian", "image/tiff"),
		(b"MM\0*", "TIFF image data, big-endian", "image/tiff"),
		(b"\0\0\x01\0", "MS Windows icon resource", "image/vnd.microsoft.icon"),
		(b"OggS", "Ogg data", "application/ogg"),
		(b"fLaC", "FLAC audio bitstream data", "audio/flac"),
		(b"ID3", "Audio file with ID3 version 2", "audio/mpeg"),
		(b"\x1a\x45\xdf\xa3", "Matroska data", "video/x-matroska"),
		(b"wOFF", "Web Open Font Format", "font/woff"),
		(b"wOF2", "Web Open Font Format (Version 2)", "font/woff2"),
		(b"OTTO", "OpenType font data", "application/vnd.ms-opentype"),
		(b"\0\x01\0\0\0", "TrueType Font data", "font/sfnt"),
		(b"PAR1", "Apache Parquet", "application/vnd.apache.parquet"),
		(
			b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1",
			"Composite Document File V2 Document",
			"application/x-ole-storage",
		),
		(b"L\0\0\0\x01\x14\x02\0", "MS Windows shortcut", "application/x-ms-shortcut"),
		(b"regf", "MS Windows registry file, NT/2000 or above", "application/octet-stream"),
	];
	if starts(b"\x1f\x8b") {
		let name = (data.get(3).is_some_and(|flags| flags & 8 != 0 && flags & 4 == 0))
			.then(|| data.get(10..)?.split(|&byte| byte == 0).next())
			.flatten()
			.map(|name| format!(", was \"{}\"", String::from_utf8_lossy(name)))
			.unwrap_or_default();
		return Some((format!("gzip compressed data{name}"), "application/gzip"));
	}
	if starts(b"\x89PNG\r\n\x1a\n") {
		let color = match data.get(25) {
			Some(0) => "grayscale",
			Some(2) => "RGB",
			Some(3) => "colormap",
			Some(4) => "gray+alpha",
			_ => "RGBA",
		};
		let lace = if data.get(28) == Some(&1) { "interlaced" } else { "non-interlaced" };
		let (width, height) = (u32_be(data, 16), u32_be(data, 20));
		let bits = data.get(24).copied().unwrap_or(8);
		let text = format!("PNG image data, {width} x {height}, {bits}-bit/color {color}, {lace}");
		return Some((text, "image/png"));
	}
	if starts(b"GIF87a") || starts(b"GIF89a") {
		let version = String::from_utf8_lossy(&data[3..6]).into_owned();
		let (width, height) = (u16_at(data, 6), u16_at(data, 8));
		return Some((format!("GIF image data, version {version}, {width} x {height}"), "image/gif"));
	}
	if starts(b"BM") && u32_at(data, 14) >= 12 && u32_at(data, 6) == 0 {
		let (width, height, bits) = (u32_at(data, 18), u32_at(data, 22), u16_at(data, 28));
		let text = format!("PC bitmap, Windows 3.x format, {width} x {height} x {bits}");
		return Some((text, "image/bmp"));
	}
	if starts(b"RIFF") {
		return Some(match data.get(8..12) {
			Some(b"WEBP") => ("RIFF (little-endian) data, Web/P image".into(), "image/webp"),
			Some(b"WAVE") => ("RIFF (little-endian) data, WAVE audio".into(), "audio/x-wav"),
			Some(b"AVI ") => ("RIFF (little-endian) data, AVI".into(), "video/x-msvideo"),
			_ => ("RIFF (little-endian) data".into(), "application/octet-stream"),
		});
	}
	if has(4, b"ftyp") {
		let brand = String::from_utf8_lossy(data.get(8..12).unwrap_or_default()).into_owned();
		let mime = match brand.as_str() {
			"avif" => "image/avif",
			"heic" | "mif1" => "image/heic",
			"qt  " => "video/quicktime",
			"M4A " => "audio/x-m4a",
			_ => "video/mp4",
		};
		return Some((format!("ISO Media, brand {}", brand.trim_end()), mime));
	}
	if starts(b"%PDF-") {
		let version: String = data[5..].iter().take(3).map(|&b| b as char).collect();
		return Some((format!("PDF document, version {version}"), "application/pdf"));
	}
	if starts(b"SQLite format 3\0") {
		return Some(("SQLite 3.x database".into(), "application/vnd.sqlite3"));
	}
	if starts(b"\x7fELF") {
		let bits = if data.get(4) == Some(&2) { "64-bit" } else { "32-bit" };
		let kind = match u16_at(data, 16) {
			1 => "relocatable",
			2 => "executable",
			3 => "shared object",
			_ => "core file",
		};
		let machine = match u16_at(data, 18) {
			3 => "Intel 80386",
			0x28 => "ARM",
			0x3e => "x86-64",
			0xb7 => "ARM aarch64",
			0xf3 => "UCB RISC-V",
			_ => "unknown machine",
		};
		let order = if data.get(5) == Some(&2) { "MSB" } else { "LSB" };
		let mime = match u16_at(data, 16) {
			3 => "application/x-sharedlib",
			1 => "application/x-object",
			_ => "application/x-executable",
		};
		return Some((format!("ELF {bits} {order} {kind}, {machine}"), mime));
	}
	if starts(b"MZ") {
		let at = u32_at(data, 60) as usize;
		if !has(at, b"PE\0\0") {
			return Some(("MS-DOS executable".into(), "application/x-dosexec"));
		}
		let machine = match u16_at(data, at + 4) {
			0x14c => "Intel i386",
			0x8664 => "x86-64",
			0xaa64 => "Aarch64",
			_ => "unknown machine",
		};
		let plus = if u16_at(data, at + 24) == 0x20b { "PE32+" } else { "PE32" };
		let dll = if u16_at(data, at + 22) & 0x2000 != 0 { " (DLL)" } else { "" };
		let system = match u16_at(data, at + 24 + 68) {
			1 => "(native)",
			2 => "(GUI)",
			3 => "(console)",
			10..=13 => "(EFI)",
			_ => "",
		};
		let sections = u16_at(data, at + 6);
		let text =
			format!("{plus} executable{dll} {system} {machine}, for MS Windows, {sections} sections");
		return Some((text, "application/vnd.microsoft.portable-executable"));
	}
	if [0xfeed_facf, 0xfeed_face].contains(&u32_at(data, 0)) {
		return Some(("Mach-O executable".into(), "application/x-mach-binary"));
	}
	if starts(b"PK\x03\x04") {
		let head = &data[..data.len().min(8192)];
		let mentions = |text: &[u8]| bstr::ByteSlice::contains_str(head, text);
		return Some(if mentions(b"word/") {
			("Microsoft Word 2007+".into(), "application/vnd.openxmlformats-officedocument.wordprocessingml.document")
		} else if mentions(b"xl/") {
			("Microsoft Excel 2007+".into(), "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
		} else if mentions(b"ppt/") {
			("Microsoft PowerPoint 2007+".into(), "application/vnd.openxmlformats-officedocument.presentationml.presentation")
		} else if has(30, b"mimetypeapplication/epub+zip") {
			("EPUB document".into(), "application/epub+zip")
		} else if mentions(b"META-INF/") {
			("Java archive data (JAR)".into(), "application/java-archive")
		} else {
			let version = u16_at(data, 4);
			let text = format!("Zip archive data, at least v{}.{} to extract", version / 10, version % 10);
			(text, "application/zip")
		});
	}
	if starts(b"PK\x05\x06") {
		return Some(("Zip archive data (empty)".into(), "application/zip"));
	}
	if has(257, b"ustar") {
		let gnu = if has(257, b"ustar  \0") { " (GNU)" } else { "" };
		return Some((format!("POSIX tar archive{gnu}"), "application/x-tar"));
	}
	if data.len() > 2 && data[0] == 0xff && data[1] & 0xe6 == 0xe2 {
		return Some(("MPEG ADTS, layer III".into(), "audio/mpeg"));
	}
	plain
		.iter()
		.find(|(magic, ..)| starts(magic))
		.map(|(_, text, mime)| ((*text).to_owned(), *mime))
}

fn describe_text(data: &[u8], whole: bool) -> Option<(String, String, String)> {
	let (decoded, encoding, charset);
	if let Some(rest) = data.strip_prefix(b"\xef\xbb\xbf") {
		(decoded, encoding, charset) =
			(String::from_utf8_lossy(rest).into_owned(), "Unicode text, UTF-8 (with BOM) text", "utf-8");
	} else if data.starts_with(b"\xff\xfe") || data.starts_with(b"\xfe\xff") {
		let little = data[0] == 0xff;
		let (from, name, set) = if little {
			(encoding_rs::UTF_16LE, "Unicode text, UTF-16, little-endian text", "utf-16le")
		} else {
			(encoding_rs::UTF_16BE, "Unicode text, UTF-16, big-endian text", "utf-16be")
		};
		(decoded, encoding, charset) = (from.decode(data).0.into_owned(), name, set);
	} else {
		if data.iter().any(|byte| matches!(byte, 0..=6 | 14..=26 | 28..=31 | 127)) {
			return None;
		}
		match std::str::from_utf8(data) {
			Ok(text) if text.is_ascii() => {
				(decoded, encoding, charset) = (text.to_owned(), "ASCII text", "us-ascii");
			},
			Ok(text) => {
				(decoded, encoding, charset) = (text.to_owned(), "Unicode text, UTF-8 text", "utf-8");
			},
			// Cut inside a character by the sample's end.
			Err(error) if !whole && error.error_len().is_none() => {
				let text = String::from_utf8_lossy(&data[..error.valid_up_to()]).into_owned();
				(decoded, encoding, charset) = (text, "Unicode text, UTF-8 text", "utf-8");
			},
			Err(_) => {
				let c1 = data.iter().any(|byte| (0x80..0xa0).contains(byte));
				(encoding, charset) = if c1 {
					("Non-ISO extended-ASCII text", "unknown-8bit")
				} else {
					("ISO-8859 text", "iso-8859-1")
				};
				decoded = data.iter().map(|&byte| byte as char).collect();
			},
		}
	}
	let start = decoded.trim_start();
	let lower = start.get(..start.len().min(256)).unwrap_or("").to_ascii_lowercase();
	let mut mime = "text/plain";
	let mut what = String::new();
	if let Some(line) = decoded.strip_prefix("#!") {
		let mut words = line.lines().next().unwrap_or("").split_whitespace();
		let mut program = words.next().map_or("", base_name);
		if program == "env" {
			program = words.find(|word| !word.starts_with('-')).unwrap_or("env");
		}
		let name;
		(name, mime) = match program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.') {
			"bash" => ("Bourne-Again shell", "text/x-shellscript"),
			"sh" | "dash" => ("POSIX shell", "text/x-shellscript"),
			"zsh" => ("Paul Falstad's zsh", "text/x-shellscript"),
			"python" => ("Python", "text/x-script.python"),
			"perl" => ("Perl", "text/x-perl"),
			"ruby" => ("Ruby", "text/x-ruby"),
			"node" => ("Node.js", "application/javascript"),
			_ => (program, "text/plain"),
		};
		what = format!("{name} script, ");
	} else if whole && start.starts_with(['{', '[']) && serde_json::from_str::<serde::de::IgnoredAny>(start).is_ok() {
		mime = "application/json";
		what = "JSON text data, ".into();
	} else if lower.starts_with("<!doctype html") || lower.starts_with("<html") {
		mime = "text/html";
		what = "HTML document, ".into();
	} else if lower.starts_with("<?xml") {
		(what, mime) = if decoded.contains("<svg") {
			("SVG Scalable Vector Graphics image, ".into(), "image/svg+xml")
		} else {
			("XML 1.0 document, ".into(), "text/xml")
		};
	} else if lower.starts_with("<svg") {
		(what, mime) = ("SVG Scalable Vector Graphics image, ".into(), "image/svg+xml");
	}
	let crlf = decoded.matches("\r\n").count();
	let lf = decoded.matches('\n').count() - crlf;
	let cr = decoded.matches('\r').count() - crlf;
	let mut ends = Vec::new();
	for (count, name) in [(crlf, "CRLF"), (cr, "CR"), (lf, "LF")] {
		if count > 0 {
			ends.push(name);
		}
	}
	let mut text = if mime == "application/json" {
		what.trim_end_matches(", ").to_owned()
	} else {
		format!("{what}{encoding}{}", if what.contains("script") { " executable" } else { "" })
	};
	if decoded.lines().any(|line| line.len() > 300) {
		let longest = decoded.lines().map(str::len).max().unwrap_or(0);
		text.push_str(&format!(", with very long lines ({longest})"));
	}
	match ends.as_slice() {
		["LF"] => {},
		[] => text.push_str(", with no line terminators"),
		_ => text.push_str(&format!(", with {} line terminators", ends.join(", "))),
	}
	Some((text, mime.to_owned(), charset.to_owned()))
}

// ── install ─────────────────────────────────────────────────────────────────

pub(super) fn install(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "bcCdDm:o:g:pst:TvS:", &[
		("directory", Takes::Nothing, 'd'),
		("mode", Takes::Value, 'm'),
		("owner", Takes::Value, 'o'),
		("group", Takes::Value, 'g'),
		("preserve-timestamps", Takes::Nothing, 'p'),
		("strip", Takes::Nothing, 's'),
		("target-directory", Takes::Value, 't'),
		("no-target-directory", Takes::Nothing, 'T'),
		("verbose", Takes::Nothing, 'v'),
		("compare", Takes::Nothing, 'C'),
		("backup", Takes::Optional, 'b'),
		("suffix", Takes::Value, 'S'),
	])?;
	if args.has('s') {
		return Err(Fail::new("option not supported here: -s"));
	}
	let octal = args.value('m').and_then(|mode| u32::from_str_radix(mode, 8).ok());
	if args.value('m').is_some_and(|mode| octal.is_none() && !mode.contains(['+', '=', '-'])) {
		return Err(Fail::new(format!("invalid mode: '{}'", args.value('m').unwrap_or(""))));
	}
	if args.has('d') {
		if args.operands.is_empty() {
			return Err(Fail::new("missing file operand"));
		}
		for dir in &args.operands {
			let new = !host.fs().is_dir(host.resolve(dir));
			if let Err(error) = host.fs().create_dir_all(host.resolve(dir)) {
				host.error(format!("cannot create directory '{dir}': {}", crate::host::strip_errno(&error)), 1);
			} else if new && args.has('v') {
				writeln!(host.stdout, "install: creating directory '{dir}'")?;
			}
		}
		return Ok(host.exit_code());
	}
	let mut sources = args.operands.clone();
	let target = match args.value('t') {
		Some(dir) => dir.to_owned(),
		None => sources.pop().ok_or_else(|| Fail::new("missing file operand"))?,
	};
	if sources.is_empty() {
		return Err(Fail::new(format!("missing destination file operand after '{target}'")));
	}
	let into = args.has('t') || (!args.has('T') && host.fs().is_dir(host.resolve(&target)));
	if into && args.has('D') {
		let made = host.fs().create_dir_all(host.resolve(&target));
		made.map_err(|error| Fail::file(&target, &error))?;
	}
	if (sources.len() > 1 || into) && !host.fs().is_dir(host.resolve(&target)) {
		return Err(Fail::new(format!("target '{target}' is not a directory")));
	}
	for source in &sources {
		let goal = if into { join(&target, base_name(source)) } else { target.clone() };
		let path = host.resolve(&goal);
		if args.has('D')
			&& let Some(parent) = path.parent()
		{
			host.fs().create_dir_all(parent).map_err(|error| Fail::file(&goal, &error))?;
		}
		let data = match read(host, source) {
			Ok(data) => data,
			Err(fail) => {
				host.error(format!("cannot stat {}", fail.message), 1);
				continue;
			},
		};
		if args.has('C') && host.fs().read(&path).is_ok_and(|old| old == data) {
			continue;
		}
		if args.has('b') && host.fs().exists(&path) {
			let backup = format!("{goal}{}", args.value('S').unwrap_or("~"));
			let kept = host.fs().rename(&path, host.resolve(&backup));
			kept.map_err(|error| Fail::file(&backup, &error))?;
		}
		// A new file takes the place, as a running program's cannot be written.
		crate::atomic_write::replace(host.fs(), &path, &data, "install")
			.map_err(|error| Fail::file(&goal, &error))?;
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt as _;
			let mode = std::fs::Permissions::from_mode(octal.unwrap_or(0o755));
			host.fs().set_permissions(&path, mode.into()).map_err(|error| Fail::file(&goal, &error))?;
		}
		if args.has('p')
			&& let Ok(time) = host.fs().metadata(host.resolve(source)).and_then(|meta| meta.modified())
		{
			let _ = host.fs().set_times(&path, SystemTime::now(), time, true);
		}
		if args.has('v') {
			writeln!(host.stdout, "'{source}' -> '{goal}'")?;
		}
	}
	Ok(host.exit_code())
}

// ── shred, sync, chown ──────────────────────────────────────────────────────

pub(super) fn shred(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "fn:uvzxs:", &[
		("force", Takes::Nothing, 'f'),
		("iterations", Takes::Value, 'n'),
		("remove", Takes::Optional, 'u'),
		("verbose", Takes::Nothing, 'v'),
		("zero", Takes::Nothing, 'z'),
		("exact", Takes::Nothing, 'x'),
	])?;
	if args.has('s') {
		return Err(Fail::new("option not supported here: -s"));
	}
	if args.operands.is_empty() {
		return Err(Fail::new("missing file operand"));
	}
	let passes: usize = args.number('n')?.unwrap_or(3);
	for name in &args.operands {
		let path = host.resolve(name);
		let mut options = pi_vfs::OpenOptions::new();
		options.write(true);
		let result = (|| {
			let size = host.fs().metadata(&path)?.len();
			let mut file = host.fs().open_with(&path, &options)?;
			let mut block = vec![0_u8; 64 * 1024];
			for pass in 0..passes + usize::from(args.has('z')) {
				file.seek(SeekFrom::Start(0))?;
				let mut left = size;
				while left > 0 {
					if host.is_cancelled() {
						return Err(pi_vfs::cancelled());
					}
					if pass < passes {
						rand::rng().fill_bytes(&mut block);
					} else {
						block.fill(0);
					}
					let n = left.min(block.len() as u64);
					file.write_all(&block[..n as usize])?;
					left -= n;
				}
				file.sync_all()?;
			}
			file.close()
		})();
		if let Err(error) = result {
			host.error(format!("{name}: failed to open for writing: {}", crate::host::strip_errno(&error)), 1);
			continue;
		}
		if args.has('v') {
			writeln!(host.stderr, "shred: {name}: {passes} passes done")?;
		}
		if args.has('u') {
			host.fs().remove_file(&path).map_err(|error| Fail::file(name, &error))?;
		}
	}
	Ok(host.exit_code())
}

pub(super) fn sync(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "df", &[
		("data", Takes::Nothing, 'd'),
		("file-system", Takes::Nothing, 'f'),
	])?;
	// Without a file: Windows writes its cache out by itself, and flushing a
	// volume takes an administrator.
	for name in &args.operands {
		let mut options = pi_vfs::OpenOptions::new();
		options.write(true);
		let path = host.resolve(name);
		if host.fs().is_dir(&path) {
			continue;
		}
		let done = host.fs().open_with(path, &options).and_then(|file| file.sync_all());
		if let Err(error) = done {
			host.error(format!("error syncing '{name}': {}", crate::host::strip_errno(&error)), 1);
		}
	}
	Ok(host.exit_code())
}

/// On Windows, as in Git Bash, a file's owner stays who it is: this only
/// tells whether the files are there.
pub(super) fn chown(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "RhvcfHLP", &[
		("recursive", Takes::Nothing, 'R'),
		("no-dereference", Takes::Nothing, 'h'),
		("verbose", Takes::Nothing, 'v'),
		("changes", Takes::Nothing, 'c'),
		("silent", Takes::Nothing, 'f'),
		("quiet", Takes::Nothing, 'f'),
		("reference", Takes::Value, 'r'),
	])?;
	let files = if args.has('r') { &args.operands[..] } else { args.operands.get(1..).unwrap_or_default() };
	if files.is_empty() {
		return Err(Fail::new("missing operand"));
	}
	for name in files {
		if let Err(error) = host.fs().symlink_metadata(host.resolve(name)) {
			host.error(format!("cannot access '{name}': {}", crate::host::strip_errno(&error)), 1);
		}
	}
	Ok(host.exit_code())
}
