//! Pipe reads another thread can end, on Windows.
//!
//! Windows has no readiness to wait for on a pipe: a read blocks its thread
//! until data arrives, however long ago its command was cancelled.
//! [`BlockedReads::end`] makes such a read return.

use std::{
	fs::File,
	future::Future as _,
	io::{self, Read as _},
	os::windows::io::{AsHandle as _, AsRawHandle as _, BorrowedHandle, OwnedHandle, RawHandle},
	pin::pin,
	sync::Arc,
	task::{Context, Wake, Waker},
	time::Duration,
};

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
	Foundation::ERROR_OPERATION_ABORTED,
	Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType},
	System::{IO::CancelSynchronousIo, Threading::GetCurrentThread},
};

/// Whether `file` is a pipe, whose reads block until data arrives.
pub fn is_pipe(file: &File) -> bool {
	// SAFETY: the handle is owned by `file`, which outlives the call.
	unsafe { GetFileType(file.as_raw_handle()) == FILE_TYPE_PIPE }
}

/// Reads the pipe `file`; fails with [`crate::cancelled`] once `token` fires.
pub(crate) fn read_until_cancelled(
	file: &File,
	buf: &mut [u8],
	token: &CancellationToken,
) -> io::Result<usize> {
	let reads = BlockedReads::default();
	let waker = Waker::from(Arc::new(EndOnWake(reads.clone())));
	let mut cancelled = pin!(token.cancelled());
	if cancelled
		.as_mut()
		.poll(&mut Context::from_waker(&waker))
		.is_ready()
	{
		return Err(crate::cancelled());
	}
	reads.read(file, buf)
}

/// [`BlockedReads::end`] when woken.
struct EndOnWake(BlockedReads);

impl Wake for EndOnWake {
	fn wake(self: Arc<Self>) {
		self.0.end();
	}
}

/// The pipe reads in progress for one command; clones share them.
#[derive(Clone, Default)]
pub struct BlockedReads(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
	ended:   bool,
	/// The threads inside a read.
	threads: Vec<Arc<OwnedHandle>>,
}

impl BlockedReads {
	/// Reads the pipe `file`; fails with [`crate::cancelled`] once
	/// [`BlockedReads::end`] is called.
	pub fn read(&self, mut file: &File, buf: &mut [u8]) -> io::Result<usize> {
		let thread = Arc::new(current_thread()?);
		{
			let mut state = self.0.lock();
			if state.ended {
				return Err(crate::cancelled());
			}
			state.threads.push(Arc::clone(&thread));
		}
		let result = file.read(buf);
		self
			.0
			.lock()
			.threads
			.retain(|other| !Arc::ptr_eq(other, &thread));
		match result {
			Err(error) if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) => {
				Err(crate::cancelled())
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
pub struct EndOnDrop(pub BlockedReads);

impl Drop for EndOnDrop {
	fn drop(&mut self) {
		self.0.end();
	}
}

#[cfg(test)]
mod tests {
	use std::{io::Write as _, os::windows::io::OwnedHandle, thread, time::Instant};

	use super::*;

	fn pipe() -> (File, io::PipeWriter) {
		let (reader, writer) = io::pipe().unwrap();
		(File::from(OwnedHandle::from(reader)), writer)
	}

	#[test]
	fn the_token_ends_a_read_that_waits() {
		let (reader, _writer) = pipe();
		let token = CancellationToken::new();
		let since = Instant::now();
		thread::scope(|scope| {
			let read = scope.spawn(|| read_until_cancelled(&reader, &mut [0; 8], &token));
			thread::sleep(Duration::from_millis(50));
			assert!(!read.is_finished());
			token.cancel();
			assert!(crate::is_cancelled(&read.join().unwrap().unwrap_err()));
		});
		assert!(since.elapsed() < Duration::from_secs(1));
		assert!(crate::is_cancelled(
			&read_until_cancelled(&reader, &mut [0; 8], &token).unwrap_err()
		));
	}

	/// The token fires anywhere from before the read to inside it.
	#[test]
	fn no_token_is_missed() {
		for spins in 0..2000 {
			let (reader, _writer) = pipe();
			let token = CancellationToken::new();
			thread::scope(|scope| {
				let read = scope.spawn(|| read_until_cancelled(&reader, &mut [0; 8], &token));
				for _ in 0..spins * 10 {
					std::hint::spin_loop();
				}
				token.cancel();
				assert!(crate::is_cancelled(&read.join().unwrap().unwrap_err()));
			});
		}
	}

	#[test]
	fn data_and_the_end_come_through() {
		let (reader, mut writer) = pipe();
		let token = CancellationToken::new();
		writer.write_all(b"hi").unwrap();
		let mut buf = [0; 8];
		assert_eq!(read_until_cancelled(&reader, &mut buf, &token).unwrap(), 2);
		drop(writer);
		assert_eq!(read_until_cancelled(&reader, &mut buf, &token).unwrap_or(0), 0);
		token.cancel();
	}
}
