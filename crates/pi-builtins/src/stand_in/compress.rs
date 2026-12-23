//! `gzip`, `bzip2`, `xz`, `zstd` and their other names.

use std::{
	io::{self, BufReader, Read, Write},
	time::{Duration, SystemTime, UNIX_EPOCH},
};

use super::{Args, Fail, Run, Takes, base_name, join};
use crate::host::{Host, strip_errno};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
	Gzip,
	Bzip2,
	Xz,
	Zstd,
}

impl Format {
	/// The suffix it writes, then those it reads with what replaces them.
	const fn suffixes(self) -> (&'static str, &'static [(&'static str, &'static str)]) {
		match self {
			Self::Gzip => (".gz", &[
				(".tgz", ".tar"),
				(".taz", ".tar"),
				(".gz", ""),
				("-gz", ""),
				(".z", ""),
				(".Z", ""),
			]),
			Self::Bzip2 => {
				(".bz2", &[(".tbz2", ".tar"), (".tbz", ".tar"), (".bz2", ""), (".bz", "")])
			},
			Self::Xz => (".xz", &[(".txz", ".tar"), (".xz", "")]),
			Self::Zstd => (".zst", &[(".tzst", ".tar"), (".zst", "")]),
		}
	}

	const fn magic(self) -> &'static [u8] {
		match self {
			Self::Gzip => &[0x1f, 0x8b],
			Self::Bzip2 => b"BZh",
			Self::Xz => &[0xfd, b'7', b'z', b'X', b'Z', 0],
			Self::Zstd => &[0x28, 0xb5, 0x2f, 0xfd],
		}
	}

	const fn name(self) -> &'static str {
		match self {
			Self::Gzip => "gzip",
			Self::Bzip2 => "bzip2",
			Self::Xz => "xz",
			Self::Zstd => "zstd",
		}
	}
}

pub(super) fn gzip(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Gzip, "")
}
pub(super) fn gunzip(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Gzip, "d")
}
pub(super) fn zcat(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Gzip, "dc")
}
pub(super) fn bzip2(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Bzip2, "")
}
pub(super) fn bunzip2(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Bzip2, "d")
}
pub(super) fn bzcat(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Bzip2, "dc")
}
pub(super) fn xz(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Xz, "")
}
pub(super) fn unxz(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Xz, "d")
}
pub(super) fn xzcat(host: &mut Host, argv: &[String]) -> Run {
	run(host, argv, Format::Xz, "dc")
}
pub(super) fn zstd(host: &mut Host, argv: &[String]) -> Run {
	run_zstd(host, argv, "")
}
pub(super) fn unzstd(host: &mut Host, argv: &[String]) -> Run {
	run_zstd(host, argv, "d")
}
pub(super) fn zstdcat(host: &mut Host, argv: &[String]) -> Run {
	run_zstd(host, argv, "dcf")
}

struct Job {
	format:     Format,
	decompress: bool,
	stdout:     bool,
	keep:       bool,
	force:      bool,
	test:       bool,
	list:       bool,
	verbose:    bool,
	no_name:    bool,
	level:      i32,
	/// zstd's window, as a power of two, when it is not the level's.
	window:     Option<u32>,
	suffix:     String,
	/// The output's name, instead of one made from the input's (zstd's `-o`).
	output:     Option<String>,
}

fn run(host: &mut Host, argv: &[String], format: Format, implied: &str) -> Run {
	let args = Args::parse(argv, "cdfhklnNqrtvzaeS:T:0123456789", &[
		("stdout", Takes::Nothing, 'c'),
		("to-stdout", Takes::Nothing, 'c'),
		("decompress", Takes::Nothing, 'd'),
		("uncompress", Takes::Nothing, 'd'),
		("compress", Takes::Nothing, 'z'),
		("force", Takes::Nothing, 'f'),
		("keep", Takes::Nothing, 'k'),
		("list", Takes::Nothing, 'l'),
		("no-name", Takes::Nothing, 'n'),
		("name", Takes::Nothing, 'N'),
		("quiet", Takes::Nothing, 'q'),
		("silent", Takes::Nothing, 'q'),
		("recursive", Takes::Nothing, 'r'),
		("test", Takes::Nothing, 't'),
		("verbose", Takes::Nothing, 'v'),
		("suffix", Takes::Value, 'S'),
		("threads", Takes::Value, 'T'),
		("extreme", Takes::Nothing, 'e'),
		("fast", Takes::Nothing, '1'),
		("best", Takes::Nothing, '9'),
	])?;
	let default = if format == Format::Bzip2 { 9 } else { 6 };
	let last = args
		.options
		.iter()
		.rev()
		.find_map(|(letter, _)| matches!(letter, 'd' | 'z').then_some(*letter));
	let list = args.has('l');
	if list && format != Format::Gzip {
		return Err(Fail::new("option not supported here: -l"));
	}
	let job = Job {
		format,
		decompress: last.map_or(implied.contains('d'), |letter| letter == 'd') || args.has('t') || list,
		stdout: args.has('c') || implied.contains('c'),
		keep: args.has('k'),
		force: args.has('f'),
		test: args.has('t'),
		list,
		verbose: args.has('v'),
		no_name: args.has('n'),
		level: args
			.options
			.iter()
			.rev()
			.find_map(|(letter, _)| letter.to_digit(10))
			.map_or(default, u32::cast_signed),
		window: None,
		suffix: args.value('S').unwrap_or(format.suffixes().0).to_owned(),
		output: None,
	};
	// Without one, a file and its compressed self have one name.
	if job.suffix.is_empty() {
		return Err(Fail::new("invalid suffix ''"));
	}
	if list {
		writeln!(host.stdout, "         compressed        uncompressed  ratio uncompressed_name")?;
	}
	each(host, &job, &args)
}

/// `zstd`: it keeps the files it reads and always fails with 1, and its
/// levels may have two digits.
fn run_zstd(host: &mut Host, argv: &[String], implied: &str) -> Run {
	let (argv, level) = split_level(argv);
	let args = Args::parse(&argv, "cdfkqrtvzCo:T:", &[
		("stdout", Takes::Nothing, 'c'),
		("decompress", Takes::Nothing, 'd'),
		("uncompress", Takes::Nothing, 'd'),
		("compress", Takes::Nothing, 'z'),
		("force", Takes::Nothing, 'f'),
		("keep", Takes::Nothing, 'k'),
		("rm", Takes::Nothing, 'R'),
		("quiet", Takes::Nothing, 'q'),
		("no-progress", Takes::Nothing, 'q'),
		("test", Takes::Nothing, 't'),
		("verbose", Takes::Nothing, 'v'),
		("threads", Takes::Value, 'T'),
		("check", Takes::Nothing, 'C'),
		("ultra", Takes::Nothing, 'U'),
		("fast", Takes::Optional, 'F'),
		("long", Takes::Optional, 'L'),
	])?;
	let last = |either: [char; 2]| {
		let mut options = args.options.iter().rev();
		options.find_map(|(letter, _)| either.contains(letter).then_some(*letter))
	};
	let fast = match args.value('F') {
		Some("") => Some(1),
		_ => args.number::<i32>('F')?,
	};
	let window = match args.value('L') {
		Some("") => Some(27),
		_ => args.number('L')?,
	};
	let highest = if args.has('U') { 22 } else { 19 };
	let job = Job {
		format: Format::Zstd,
		decompress: last(['d', 'z']).map_or(implied.contains('d'), |letter| letter == 'd') || args.has('t'),
		stdout: args.has('c') || implied.contains('c'),
		keep: last(['k', 'R']) != Some('R'),
		force: args.has('f') || implied.contains('f'),
		test: args.has('t'),
		list: false,
		verbose: args.has('v'),
		no_name: true,
		level: fast.map_or(level.unwrap_or(3).min(highest), |fast| -fast),
		window,
		suffix: Format::Zstd.suffixes().0.to_owned(),
		output: args.value('o').map(str::to_owned),
	};
	if job.output.is_some() && args.operands.len() > 1 {
		return Err(Fail::new("option not supported here: -o with several files"));
	}
	each(host, &job, &args)
}

/// zstd's arguments without the level among them (`-19`, `-q9`), and it.
fn split_level(argv: &[String]) -> (Vec<String>, Option<i32>) {
	let mut kept = Vec::new();
	let mut level = None;
	let mut rest = argv.iter();
	while let Some(arg) = rest.next() {
		if arg == "--" {
			kept.push(arg.clone());
			break;
		}
		if arg.len() < 2 || !arg.starts_with('-') || arg.starts_with("--") {
			kept.push(arg.clone());
			continue;
		}
		// What follows `-o` or `-T` is its value.
		let options = arg.find(['o', 'T']).unwrap_or(arg.len());
		let (options, value) = arg.split_at(options);
		let digits: String = options.chars().filter(char::is_ascii_digit).collect();
		level = digits.parse().ok().or(level);
		let letters = options.replace(|c: char| c.is_ascii_digit(), "") + value;
		if letters != "-" {
			kept.push(letters);
		}
		if value.len() == 1 {
			kept.extend(rest.next().cloned());
		}
	}
	kept.extend(rest.cloned());
	(kept, level)
}

fn each(host: &mut Host, job: &Job, args: &Args) -> Run {
	let mut files = args.files();
	if args.has('r') {
		let mut all = Vec::new();
		for file in files {
			walk(host, &file, &mut all);
		}
		files = all;
	}
	for file in files {
		if host.is_cancelled() {
			return Ok(130);
		}
		if let Err(fail) = one(host, job, &file) {
			if host.sigpipe_hit() {
				return Ok(host.exit_code());
			}
			// gzip and the others warn with 2, zstd knows only 1.
			let code = if job.format == Format::Zstd { 1 } else { fail.code };
			host.error(fail.message, code);
		}
	}
	Ok(host.exit_code())
}

/// The files under `name`, itself when it is one.
fn walk(host: &mut Host, name: &str, all: &mut Vec<String>) {
	if name == "-" || !host.fs().is_dir(host.resolve(name)) {
		all.push(name.to_owned());
		return;
	}
	let entries = match host.fs().read_dir(host.resolve(name)) {
		Ok(entries) => entries,
		Err(error) => {
			host.error(format!("{name}: {}", strip_errno(&error)), 1);
			return;
		},
	};
	let mut names: Vec<String> = entries
		.flatten()
		.map(|entry| join(name, &entry.file_name().to_string_lossy()))
		.collect();
	names.sort_unstable();
	for name in names {
		walk(host, &name, all);
	}
}

fn one(host: &mut Host, job: &Job, name: &str) -> Result<(), Fail> {
	let shown = if name == "-" { "stdin" } else { name };
	let failed = |error: io::Error| Fail::new(format!("{shown}: {}", strip_errno(&error)));
	let to_stdout = match &job.output {
		Some(output) => output == "-",
		None => job.stdout || name == "-",
	};
	if name != "-" && host.fs().is_dir(host.resolve(name)) {
		return Err(Fail { message: format!("{name} is a directory -- ignored"), code: 2 });
	}
	// What the output is called, before anything is read.
	let target = if job.test || job.list || to_stdout {
		None
	} else if job.output.is_some() {
		job.output.clone()
	} else if job.decompress {
		let stem = name.strip_suffix(job.suffix.as_str()).map(str::to_owned).or_else(|| {
			let known = job.format.suffixes().1;
			known
				.iter()
				.find_map(|(suffix, instead)| Some(format!("{}{instead}", name.strip_suffix(suffix)?)))
		});
		Some(stem.filter(|stem| !base_name(stem).is_empty()).ok_or_else(|| Fail {
			message: format!("{name}: unknown suffix -- ignored"),
			code:    2,
		})?)
	} else if name.ends_with(job.suffix.as_str()) && !job.force && job.format != Format::Zstd {
		let message = format!("{name} already has {} suffix -- unchanged", job.suffix);
		return Err(Fail { message, code: 2 });
	} else {
		Some(format!("{name}{}", job.suffix))
	};
	if let Some(target) = &target
		&& !job.force
		&& host.fs().exists(host.resolve(target))
	{
		return Err(Fail { message: format!("{target} already exists;\tnot overwritten"), code: 2 });
	}
	let modified = (name != "-")
		.then(|| host.fs().metadata(host.resolve(name)).and_then(|meta| meta.modified()).ok())
		.flatten();

	let mut input = Counted { inner: super::open(host, name)?, count: 0 };
	let mut written = 0;
	let mut transfer = |out: &mut dyn Write| -> io::Result<()> {
		let mut out = Tally { inner: out, count: &mut written };
		if job.decompress {
			decompress(job, &mut input, &mut out)
		} else {
			let label = (!job.no_name && name != "-").then_some((name, modified));
			compress(job, &mut input, &mut out, label)
		}
	};
	let Some(target) = target else {
		if job.test || job.list {
			transfer(&mut io::sink()).map_err(failed)?;
		} else {
			transfer(&mut host.stdout).map_err(failed)?;
		}
		if job.list {
			let stem = name.strip_suffix(job.suffix.as_str()).unwrap_or(name);
			let ratio = percent(input.count, written);
			writeln!(host.stdout, "{:>19} {written:>19} {ratio:>5.1}% {stem}", input.count)?;
		}
		return Ok(());
	};
	if job.decompress && name != "-" {
		// Before a file already there is given up for it.
		let mut start = Vec::new();
		let magic = job.format.magic();
		super::open(host, name)?.take(magic.len() as u64).read_to_end(&mut start).map_err(failed)?;
		check_magic(job, &start).map_err(failed)?;
	}
	let path = host.resolve(&target);
	let mut out = host.fs().create(&path).map_err(|error| Fail::file(&target, &error))?;
	let result = transfer(&mut out).and_then(|()| {
		if let Some(modified) = modified {
			let _ = out.set_times(SystemTime::now(), modified);
		}
		out.close()
	});
	drop(input.inner);
	if let Err(error) = result {
		let _ = host.fs().for_cleanup().remove_file(&path);
		return Err(failed(error));
	}
	if job.verbose {
		let (packed, plain) =
			if job.decompress { (input.count, written) } else { (written, input.count) };
		let what = if job.keep { "created" } else { "replaced with" };
		writeln!(host.stderr, "{name}:\t{:5.1}% -- {what} {target}", percent(packed, plain))?;
	}
	if !job.keep && name != "-" {
		host
			.fs()
			.remove_file(host.resolve(name))
			.map_err(|error| Fail::file(name, &error))?;
	}
	Ok(())
}

/// How much smaller `packed` is than `plain`.
fn percent(packed: u64, plain: u64) -> f64 {
	if plain == 0 { 0.0 } else { 100.0 - 100.0 * packed as f64 / plain as f64 }
}

fn compress(
	job: &Job,
	input: &mut dyn Read,
	out: &mut dyn Write,
	label: Option<(&str, Option<SystemTime>)>,
) -> io::Result<()> {
	match job.format {
		Format::Gzip => {
			let mut header = flate2::GzBuilder::new();
			if let Some((name, modified)) = label {
				let seconds = modified
					.and_then(|time| time.duration_since(UNIX_EPOCH).ok())
					.map_or(0, |since: Duration| u32::try_from(since.as_secs()).unwrap_or(0));
				header = header.filename(base_name(name)).mtime(seconds);
			}
			let mut encoder = header.write(out, flate2::Compression::new(job.level.clamp(1, 9).cast_unsigned()));
			io::copy(input, &mut encoder)?;
			encoder.finish()?;
		},
		Format::Bzip2 => {
			let level = ::bzip2::Compression::new(job.level.clamp(1, 9).cast_unsigned());
			let mut encoder = ::bzip2::write::BzEncoder::new(out, level);
			io::copy(input, &mut encoder)?;
			encoder.finish()?;
		},
		Format::Xz => {
			let options = lzma_rust2::XzOptions::with_preset(job.level.cast_unsigned());
			let mut encoder = lzma_rust2::XzWriter::new(out, options)?;
			io::copy(input, &mut encoder)?;
			encoder.finish()?;
		},
		Format::Zstd => {
			let mut encoder = ::zstd::stream::write::Encoder::new(out, job.level)?;
			encoder.include_checksum(true)?;
			if let Some(window) = job.window {
				encoder.long_distance_matching(true)?;
				encoder.window_log(window)?;
			}
			io::copy(input, &mut encoder)?;
			encoder.finish()?;
		},
	}
	Ok(())
}

/// Whether what begins with `start` is in the format.
fn check_magic(job: &Job, start: &[u8]) -> io::Result<()> {
	// A zstd file may start with a frame to skip.
	let skipped = job.format == Format::Zstd && matches!(start, [0x50..=0x5f, 0x2a, 0x4d, 0x18]);
	if start == job.format.magic() || skipped {
		return Ok(());
	}
	Err(io::Error::other(if start.is_empty() {
		"unexpected end of file".to_owned()
	} else {
		format!("not in {} format", job.format.name())
	}))
}

fn decompress(job: &Job, input: &mut dyn Read, out: &mut dyn Write) -> io::Result<()> {
	let magic = job.format.magic();
	let mut start = Vec::new();
	(&mut *input).take(magic.len() as u64).read_to_end(&mut start)?;
	let whole = io::Cursor::new(start.clone()).chain(input);
	if start != magic {
		if job.stdout && job.force {
			// `zcat -f`: what is not compressed passes as it is.
			io::copy(&mut { whole }, out)?;
			return Ok(());
		}
		check_magic(job, &start)?;
	}
	let whole = BufReader::with_capacity(64 * 1024, whole);
	let mut decoder: Box<dyn Read + '_> = match job.format {
		Format::Gzip => Box::new(flate2::bufread::MultiGzDecoder::new(whole)),
		Format::Bzip2 => Box::new(::bzip2::bufread::MultiBzDecoder::new(whole)),
		Format::Xz => Box::new(lzma_rust2::XzReader::new(whole, true)),
		Format::Zstd => {
			let mut decoder = ::zstd::stream::read::Decoder::with_buffer(whole)?;
			if let Some(window) = job.window {
				decoder.window_log_max(window)?;
			}
			Box::new(decoder)
		},
	};
	let mut buffer = vec![0; 64 * 1024];
	loop {
		match decoder.read(&mut buffer) {
			Ok(0) => return Ok(()),
			Ok(n) => out.write_all(&buffer[..n])?,
			Err(error) if error.kind() == io::ErrorKind::Interrupted => {},
			Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
				return Err(io::Error::other("unexpected end of file"));
			},
			Err(error) => return Err(error),
		}
	}
}

struct Counted {
	inner: Box<dyn Read>,
	count: u64,
}

impl Read for Counted {
	fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
		let n = self.inner.read(buf)?;
		self.count += n as u64;
		Ok(n)
	}
}

struct Tally<'a> {
	inner: &'a mut dyn Write,
	count: &'a mut u64,
}

impl Write for Tally<'_> {
	fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
		let n = self.inner.write(buf)?;
		*self.count += n as u64;
		Ok(n)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.inner.flush()
	}
}
