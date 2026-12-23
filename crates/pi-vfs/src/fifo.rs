//! FIFOs on Windows, which has none in its file system.
//!
//! The file is an empty reparse point with the tag WSL gives its FIFOs
//! ([`create`]): a program that does not know it fails to open it, instead of
//! reading an empty file. The data takes a named pipe, named after the file's
//! identity, so a renamed FIFO stays the same one:
//!
//! - The process opening the FIFO to read creates the pipe and runs a [`Relay`]
//!   thread, which takes any number of writers and passes on what they write
//!   through a second pipe, whose other end is what the open returns. Once
//!   every writer has closed, that pipe ends too. A reader of an asynchronous
//!   end asks [`Writers`] instead, and has the input of later ones.
//! - A writer opens the pipe by its name. Where nothing listens it waits: it
//!   has made an instance of a third pipe before it looked, and a relay that
//!   listens opens one of those ([`Relay::ring`]). So no writer is missed, and
//!   one that is killed leaves nothing behind. It is taken once the relay has
//!   sent it a byte: a relay about to end takes nobody, and the writer goes on
//!   waiting for the next reader.
//!
//! Every write is one message of the first pipe, passed on whole before
//! another writer's. One process reads at a time, the one whose relay has the
//! FIFO's mutex; a second open to read fails.

use std::{
	collections::VecDeque,
	fs::File,
	future::Future as _,
	io,
	os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
	path::Path,
	pin::pin,
	ptr,
	sync::{
		Arc, LazyLock,
		atomic::{AtomicU32, Ordering},
		mpsc,
	},
	task::{Context, Wake, Waker},
	thread,
	time::Duration,
};

use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use windows_sys::Win32::{
	Foundation::{
		CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANT_ACCESS_FILE, ERROR_FILE_NOT_FOUND,
		ERROR_IO_PENDING, ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, GENERIC_READ,
		GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_ABANDONED_0, WAIT_FAILED, WAIT_OBJECT_0,
		WAIT_TIMEOUT,
	},
	Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer},
	Storage::FileSystem::{
		CreateFileW, FILE_FLAG_OVERLAPPED, FILE_WRITE_ATTRIBUTES, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
		ReadFile, WriteFile,
	},
	System::{
		IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
		Pipes::{
			ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_READMODE_MESSAGE,
			PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_TYPE_MESSAGE, PIPE_UNLIMITED_INSTANCES,
		},
		Threading::{
			CreateEventW, CreateMutexW, GetCurrentProcess, INFINITE, OpenProcessToken, ReleaseMutex,
			SetEvent, WaitForMultipleObjects, WaitForSingleObject,
		},
	},
};

use crate::{blocked_read::read_until_cancelled, error::cancelled, native::find_fifo};

/// Pipe buffer size, and the most one read takes.
const BUF: usize = 64 << 10;

/// How long an open to read waits for another reader, which may be closing.
const HANDOVER: Duration = Duration::from_secs(1);

/// The most writers at once: a thread waits for 64 objects at most, and two
/// are the relay's own. Further ones wait to open.
const MAX_WRITERS: usize = 62;

/// Where this process may create named pipes: `\\.\pipe\LOCAL\` inside an
/// `AppContainer`, which may create them nowhere else (any other name fails
/// with access denied, so every spawn would), else `\\.\pipe\`. Not
/// `LOCAL\` everywhere: outside an `AppContainer` it is a plain name with a
/// backslash, and programs that probe the path first, like `cmd`'s
/// `type`, report it not found.
pub static PIPE_PREFIX: LazyLock<&'static str> = LazyLock::new(|| {
	let mut token: HANDLE = ptr::null_mut();
	// SAFETY: the pseudo handle needs no closing; `token` is written on
	// success.
	if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
		return r"\\.\pipe\";
	}
	let mut is_app_container = 0u32;
	let mut len = 0u32;
	// SAFETY: a valid token and a u32 buffer of the size we pass.
	let ok = unsafe {
		GetTokenInformation(
			token,
			TokenIsAppContainer,
			(&raw mut is_app_container).cast(),
			size_of::<u32>() as u32,
			&raw mut len,
		)
	};
	// SAFETY: `token` is ours and still open.
	unsafe { CloseHandle(token) };
	if ok != 0 && is_app_container != 0 {
		r"\\.\pipe\LOCAL\"
	} else {
		r"\\.\pipe\"
	}
});

/// What [`open`] opened: the end to read, the end to write, or both.
#[derive(Debug, Default)]
pub struct Ends {
	pub read:    Option<File>,
	pub write:   Option<File>,
	/// Of an `overlapped` end to read, which does not end with them.
	pub writers: Option<Arc<Writers>>,
}

/// How many writers a FIFO has open, for its reader: without any, and with
/// nothing left to read, a read is at the end of input for now.
#[derive(Debug, Default)]
pub struct Writers(Mutex<(usize, Option<Waker>)>);

impl Writers {
	/// Whether there is none; else `waker` is woken once there is none.
	pub fn is_none_left(&self, waker: &Waker) -> bool {
		let mut state = self.0.lock();
		if state.0 > 0 {
			state.1 = Some(waker.clone());
		}
		state.0 == 0
	}

	fn set(&self, count: usize) {
		let mut state = self.0.lock();
		state.0 = count;
		let waker = if count == 0 { state.1.take() } else { None };
		drop(state);
		if let Some(waker) = waker {
			waker.wake();
		}
	}
}

/// Whether `error`, of opening a file, is what a FIFO's own file gives.
pub fn may_be_fifo(error: &io::Error) -> bool {
	is_os(error, ERROR_CANT_ACCESS_FILE)
}

/// Opens the FIFO `path` names, `None` when it names none, waiting for the
/// other end until `cancel` fires; with `read` and `write` both there is
/// nothing to wait for. `overlapped` ends are for asynchronous I/O.
pub fn open(
	path: &Path,
	read: bool,
	write: bool,
	overlapped: bool,
	cancel: &CancellationToken,
) -> io::Result<Option<Ends>> {
	let Some((volume, index)) = find_fifo(path) else {
		return Ok(None);
	};
	let stop = Arc::new(Stop(new_event()?));
	let waker = Waker::from(Arc::clone(&stop));
	let mut fired = pin!(cancel.cancelled());
	if fired
		.as_mut()
		.poll(&mut Context::from_waker(&waker))
		.is_ready()
	{
		return Err(cancelled());
	}
	let names = Names::new(&format!("obash-fifo-{volume:x}-{index:x}"));
	let mut ends = Ends::default();
	if read {
		ends.writers = overlapped.then(Arc::default);
		let answers = start_relay(names.clone(), ends.writers.clone(), Arc::clone(&stop))?;
		// A relay that is stopped ends, and answers no more.
		let answer = || {
			answers.recv().unwrap_or_else(|_| {
				Err(if cancel.is_cancelled() {
					cancelled()
				} else {
					io::Error::other("the FIFO's relay ended")
				})
			})
		};
		ends.read = answer()?;
		if !write {
			answer()?;
		}
	}
	if write {
		ends.write = Some(open_writer(&names, overlapped, &stop, cancel)?);
	}
	Ok(Some(ends))
}

/// The names of what the processes that have a FIFO open share.
#[derive(Clone)]
struct Names {
	/// The pipe its writers open.
	data:   Vec<u16>,
	/// The pipe an instance of which each waiting writer has.
	wait:   Vec<u16>,
	/// The mutex its reader has.
	reader: Vec<u16>,
}

impl Names {
	fn new(fifo: &str) -> Self {
		let pipe = *PIPE_PREFIX;
		// As far as the pipes go: every session's, or the `AppContainer`'s.
		let scope = if pipe.ends_with(r"\LOCAL\") {
			"Local"
		} else {
			"Global"
		};
		Self {
			data:   wide(&format!("{pipe}{fifo}")),
			wait:   wide(&format!("{pipe}{fifo}-wait")),
			reader: wide(&format!(r"{scope}\{fifo}")),
		}
	}
}

/// An event that is set once an open is cancelled.
struct Stop(OwnedHandle);

impl Wake for Stop {
	fn wake(self: Arc<Self>) {
		// SAFETY: our own event.
		unsafe { SetEvent(self.0.as_raw_handle()) };
	}
}

/// What a relay tells the open it is for: first the reader's end, then that
/// a writer came.
type Answer = io::Result<Option<File>>;

fn start_relay(
	names: Names,
	count: Option<Arc<Writers>>,
	stop: Arc<Stop>,
) -> io::Result<mpsc::Receiver<Answer>> {
	let (answer, answers) = mpsc::channel();
	thread::Builder::new()
		.name("fifo-relay".to_owned())
		.stack_size(128 << 10)
		.spawn(move || {
			// The lock goes last, once the relay's pipes are closed.
			let started = ReaderLock::take(&names.reader, &stop).and_then(|lock| {
				let (relay, file) = Relay::new(names, count, stop)?;
				Ok((lock, relay, file))
			});
			match started {
				Ok((_lock, relay, file)) => {
					let _ = answer.send(Ok(Some(file)));
					// Its end, for whatever reason, is the reader's end of input.
					let _ = relay.run(&answer);
				},
				Err(error) => {
					let _ = answer.send(Err(error));
				},
			}
		})?;
	Ok(answers)
}

/// The mutex of a FIFO's reader, held by the thread that took it: the system
/// lets go of it when that thread ends, however it does.
struct ReaderLock(OwnedHandle);

impl ReaderLock {
	/// Waits [`HANDOVER`] for another reader to go.
	fn take(name: &[u16], stop: &Stop) -> io::Result<Self> {
		let busy =
			|| io::Error::new(io::ErrorKind::ResourceBusy, "another process is reading this FIFO");
		// SAFETY: `name` is NUL-terminated; null security attributes.
		let mutex = match owned(unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) }) {
			// Another user's.
			Err(error) if is_os(&error, ERROR_ACCESS_DENIED) => return Err(busy()),
			mutex => mutex?,
		};
		match wait_any(&[stop.0.as_raw_handle(), mutex.as_raw_handle()], Some(HANDOVER))? {
			None => Err(busy()),
			Some(0) => Err(cancelled()),
			Some(_) => Ok(Self(mutex)),
		}
	}
}

impl Drop for ReaderLock {
	fn drop(&mut self) {
		// SAFETY: a mutex this thread holds.
		unsafe { ReleaseMutex(self.0.as_raw_handle()) };
	}
}

/// A writer's end, once a relay took it.
fn open_writer(
	names: &Names,
	overlapped: bool,
	stop: &Stop,
	cancel: &CancellationToken,
) -> io::Result<File> {
	// The instance a relay rang stays until this has tried its luck: once it
	// is closed the relay rings somebody else.
	let mut rung = None;
	loop {
		// Made before the look for a relay, which rings after it listens.
		let mut bell = Io::new(server(&names.wait, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE)?, 0)?;
		bell.connect();
		match client(&names.data, GENERIC_READ | GENERIC_WRITE, overlapped) {
			Ok(file) => match wait_until_taken(&file, overlapped, stop, cancel) {
				Ok(()) => return Ok(file),
				Err(error) if crate::is_cancelled(&error) => return Err(error),
				// That relay ended.
				Err(_) => {},
			},
			Err(error) if is_os(&error, ERROR_FILE_NOT_FOUND) || is_os(&error, ERROR_PIPE_BUSY) => {
				drop(rung.take());
				let events = [stop.0.as_raw_handle(), bell.event.as_raw_handle()];
				if wait_any(&events, None)? == Some(0) {
					return Err(cancelled());
				}
			},
			Err(error) => return Err(error),
		}
		rung = Some(bell);
	}
}

/// Reads the byte a relay sends the writer it takes.
fn wait_until_taken(
	file: &File,
	overlapped: bool,
	stop: &Stop,
	cancel: &CancellationToken,
) -> io::Result<()> {
	let len = if overlapped {
		let mut byte = Io::new(file.try_clone()?.into(), 1)?;
		byte.read();
		let events = [stop.0.as_raw_handle(), byte.event.as_raw_handle()];
		if wait_any(&events, None)? == Some(0) {
			return Err(cancelled());
		}
		byte.finish()?.0
	} else {
		read_until_cancelled(file, &mut [0], cancel)?
	};
	if len == 0 {
		return Err(io::ErrorKind::UnexpectedEof.into());
	}
	Ok(())
}

/// Waits for the first of `handles`, at most 64, that is set; `None` after
/// `timeout`.
fn wait_any(handles: &[HANDLE], timeout: Option<Duration>) -> io::Result<Option<usize>> {
	let timeout = timeout.map_or(INFINITE, |timeout| timeout.as_millis() as u32);
	// SAFETY: the callers' open handles.
	let set = unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout) };
	match set {
		WAIT_FAILED => Err(io::Error::last_os_error()),
		WAIT_TIMEOUT => Ok(None),
		// A mutex whose thread ended without letting go of it.
		WAIT_ABANDONED_0.. => Ok(Some((set - WAIT_ABANDONED_0) as usize)),
		_ => Ok(Some((set - WAIT_OBJECT_0) as usize)),
	}
}

/// The thread between a FIFO's writers and its reader.
struct Relay {
	names:    Names,
	/// The pipe the reader has the other end of.
	out:      Io,
	/// A read of `out` that never gets anything: it ends when the reader
	/// closes.
	gone:     Io,
	writers:  VecDeque<Io>,
	/// The instance the next writer opens; none while there are
	/// [`MAX_WRITERS`].
	listener: Option<Io>,
	/// The waiting writer told of `listener`: a read that ends once it has
	/// come, or given up.
	rung:     Option<Io>,
	/// Whether a writer has come yet.
	came:     bool,
	/// Told how many writers there are; without it the relay ends with them.
	count:    Option<Arc<Writers>>,
	/// Ends it until a writer has come: by then the open is done.
	stop:     Arc<Stop>,
}

impl Relay {
	/// With the reader's end.
	fn new(names: Names, count: Option<Arc<Writers>>, stop: Arc<Stop>) -> io::Result<(Self, File)> {
		static SEQ: AtomicU32 = AtomicU32::new(0);
		let own = wide(&format!(
			"{}obash-fifo-out-{}-{}",
			*PIPE_PREFIX,
			std::process::id(),
			SEQ.fetch_add(1, Ordering::Relaxed)
		));
		let out = server(&own, PIPE_TYPE_BYTE | PIPE_READMODE_BYTE)?;
		let file = client(&own, GENERIC_READ | FILE_WRITE_ATTRIBUTES, count.is_some())?;
		let relay = Self {
			names,
			gone: Io::new(out.try_clone()?, 1)?,
			out: Io::new(out, 0)?,
			writers: VecDeque::new(),
			listener: None,
			rung: None,
			came: false,
			count,
			stop,
		};
		Ok((relay, file))
	}

	/// Until the reader closes, or the last writer has if nobody is told.
	fn run(mut self, answer: &mpsc::Sender<Answer>) -> io::Result<()> {
		// Started by the thread they are for: what one that ends has in flight
		// is cancelled.
		self.gone.read();
		self.listen()?;
		loop {
			self.ring()?;
			if self.wait()? || self.gone.is_done() {
				return Ok(());
			}
			// In the order they came: what one wrote before it closed goes
			// ahead of what the next one, opened after that, writes.
			for _ in 0..self.writers.len() {
				if let Some(mut writer) = self.writers.pop_front()
					&& writer.pass_on(&mut self.out)?
				{
					self.writers.push_back(writer);
				}
			}
			self.accept(answer)?;
			let another = self.listener.as_ref().is_some_and(Io::is_done);
			if self.came && self.writers.is_empty() && !another {
				let Some(count) = &self.count else {
					return Ok(());
				};
				count.set(0);
			}
		}
	}

	/// Waits for something to do; whether that is to stop.
	fn wait(&self) -> io::Result<bool> {
		let events: Vec<HANDLE> = std::iter::once(&self.gone)
			.chain(&self.writers)
			.chain(&self.listener)
			.chain(&self.rung)
			.map(|io| io.event.as_raw_handle())
			.chain((!self.came).then(|| self.stop.0.as_raw_handle()))
			.collect();
		let set = wait_any(&events, None)?;
		Ok(!self.came && set == Some(events.len() - 1))
	}

	/// Has an instance for the next writer.
	fn listen(&mut self) -> io::Result<()> {
		let mode = PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE;
		let mut listener = Io::new(server(&self.names.data, mode)?, BUF)?;
		listener.connect();
		self.listener = Some(listener);
		Ok(())
	}

	/// Tells a waiting writer of the instance that listens: one at a time, as
	/// there is room for one, and the next once that one has come or given up.
	fn ring(&mut self) -> io::Result<()> {
		self.rung.take_if(|rung| rung.is_done());
		if self.rung.is_none() && self.listener.as_ref().is_some_and(|io| !io.is_done()) {
			match client(&self.names.wait, GENERIC_READ, true) {
				Ok(bell) => self.rung.insert(Io::new(bell.into(), 1)?).read(),
				// Nobody waits.
				Err(error) if is_os(&error, ERROR_FILE_NOT_FOUND) || is_os(&error, ERROR_PIPE_BUSY) => {
				},
				Err(error) => return Err(error),
			}
		}
		Ok(())
	}

	/// Takes the writer that opened the listening instance, if one did.
	fn accept(&mut self, answer: &mpsc::Sender<Answer>) -> io::Result<()> {
		if let Some(mut writer) = self.listener.take_if(|listener| listener.is_done()) {
			// One that is gone already has given up its open.
			if let Some(count) = &self.count {
				count.set(self.writers.len() + 1);
			}
			if writer.finish().is_ok() && writer.write(&[0]).is_ok() {
				writer.read();
				self.writers.push_back(writer);
				self.came = true;
				let _ = answer.send(Ok(None));
			}
		}
		if self.listener.is_none() && self.writers.len() < MAX_WRITERS {
			self.listen()?;
		}
		Ok(())
	}
}

/// A pipe handle and its one operation in flight.
struct Io {
	pipe:    OwnedHandle,
	/// Set once the operation is done.
	event:   OwnedHandle,
	ov:      Box<OVERLAPPED>,
	buf:     Vec<u8>,
	/// Whether the kernel has `ov` (and `buf`).
	pending: bool,
	/// Why the operation could not start.
	failed:  Option<io::Error>,
}

#[allow(
	clippy::non_send_fields_in_send_ty,
	reason = "the OVERLAPPED's raw handle is that of `event`, which goes along"
)]
// SAFETY: as above; an `Io` is used by one thread at a time.
unsafe impl Send for Io {}

impl Io {
	fn new(pipe: OwnedHandle, buf: usize) -> io::Result<Self> {
		Ok(Self {
			pipe,
			event: new_event()?,
			ov: Box::default(),
			buf: vec![0; buf],
			pending: false,
			failed: None,
		})
	}

	/// Starts an operation, given the handle and what it works with; an
	/// error of its start is one of its result ([`Self::finish`]).
	fn start(&mut self, operation: impl FnOnce(HANDLE, &mut Vec<u8>, *mut OVERLAPPED) -> i32) {
		*self.ov = OVERLAPPED { hEvent: self.event.as_raw_handle(), ..OVERLAPPED::default() };
		let ok = operation(self.pipe.as_raw_handle(), &mut self.buf, &raw mut *self.ov);
		let error = io::Error::last_os_error();
		self.pending = ok != 0 || is_os(&error, ERROR_IO_PENDING) || is_os(&error, ERROR_MORE_DATA);
		if !self.pending {
			self.failed = (!is_os(&error, ERROR_PIPE_CONNECTED)).then_some(error);
			// SAFETY: our own event.
			unsafe { SetEvent(self.event.as_raw_handle()) };
		}
	}

	fn connect(&mut self) {
		// SAFETY: `ov` stays in place until the operation is done.
		self.start(|pipe, _, ov| unsafe { ConnectNamedPipe(pipe, ov) });
	}

	fn read(&mut self) {
		// SAFETY: `ov` and `buf` stay in place until the operation is done.
		self.start(|pipe, buf, ov| unsafe {
			ReadFile(pipe, buf.as_mut_ptr(), buf.len() as u32, ptr::null_mut(), ov)
		});
	}

	fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
		while !data.is_empty() {
			// SAFETY: `data` outlives the operation, which `finish` waits for.
			self.start(|pipe, _, ov| unsafe {
				WriteFile(pipe, data.as_ptr(), data.len() as u32, ptr::null_mut(), ov)
			});
			data = &data[self.finish()?.0..];
		}
		Ok(())
	}

	fn is_done(&self) -> bool {
		// SAFETY: our own event.
		unsafe { WaitForSingleObject(self.event.as_raw_handle(), 0) == WAIT_OBJECT_0 }
	}

	/// Waits for the operation: the bytes it moved, and whether the message
	/// it read goes on.
	fn finish(&mut self) -> io::Result<(usize, bool)> {
		if !std::mem::take(&mut self.pending) {
			return self.failed.take().map_or(Ok((0, false)), Err);
		}
		let mut moved = 0;
		// SAFETY: `ov` is that of the operation started on `pipe`.
		let ok = unsafe {
			GetOverlappedResult(self.pipe.as_raw_handle(), &raw const *self.ov, &raw mut moved, 1)
		};
		if ok != 0 {
			return Ok((moved as usize, false));
		}
		let error = io::Error::last_os_error();
		if is_os(&error, ERROR_MORE_DATA) {
			Ok((moved as usize, true))
		} else {
			Err(error)
		}
	}

	/// Passes on what this writer has written; whether it is still there.
	/// At most twice what the pipe holds at a time, for the others' sake: all
	/// that a writer now closed can have left.
	fn pass_on(&mut self, out: &mut Self) -> io::Result<bool> {
		let mut passed = 0;
		let mut within = false;
		while within || passed < 2 * BUF && self.is_done() {
			let Ok((len, more)) = self.finish() else {
				return Ok(false);
			};
			out.write(&self.buf[..len])?;
			passed += len;
			within = more;
			self.read();
		}
		Ok(true)
	}
}

impl Drop for Io {
	fn drop(&mut self) {
		if self.pending {
			// SAFETY: cancels our own operation; `finish` then waits until the
			// kernel is done with `ov` and `buf`.
			unsafe { CancelIoEx(self.pipe.as_raw_handle(), &raw const *self.ov) };
			let _ = self.finish();
		}
	}
}

/// A manual-reset event without a name.
fn new_event() -> io::Result<OwnedHandle> {
	// SAFETY: null security attributes and name.
	owned(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
}

/// An instance of the pipe `name`.
fn server(name: &[u16], mode: u32) -> io::Result<OwnedHandle> {
	// SAFETY: `name` is NUL-terminated; null security attributes.
	owned(unsafe {
		CreateNamedPipeW(
			name.as_ptr(),
			PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
			mode | PIPE_REJECT_REMOTE_CLIENTS,
			PIPE_UNLIMITED_INSTANCES,
			BUF as u32,
			BUF as u32,
			0,
			ptr::null(),
		)
	})
}

fn client(name: &[u16], access: u32, overlapped: bool) -> io::Result<File> {
	let flags = if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
	// SAFETY: `name` is NUL-terminated; null security attributes.
	owned(unsafe {
		CreateFileW(name.as_ptr(), access, 0, ptr::null(), OPEN_EXISTING, flags, ptr::null_mut())
	})
	.map(File::from)
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
	if handle.is_null() || handle == INVALID_HANDLE_VALUE {
		return Err(io::Error::last_os_error());
	}
	// SAFETY: a fresh, valid handle nobody else owns.
	Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn wide(name: &str) -> Vec<u16> {
	name.encode_utf16().chain([0]).collect()
}

fn is_os(error: &io::Error, code: u32) -> bool {
	error.raw_os_error() == Some(code.cast_signed())
}
