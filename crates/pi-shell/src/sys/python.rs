//! `python` and `python3` on Windows, found when a command asks for them.
//!
//! A python.org install has `python` and `py` but no `python3`, which agents
//! write; and the App Installer puts aliases of both names on `PATH` that run
//! no Python but say to get one from the Microsoft Store (status 9009).

/// The other names a search for `name` goes on with, in order.
pub const fn stand_ins(name: &[u8]) -> &'static [&'static str] {
	match name {
		b"python3" => &["python", "py"],
		b"python" => &["python3", "py"],
		_ => &[],
	}
}

/// Whether the file at `path` is one of the App Installer's aliases.
pub fn is_alias(path: &[u8]) -> bool {
	bstr::ByteSlice::contains_str(path.to_ascii_lowercase().as_slice(), "windowsapps")
		&& std::str::from_utf8(path).is_ok_and(|path| is_store_alias(path.as_ref()))
}

/// Whether `program` is an App Installer alias (`python.exe` in
/// `WindowsApps`) that only sends to the Microsoft Store: an app execution
/// link to its `PythonRedirector`.
fn is_store_alias(program: &std::path::Path) -> bool {
	use std::os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _};

	use windows_sys::Win32::{
		Storage::FileSystem::{
			FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
		},
		System::{IO::DeviceIoControl, Ioctl::FSCTL_GET_REPARSE_POINT},
	};
	const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001b;

	let Ok(file) = std::fs::OpenOptions::new()
		.access_mode(FILE_READ_ATTRIBUTES)
		.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
		.open(program)
	else {
		return false;
	};
	let mut data = vec![0_u8; 16 * 1024];
	let mut len = 0_u32;
	// SAFETY: `data` is writable for its length; `len` receives the count.
	let ok = unsafe {
		DeviceIoControl(
			file.as_raw_handle(),
			FSCTL_GET_REPARSE_POINT,
			std::ptr::null(),
			0,
			data.as_mut_ptr().cast(),
			data.len() as u32,
			&raw mut len,
			std::ptr::null_mut(),
		)
	} != 0;
	if !ok
		|| len < 8
		|| u32::from_le_bytes([data[0], data[1], data[2], data[3]]) != IO_REPARSE_TAG_APPEXECLINK
	{
		return false;
	}
	let wide: Vec<u16> = data[8..len as usize]
		.as_chunks::<2>()
		.0
		.iter()
		.map(|pair| u16::from_le_bytes(*pair))
		.collect();
	String::from_utf16_lossy(&wide).contains("PythonRedirector")
}
