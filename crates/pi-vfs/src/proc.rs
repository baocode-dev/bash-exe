//! The part of `/proc` scripts read for facts about the machine and the
//! shell, on Windows, made up when it is opened.
//!
//! [`crate::posix::alias`] spells these paths `//./proc/…`, in the namespace of
//! Windows' devices, where no file can be. `/proc/self` is this process.

use std::{
	env,
	fmt::Write as _,
	fs, io,
	io::{Seek, Write as _},
	os::windows::fs::OpenOptionsExt,
	path::{Path, PathBuf},
	process,
	sync::atomic::{AtomicU32, Ordering},
	time::{Duration, SystemTime},
};

use windows_sys::{
	Wdk::System::SystemServices::RtlGetVersion,
	Win32::{
		Foundation::FILETIME,
		Storage::FileSystem::{FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE},
		System::{
			Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW},
			SystemInformation::{
				GetLogicalProcessorInformation, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX,
				OSVERSIONINFOW, RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION,
			},
			Threading::GetSystemTimes,
		},
	},
};

use crate::{
	DirEntry, FileKind, FileType, Metadata, Permissions, ReadDir, error::permission_denied,
	is_a_directory, not_a_directory,
};

const SELF: &str = "/self";

enum Node {
	Dir(&'static [&'static str]),
	File(fn() -> io::Result<Vec<u8>>),
	/// The link to this program.
	Exe,
}

/// What `name`, a path below `/proc` (empty for itself), is.
fn named(name: &str) -> Option<Node> {
	Some(match name.trim_end_matches('/') {
		"" => Node::Dir(&["cpuinfo", "meminfo", "self", "uptime", "version"]),
		"/cpuinfo" => Node::File(cpuinfo),
		"/meminfo" => Node::File(meminfo),
		"/uptime" => Node::File(uptime),
		"/version" => Node::File(version),
		SELF => Node::Dir(&["cmdline", "environ", "exe"]),
		"/self/cmdline" => Node::File(|| Ok(strings(env::args_os()))),
		"/self/environ" => Node::File(|| {
			Ok(strings(env::vars_os().map(|(mut name, value)| {
				name.push("=");
				name.push(value);
				name
			})))
		}),
		"/self/exe" => Node::Exe,
		_ => return None,
	})
}

/// The host's spelling of `path` when it is one of these.
pub(crate) fn alias(path: &[u8]) -> Option<Vec<u8>> {
	let name = str::from_utf8(path.strip_prefix(b"/proc")?).ok()?;
	named(name).map(|_| [b"//.", path].concat())
}

/// What `path`, a host's spelling, is, if it is one of these.
fn node(path: &Path) -> Option<Node> {
	let bytes = path.as_os_str().as_encoded_bytes();
	if !matches!(bytes, [b'/' | b'\\', b'/' | b'\\', b'.', ..]) {
		return None;
	}
	named(path.to_str()?.replace('\\', "/").strip_prefix("//./proc")?)
}

pub fn is_one(path: &Path) -> bool {
	node(path).is_some()
}

/// Opens `path`; `None` when it is none of these.
pub fn open(path: &Path, writing: bool) -> Option<io::Result<fs::File>> {
	Some(match node(path)? {
		Node::Dir(_) => Err(is_a_directory()),
		_ if writing => Err(permission_denied()),
		Node::File(contents) => contents().and_then(|contents| hold(&contents)),
		Node::Exe => env::current_exe().and_then(fs::File::open),
	})
}

/// A file that has `contents` and is gone once it is closed.
fn hold(contents: &[u8]) -> io::Result<fs::File> {
	static SEQ: AtomicU32 = AtomicU32::new(0);
	let seq = SEQ.fetch_add(1, Ordering::Relaxed);
	let mut file = fs::OpenOptions::new()
		.read(true)
		.write(true)
		.create_new(true)
		.attributes(FILE_ATTRIBUTE_TEMPORARY)
		.custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
		.open(env::temp_dir().join(format!("bash-proc-{}-{seq}", process::id())))?;
	file.write_all(contents)?;
	file.rewind()?;
	Ok(file)
}

pub(crate) fn metadata(path: &Path, follow: bool) -> Option<io::Result<Metadata>> {
	let (kind, mode) = match node(path)? {
		Node::Dir(_) => (FileKind::Dir, 0o555),
		Node::File(_) => (FileKind::File, 0o444),
		Node::Exe if follow => {
			return Some(env::current_exe().and_then(|exe| crate::native::metadata(&exe)));
		},
		Node::Exe => (FileKind::Symlink, 0o777),
	};
	// SAFETY: takes nothing.
	let up = Duration::from_millis(unsafe { GetTickCount64() });
	let started = SystemTime::now() - up;
	Some(Ok(Metadata::new(FileType::from_kind(kind), 0, Permissions::from_mode(mode))
		.with_modified(started)))
}

pub(crate) fn read_dir(path: &Path) -> Option<io::Result<ReadDir>> {
	let Node::Dir(names) = node(path)? else {
		return Some(Err(not_a_directory()));
	};
	let dir = path.to_path_buf();
	Some(Ok(ReadDir::from_entries(names.iter().map(move |name| {
		let path = dir.join(name);
		let metadata = metadata(&path, false).ok_or(io::ErrorKind::NotFound)??;
		Ok(DirEntry::new(path, name.into(), None).with_metadata(metadata))
	}))))
}

/// The target of the link `path`; `None` when it is none of these.
pub fn read_link(path: &Path) -> Option<io::Result<PathBuf>> {
	Some(match node(path)? {
		Node::Exe => env::current_exe().map(|exe| exe.to_string_lossy().replace('\\', "/").into()),
		_ => Err(crate::invalid_argument()),
	})
}

fn strings(strings: impl Iterator<Item = std::ffi::OsString>) -> Vec<u8> {
	let mut out = Vec::new();
	for string in strings {
		out.extend_from_slice(string.as_encoded_bytes());
		out.push(0);
	}
	out
}

/// As `uname -s` and `-r` name the system.
fn version() -> io::Result<Vec<u8>> {
	let mut version = OSVERSIONINFOW {
		dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
		..OSVERSIONINFOW::default()
	};
	// SAFETY: `version` says its size. It always succeeds.
	unsafe { RtlGetVersion(&raw mut version) };
	let (major, minor) = (version.dwMajorVersion, version.dwMinorVersion);
	let build = version.dwBuildNumber;
	Ok(format!(
		"MINGW64_NT-{major}.{minor}-{build} version {major}.{minor} (BaoCode Bash {})\n",
		env!("CARGO_PKG_VERSION")
	)
	.into_bytes())
}

/// Seconds since the start, and those all processors together were idle.
fn uptime() -> io::Result<Vec<u8>> {
	let mut idle = FILETIME::default();
	// SAFETY: `idle` is writable; the other times are not asked for.
	if unsafe { GetSystemTimes(&raw mut idle, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
		return Err(io::Error::last_os_error());
	}
	let idle = (u64::from(idle.dwHighDateTime) << 32 | u64::from(idle.dwLowDateTime)) / 100_000;
	// SAFETY: takes nothing.
	let up = unsafe { GetTickCount64() } / 10;
	Ok(format!("{}.{:02} {}.{:02}\n", up / 100, up % 100, idle / 100, idle % 100).into_bytes())
}

/// Memory as `free` counts it: swap is what may be committed beyond the
/// machine's own.
fn meminfo() -> io::Result<Vec<u8>> {
	let mut memory =
		MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..MEMORYSTATUSEX::default() };
	// SAFETY: `memory` says its size.
	if unsafe { GlobalMemoryStatusEx(&raw mut memory) } == 0 {
		return Err(io::Error::last_os_error());
	}
	let mut out = String::new();
	for (name, bytes) in [
		("MemTotal", memory.ullTotalPhys),
		("MemFree", memory.ullAvailPhys),
		("MemAvailable", memory.ullAvailPhys),
		("Buffers", 0),
		("Cached", 0),
		("SwapTotal", memory.ullTotalPageFile.saturating_sub(memory.ullTotalPhys)),
		("SwapFree", memory.ullAvailPageFile.saturating_sub(memory.ullAvailPhys)),
	] {
		let _ = writeln!(out, "{:<16}{:>8} kB", format!("{name}:"), bytes >> 10);
	}
	Ok(out.into_bytes())
}

/// The core each processor belongs to, of the group this process runs in.
fn cores() -> io::Result<Vec<usize>> {
	let mut len = 0;
	// SAFETY: asks for the size only.
	unsafe { GetLogicalProcessorInformation(std::ptr::null_mut(), &raw mut len) };
	let count = len as usize / size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
	let mut items = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); count];
	// SAFETY: `items` has the size `len` says.
	if unsafe { GetLogicalProcessorInformation(items.as_mut_ptr(), &raw mut len) } == 0 {
		return Err(io::Error::last_os_error());
	}
	let mut cores = [None; usize::BITS as usize];
	let of_cores = items
		.iter()
		.filter(|item| item.Relationship == RelationProcessorCore);
	for (core, item) in of_cores.enumerate() {
		for (cpu, slot) in cores.iter_mut().enumerate() {
			if item.ProcessorMask >> cpu & 1 != 0 {
				*slot = Some(core);
			}
		}
	}
	Ok(cores.into_iter().flatten().collect())
}

/// The nominal clock, in MHz.
fn clock() -> Option<u32> {
	let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
	let key = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
	let (mut value, mut len) = (0_u32, size_of::<u32>() as u32);
	// SAFETY: the names end in NUL; `value` has the size `len` says.
	let status = unsafe {
		RegGetValueW(
			HKEY_LOCAL_MACHINE,
			key.as_ptr(),
			wide("~MHz").as_ptr(),
			RRF_RT_REG_DWORD,
			std::ptr::null_mut(),
			(&raw mut value).cast(),
			&raw mut len,
		)
	};
	(status == 0).then_some(value)
}

fn cpuinfo() -> io::Result<Vec<u8>> {
	let cores = cores()?;
	let count = cores.iter().max().map_or(0, |last| last + 1);
	let model = model();
	let clock = clock().map_or_else(String::new, |mhz| format!("cpu MHz\t\t: {mhz}.000\n"));
	let mut out = String::new();
	for (cpu, core) in cores.iter().enumerate() {
		let _ = writeln!(
			out,
			"processor\t: {cpu}\n{model}{clock}physical id\t: 0\nsiblings\t: {}\ncore id\t\t: \
			 {core}\ncpu cores\t: {count}\n{}",
			cores.len(),
			flags()
		);
	}
	Ok(out.into_bytes())
}

/// The lines that identify the processor.
#[cfg(target_arch = "x86_64")]
fn model() -> String {
	use std::arch::x86_64::__cpuid;

	let text = |registers: &[u32]| -> String {
		let bytes: Vec<u8> = registers.iter().flat_map(|r| r.to_le_bytes()).collect();
		let text = String::from_utf8_lossy(&bytes);
		text.trim_matches(['\0', ' ']).to_owned()
	};
	let id = __cpuid(0);
	let vendor = text(&[id.ebx, id.edx, id.ecx]);
	let signature = __cpuid(1).eax;
	let mut family = signature >> 8 & 0xf;
	let mut model = signature >> 4 & 0xf;
	if matches!(family, 6 | 15) {
		model |= signature >> 12 & 0xf0;
	}
	if family == 15 {
		family += signature >> 20 & 0xff;
	}
	let name: Vec<u32> = (0x8000_0002..=0x8000_0004)
		.map(__cpuid)
		.flat_map(|part| [part.eax, part.ebx, part.ecx, part.edx])
		.collect();
	format!(
		"vendor_id\t: {vendor}\ncpu family\t: {family}\nmodel\t\t: {model}\nmodel name\t: \
		 {}\nstepping\t: {}\n",
		text(&name),
		signature & 0xf
	)
}

#[cfg(not(target_arch = "x86_64"))]
const fn model() -> String {
	String::new()
}

/// The line of the features scripts choose a build by.
#[cfg(target_arch = "x86_64")]
fn flags() -> String {
	macro_rules! present {
		($($feature:tt => $name:literal,)*) => {
			[$((std::arch::is_x86_feature_detected!($feature), $name),)*]
		};
	}
	// Those every x86-64 processor has, then the rest.
	let mut line = "flags\t\t: fpu tsc cx8 cmov mmx fxsr sse sse2 syscall nx lm".to_owned();
	for (present, name) in present! {
		"sse3" => "pni",
		"pclmulqdq" => "pclmulqdq",
		"ssse3" => "ssse3",
		"fma" => "fma",
		"cmpxchg16b" => "cx16",
		"sse4.1" => "sse4_1",
		"sse4.2" => "sse4_2",
		"movbe" => "movbe",
		"popcnt" => "popcnt",
		"aes" => "aes",
		"xsave" => "xsave",
		"avx" => "avx",
		"f16c" => "f16c",
		"rdrand" => "rdrand",
		"lzcnt" => "abm",
		"sse4a" => "sse4a",
		"bmi1" => "bmi1",
		"avx2" => "avx2",
		"bmi2" => "bmi2",
		"avx512f" => "avx512f",
		"avx512dq" => "avx512dq",
		"rdseed" => "rdseed",
		"adx" => "adx",
		"avx512cd" => "avx512cd",
		"sha" => "sha_ni",
		"avx512bw" => "avx512bw",
		"avx512vl" => "avx512vl",
		"avx512vnni" => "avx512_vnni",
		"vaes" => "vaes",
	} {
		if present {
			line.push(' ');
			line.push_str(name);
		}
	}
	line.push('\n');
	line
}

#[cfg(not(target_arch = "x86_64"))]
const fn flags() -> String {
	String::new()
}
