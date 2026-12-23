//! `kill` for a process this shell did not start, on Windows.

use std::{
	io,
	os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle},
};

use windows_sys::Win32::{
	Foundation::{ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
	System::Threading::{
		OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
	},
};

use crate::bash::{Platform, Signal};

/// Ends process `pid` for a signal whose default is to end it, with the exit
/// code a shell shows for it; `None` only asks whether `pid` runs.
///
/// Windows delivers no signals to another program: one that would handle
/// `TERM` is ended without being asked, as by `taskkill /F`.
///
/// # Errors
/// "No such process", `PermissionDenied`, or `Unsupported` for a signal that
/// would not end the process and for a process group.
pub fn signal_process(pid: i32, signal: Option<Signal>) -> io::Result<()> {
	let no_such = || io::Error::new(io::ErrorKind::NotFound, "No such process");
	let pid = u32::try_from(pid).map_err(|_| io::ErrorKind::Unsupported)?;
	let ends = match signal {
		None => false,
		Some(
			Signal::Hup | Signal::Int | Signal::Quit | Signal::Abrt | Signal::Kill | Signal::Term,
		) => true,
		Some(_) => return Err(io::ErrorKind::Unsupported.into()),
	};
	let access = PROCESS_SYNCHRONIZE | if ends { PROCESS_TERMINATE } else { 0 };
	// SAFETY: no pointers; the result is checked.
	let handle = unsafe { OpenProcess(access, 0, pid) };
	if handle.is_null() {
		let error = io::Error::last_os_error();
		return Err(match error.raw_os_error() {
			Some(code) if code == ERROR_INVALID_PARAMETER as i32 => no_such(),
			// It runs, whoever's it is.
			_ if !ends && error.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
			_ => error,
		});
	}
	// SAFETY: a new handle this call owns.
	let process = unsafe { OwnedHandle::from_raw_handle(handle) };
	// An ended process stays as long as someone holds a handle to it.
	// SAFETY: a live process handle with SYNCHRONIZE access.
	if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } == WAIT_OBJECT_0 {
		return Err(no_such());
	}
	let Some(signal) = signal else { return Ok(()) };
	let code = 128 + u32::from(signal.number(Platform::Windows));
	// SAFETY: a live process handle with TERMINATE access.
	if unsafe { TerminateProcess(process.as_raw_handle(), code) } == 0 {
		return Err(io::Error::last_os_error());
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_program_of_someone_else_is_found_and_ended() {
		let mut ping = std::process::Command::new("ping")
			.args(["-n", "30", "127.0.0.1"])
			.stdout(std::process::Stdio::null())
			.spawn()
			.unwrap();
		let pid = ping.id() as i32;
		signal_process(pid, None).unwrap();
		signal_process(pid, Some(Signal::Term)).unwrap();
		assert_eq!(ping.wait().unwrap().code(), Some(143));
		// `ping` still holds the ended process.
		let error = signal_process(pid, None).unwrap_err();
		assert_eq!(error.to_string(), "No such process");
		assert_eq!(signal_process(4, None).ok(), Some(()), "the system's own runs");
		assert!(signal_process(4, Some(Signal::Kill)).is_err());
	}
}
