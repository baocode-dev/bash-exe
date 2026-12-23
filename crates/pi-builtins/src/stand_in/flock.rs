//! `flock`: a lock on a file, held while a command runs or, by descriptor
//! number, until the shell closes it.
//!
//! On Windows it keeps out the other shells of this program only (not WSL's
//! or MSYS2's `flock`), and the lock is the shell's: a program it started
//! does not go on holding it.

use std::{
	fs::File,
	io,
	time::{Duration, Instant},
};

use super::{Args, Fail, Run, Takes};
use crate::{
	host::{Host, ShellCommand},
	openfile::Fd,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
	Shared,
	Exclusive,
}

const USAGE: i32 = 64;
const BAD_DESCRIPTOR: i32 = 65;
const CANNOT_OPEN: i32 = 66;

/// The longest wait between two tries for a lock another holds.
const LONGEST_WAIT: Duration = Duration::from_millis(15);

pub(super) fn run(host: &mut Host, argv: &[String]) -> Run {
	let usage = |fail: Fail| Fail { code: USAGE, ..fail };
	// The options end at the file: what follows is the command's.
	let mut own = 0;
	while let Some(arg) = argv.get(own).filter(|arg| arg.len() > 1 && arg.starts_with('-')) {
		own += 1;
		if arg == "--" {
			break;
		}
		let long_value = ["--timeout", "--wait", "--conflict-exit-code"].contains(&arg.as_str());
		if long_value || (!arg.starts_with("--") && arg.ends_with(['w', 'E'])) {
			own += 1;
		}
	}
	let (options, rest) = argv.split_at(own.min(argv.len()));
	let args = Args::parse(options, "sxeunoFw:E:", &[
		("shared", Takes::Nothing, 's'),
		("exclusive", Takes::Nothing, 'x'),
		("unlock", Takes::Nothing, 'u'),
		("nonblock", Takes::Nothing, 'n'),
		("nb", Takes::Nothing, 'n'),
		("timeout", Takes::Value, 'w'),
		("wait", Takes::Value, 'w'),
		("conflict-exit-code", Takes::Value, 'E'),
		// No program started holds the lock, so there is nothing to close.
		("close", Takes::Nothing, 'o'),
		("no-fork", Takes::Nothing, 'F'),
	])
	.map_err(usage)?;
	let conflict = args.number::<u8>('E').map_err(usage)?.map_or(1, i32::from);
	let timeout = args
		.number::<f64>('w')
		.map_err(usage)?
		.map(|seconds| Duration::try_from_secs_f64(seconds).map_err(|_| Fail::new("invalid timeout value")))
		.transpose()
		.map_err(usage)?;
	let deadline = if args.has('n') { Some(Duration::ZERO) } else { timeout }.map(|wait| Instant::now() + wait);
	let mode = args.options.iter().rev().find_map(|(letter, _)| match letter {
		's' => Some(Some(Mode::Shared)),
		'x' | 'e' => Some(Some(Mode::Exclusive)),
		'u' => Some(None),
		_ => None,
	});
	let mode = mode.unwrap_or(Some(Mode::Exclusive));

	let Some((name, command)) = rest.split_first() else {
		return Err(usage(Fail::new("requires a file descriptor, file or directory")));
	};
	if command.is_empty() {
		let number: i32 = name
			.parse()
			.map_err(|_| usage(Fail::new(format!("bad file descriptor: '{name}'"))))?;
		let Some(file) = host.descriptor(number) else {
			return Err(Fail { message: format!("{name}: Bad file descriptor"), code: BAD_DESCRIPTOR });
		};
		return Ok(if lock(host, &file, name, mode, deadline)? { 0 } else { conflict });
	}

	let command = match command {
		[option, line] if option == "-c" || option == "--command" => ShellCommand::line(line),
		[option, ..] if option == "-c" || option == "--command" => {
			return Err(usage(Fail::new(format!("{option} requires exactly one command argument"))));
		},
		argv => ShellCommand::new(argv.iter().map(Into::into).collect()),
	};
	let file = open(host, name)?;
	if !lock(host, &file, name, mode, deadline)? {
		return Ok(conflict);
	}
	let command = match host.stdin.file().to_fd() {
		Ok(stdin) => command.stdin(stdin),
		Err(_) => command,
	};
	let status = host.run_command(command).map_err(|error| Fail {
		code: if error.kind() == io::ErrorKind::NotFound { 127 } else { 126 },
		..Fail::file(&rest[1], &error)
	})?;
	Ok(status.code())
}

/// The lock file `name`, made when there is none.
fn open(host: &Host, name: &str) -> Result<File, Fail> {
	let path = host.resolve(name);
	let mut options = pi_vfs::OpenOptions::new();
	options.read(true).write(true).create(true);
	let opened = host.fs().open_with(&path, &options).or_else(|error| {
		// One that may only be read locks as well.
		if error.kind() == io::ErrorKind::PermissionDenied { host.fs().open(&path) } else { Err(error) }
	});
	let opened = opened.and_then(|file| match Fd::from(file) {
		Fd::File(file) => Ok(file),
		_ => Err(io::ErrorKind::Unsupported.into()),
	});
	opened.map_err(|error| Fail { code: CANNOT_OPEN, ..Fail::file(name, &error) })
}

/// Gives the open file `mode` (none: unlocks it), waiting until `deadline`;
/// false when another still holds it then.
fn lock(
	host: &Host,
	file: &File,
	name: &str,
	mode: Option<Mode>,
	deadline: Option<Instant>,
) -> Result<bool, Fail> {
	let failed = |error: io::Error| Fail::file(name, &error);
	let Some(mode) = mode else {
		sys::unlock(file).map_err(failed)?;
		return Ok(true);
	};
	let mut wait = Duration::from_millis(1);
	loop {
		if sys::try_lock(file, mode).map_err(failed)? {
			return Ok(true);
		}
		if host.is_cancelled() {
			return Err(io::Error::from(io::ErrorKind::Interrupted).into());
		}
		let left = deadline.map(|end| end.saturating_duration_since(Instant::now()));
		if left == Some(Duration::ZERO) {
			return Ok(false);
		}
		std::thread::sleep(left.map_or(wait, |left| wait.min(left)));
		wait = (wait * 2).min(LONGEST_WAIT);
	}
}

#[cfg(unix)]
mod sys {
	use std::{fs::File, io};

	use rustix::fs::{FlockOperation, flock};

	use super::Mode;

	pub(super) fn try_lock(file: &File, mode: Mode) -> io::Result<bool> {
		let operation = match mode {
			Mode::Shared => FlockOperation::NonBlockingLockShared,
			Mode::Exclusive => FlockOperation::NonBlockingLockExclusive,
		};
		match flock(file, operation) {
			Ok(()) => Ok(true),
			Err(rustix::io::Errno::WOULDBLOCK) => Ok(false),
			Err(error) => Err(error.into()),
		}
	}

	pub(super) fn unlock(file: &File) -> io::Result<()> {
		Ok(flock(file, FlockOperation::Unlock)?)
	}
}

#[cfg(windows)]
mod sys {
	//! `LockFileEx` locks belong to the open file, as `flock(2)`'s do, and end
	//! with it or with the process. Three differences are made up for:
	//!
	//! - They keep others from reading and writing the bytes locked, so the
	//!   byte is one far past the end of any file.
	//! - An open file that holds a lock is refused another. Which it holds is
	//!   told by a second byte per mode, only ever locked shared: unlocking it
	//!   works for the open file that locked it alone.
	//! - Every shell of this program must use the same bytes: never change them.

	use std::{fs::File, io, os::windows::io::AsRawHandle as _, sync::Mutex};

	use windows_sys::Win32::{
		Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, ERROR_NOT_LOCKED},
		Storage::FileSystem::{LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx},
		System::IO::OVERLAPPED,
	};

	use super::Mode;

	/// The byte that is the lock.
	const LOCK: u64 = 0x7fff_ffff_0000_0000;

	/// Held for a look at the marks and what follows from it: two subshells
	/// may share an open file.
	static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

	const fn mark(mode: Mode) -> u64 {
		match mode {
			Mode::Shared => LOCK + 1,
			Mode::Exclusive => LOCK + 2,
		}
	}

	pub(super) fn try_lock(file: &File, mode: Mode) -> io::Result<bool> {
		let _one = ONE_AT_A_TIME.lock();
		if release(file, mark(mode))? {
			return take(file, mark(mode), Mode::Shared);
		}
		// The other mode is given up first, as flock(2) does.
		unlock_all(file)?;
		if !take(file, LOCK, mode)? {
			return Ok(false);
		}
		take(file, mark(mode), Mode::Shared)
	}

	pub(super) fn unlock(file: &File) -> io::Result<()> {
		let _one = ONE_AT_A_TIME.lock();
		unlock_all(file)
	}

	fn unlock_all(file: &File) -> io::Result<()> {
		for byte in [LOCK, mark(Mode::Shared), mark(Mode::Exclusive)] {
			release(file, byte)?;
		}
		Ok(())
	}

	const fn at(byte: u64) -> OVERLAPPED {
		// SAFETY: plain data, for which all zeros is a value.
		let mut place: OVERLAPPED = unsafe { std::mem::zeroed() };
		place.Anonymous.Anonymous.Offset = byte as u32;
		place.Anonymous.Anonymous.OffsetHigh = (byte >> 32) as u32;
		place
	}

	/// Locks `byte`; false when another has it.
	fn take(file: &File, byte: u64, mode: Mode) -> io::Result<bool> {
		let exclusive = if mode == Mode::Exclusive { LOCKFILE_EXCLUSIVE_LOCK } else { 0 };
		// SAFETY: `file` keeps its handle open for the call, which does not
		// wait and so is done with `place` when it returns.
		let taken = unsafe {
			LockFileEx(file.as_raw_handle(), exclusive | LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &mut at(byte))
		};
		answer(taken, &[ERROR_LOCK_VIOLATION, ERROR_IO_PENDING])
	}

	/// Unlocks `byte`; false when this open file has not locked it.
	fn release(file: &File, byte: u64) -> io::Result<bool> {
		// SAFETY: as in [`take`].
		let released = unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut at(byte)) };
		answer(released, &[ERROR_NOT_LOCKED])
	}

	fn answer(ok: i32, no: &[u32]) -> io::Result<bool> {
		if ok != 0 {
			return Ok(true);
		}
		let error = io::Error::last_os_error();
		let code = error.raw_os_error().unwrap_or_default().cast_unsigned();
		if no.contains(&code) { Ok(false) } else { Err(error) }
	}
}
