//! FIFOs on Windows as engine files ([`pi_vfs::fifo`]).

use std::{
	io,
	path::PathBuf,
	sync::Arc,
	task::{Context, Poll, Waker, ready},
	thread,
};

use parking_lot::Mutex;
use pi_vfs::fifo::{Ends, Writers};
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::Foundation::{ERROR_INVALID_HANDLE, ERROR_OPERATION_ABORTED};

use super::pump::{Wakers, os::OsPipe};
use crate::bash::{File, FileKind, FsPending, OpenFlags, OsHandle};

/// An open in flight, on a thread of its own: it waits for the other end.
pub struct Opening {
	slot:   Arc<Mutex<Slot>>,
	cancel: CancellationToken,
}

#[derive(Default)]
struct Slot {
	result: Option<io::Result<Ends>>,
	waker:  Option<Waker>,
}

/// Opens the FIFO at `path`, after `error` of opening it as a file, which is
/// the result when it is none.
pub fn open(path: PathBuf, flags: OpenFlags, error: io::Error) -> Opening {
	let opening = Opening { slot: Arc::default(), cancel: CancellationToken::new() };
	let (slot, cancel) = (Arc::clone(&opening.slot), opening.cancel.clone());
	let spawned = thread::Builder::new()
		.name("obash-fifo".into())
		.stack_size(128 << 10)
		.spawn(move || {
			let (read, write) = (flags.contains(OpenFlags::READ), flags.contains(OpenFlags::WRITE));
			let opened = pi_vfs::fifo::open(&path, read, write, true, &cancel);
			let mut slot = slot.lock();
			slot.result = Some(opened.and_then(|ends| ends.ok_or(error)));
			let waker = slot.waker.take();
			drop(slot);
			if let Some(waker) = waker {
				waker.wake();
			}
		});
	if let Err(error) = spawned {
		opening.slot.lock().result = Some(Err(error));
	}
	opening
}

impl FsPending<Box<dyn File>> for Opening {
	fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Box<dyn File>>> {
		let mut slot = self.slot.lock();
		let Some(result) = slot.result.take() else {
			slot.waker = Some(cx.waker().clone());
			return Poll::Pending;
		};
		let end = |file: Option<std::fs::File>| file.map(End::new).transpose();
		Poll::Ready(result.and_then(|ends| {
			Ok(Box::new(Fifo {
				read:    end(ends.read)?.zip(ends.writers),
				write:   end(ends.write)?,
				writing: None,
			}) as Box<dyn File>)
		}))
	}

	/// The other end may have seen this one come.
	fn reissuable(&self) -> bool {
		false
	}
}

impl Drop for Opening {
	fn drop(&mut self) {
		self.cancel.cancel();
	}
}

/// One end, shared by the duplicates of its descriptor, each of which may
/// have a task waiting on it.
#[derive(Clone)]
struct End {
	pipe:   Arc<Mutex<OsPipe>>,
	wakers: Arc<Wakers>,
}

impl End {
	fn new(file: std::fs::File) -> io::Result<Self> {
		let pipe = OsPipe::server(file.into())?;
		Ok(Self { pipe: Arc::new(Mutex::new(pipe)), wakers: Arc::default() })
	}

	/// Polls the pipe for the task of `cx` and all that wait already.
	fn poll<T>(
		&self,
		cx: &Context<'_>,
		poll: impl FnOnce(&mut OsPipe, &Context<'_>) -> Poll<T>,
	) -> Poll<T> {
		let mut pipe = self.pipe.lock();
		self.wakers.add(cx.waker());
		let waker = Waker::from(Arc::clone(&self.wakers));
		let polled = poll(&mut pipe, &Context::from_waker(&waker));
		drop(pipe);
		if polled.is_ready() {
			// The others' turn: what this one waited for is theirs no more.
			waker.wake();
		}
		polled
	}
}

/// An open FIFO. It gives out no handle, being for asynchronous I/O: what an
/// external program reads or writes is pumped.
struct Fifo {
	read:    Option<(End, Arc<Writers>)>,
	write:   Option<End>,
	/// Bytes given to the pipe by a write still waiting for them to be in it:
	/// closing the pipe would lose them.
	writing: Option<usize>,
}

/// What reading a descriptor open for writing gives, and the reverse.
fn wrong_direction<T>() -> Poll<io::Result<T>> {
	Poll::Ready(Err(io::Error::from_raw_os_error(ERROR_INVALID_HANDLE.cast_signed())))
}

impl File for Fifo {
	fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
		let Some((end, writers)) = &self.read else {
			return wrong_direction();
		};
		end.poll(cx, |pipe, cx| {
			let aborted = ERROR_OPERATION_ABORTED.cast_signed();
			let mut polled = pipe.poll_read(cx, buf);
			// Called back below, before a new writer came.
			if matches!(&polled, Poll::Ready(Err(e)) if e.raw_os_error() == Some(aborted)) {
				polled = pipe.poll_read(cx, buf);
			}
			if polled.is_ready() || !writers.is_none_left(cx.waker()) {
				return polled;
			}
			// What the last writer left came before it was gone.
			match ready!(pipe.poll_available(cx)) {
				Ok(1..) => pipe.poll_read(cx, buf),
				end => Poll::Ready(end),
			}
		})
	}

	fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		let Some(end) = &self.write else {
			return wrong_direction();
		};
		let len = match self.writing {
			Some(len) => len,
			None => ready!(end.poll(cx, |pipe, cx| pipe.poll_write(cx, buf)))?,
		};
		self.writing = Some(len);
		let flushed = ready!(end.poll(cx, |pipe, cx| pipe.poll_flush(cx)));
		self.writing = None;
		Poll::Ready(flushed.map(|()| len))
	}

	fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn seek(&mut self, _pos: io::SeekFrom) -> io::Result<u64> {
		Err(io::ErrorKind::NotSeekable.into())
	}

	fn kind(&self) -> FileKind {
		FileKind::Pipe
	}

	fn os_handle(&self) -> Option<OsHandle> {
		None
	}

	fn dup(&self) -> io::Result<Box<dyn File>> {
		Ok(Box::new(Self { read: self.read.clone(), write: self.write.clone(), writing: None }))
	}
}
