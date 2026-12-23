//! Pipe reads another thread can end, on Windows.
//!
//! Windows has no readiness to wait for on a pipe: a read blocks its thread
//! until data arrives, however long ago its command was cancelled.
//! [`BlockedReads::end`] makes such a read return.

use std::{
	io,
	os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle, OwnedHandle, RawHandle},
	sync::Arc,
	time::Duration,
};

use parking_lot::Mutex;
use windows_sys::Win32::{
	Foundation::ERROR_OPERATION_ABORTED,
	System::{IO::CancelSynchronousIo, Threading::GetCurrentThread},
};

use crate::openfile::{OpenFile, is_pipe};

/// The pipe reads in progress for one command; clones share them.
#[derive(Clone, Default)]
pub(crate) struct BlockedReads(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
	ended:   bool,
	/// The threads inside a read.
	threads: Vec<Arc<OwnedHandle>>,
}

impl BlockedReads {
	/// Reads `file`. When it is a native pipe, the read fails with
	/// [`pi_vfs::cancelled`] once [`BlockedReads::end`] is called.
	pub fn read(&self, file: &mut OpenFile, buf: &mut [u8]) -> io::Result<usize> {
		if !matches!(file, OpenFile::File(native) if is_pipe(native)) {
			return io::Read::read(file, buf);
		}
		let thread = Arc::new(current_thread()?);
		{
			let mut state = self.0.lock();
			if state.ended {
				return Err(pi_vfs::cancelled());
			}
			state.threads.push(Arc::clone(&thread));
		}
		let result = io::Read::read(file, buf);
		self.0.lock().threads.retain(|other| !Arc::ptr_eq(other, &thread));
		match result {
			Err(error) if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) => {
				Err(pi_vfs::cancelled())
			},
			result => result,
		}
	}

	/// Ends the reads in progress and refuses later ones.
	///
	/// A thread is listed from just before its read to just after it, and
	/// there is nothing to cancel at either edge, so this asks again until
	/// none is left: as a rule once. A driver that cannot cancel its reads
	/// is given up on after about a second.
	pub fn end(&self) {
		for _ in 0..1000 {
			{
				let mut state = self.0.lock();
				state.ended = true;
				if state.threads.is_empty() {
					return;
				}
				for thread in &state.threads {
					// SAFETY: a live thread handle. The thread does no other I/O
					// while it is listed, and leaves the list under this lock.
					unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
				}
			}
			std::thread::sleep(Duration::from_millis(1));
		}
	}
}

/// A handle to the calling thread that other threads can use.
fn current_thread() -> io::Result<OwnedHandle> {
	// SAFETY: the pseudo handle is valid on the calling thread, the only one
	// the borrow is used on; duplicating it gives a real handle.
	let thread = unsafe { BorrowedHandle::borrow_raw(GetCurrentThread() as RawHandle) };
	thread.as_handle().try_clone_to_owned()
}

/// [`BlockedReads::end`] when dropped.
pub(crate) struct EndOnDrop(pub BlockedReads);

impl Drop for EndOnDrop {
	fn drop(&mut self) {
		self.0.end();
	}
}
