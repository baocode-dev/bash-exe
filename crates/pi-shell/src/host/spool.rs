//! Files standing in for the process substitutions an external reads
//! (`git diff --no-index <(a) <(b)`), on Windows.
//!
//! A Windows program inherits no descriptor by number, and a named pipe is no
//! file to it: a program that asks whether the path exists, how large it is,
//! or opens it twice takes the pipe's one reader's place, and then reads
//! nothing or waits forever. So the command starts once the substitution has
//! ended, with the path of a file holding its output, removed when the
//! command is over.
//!
//! A substitution that has not ended within [`PATIENCE`] (`<(tail -f log)`)
//! or writes more than [`LIMIT`] stays the named pipe the spawner makes.

use std::{
	fs,
	future::poll_fn,
	io::{self, Write as _},
	path::PathBuf,
	sync::atomic::{AtomicU32, Ordering},
	task::{Context, Poll},
	time::Duration,
};

use bstr::BString;

use super::urls::{Names, Rest};
use crate::{
	bash::{ExitStatus, ExtProc, FdRef, ProcEvent, Signal, SpawnSpec, StdioSpec, Timer},
	sys::{End, fd_path_at},
};

/// How long the command waits for its substitutions to end.
pub(crate) const PATIENCE: Duration = Duration::from_secs(10);

/// The most output kept for one file.
const LIMIT: usize = 64 << 20;

/// Whether `spec` names a substitution it reads: then its files are
/// [`collect`]ed first.
pub(crate) fn wanted(spec: &SpawnSpec<'_>) -> bool {
	cfg!(windows)
		&& spec
			.extra_fds
			.iter()
			.any(|(fd, stdio)| input(*fd, stdio, spec.argv).is_some())
}

/// The engine object behind `fd` when `argv` names it and it can be read.
fn input<'a>(fd: i32, stdio: &'a StdioSpec, argv: &[BString]) -> Option<&'a FdRef> {
	let StdioSpec::Pipe(object) = stdio else {
		return None;
	};
	let word = format!("/dev/fd/{fd}");
	let named = argv
		.iter()
		.any(|arg| fd_path_at(arg, word.as_bytes()).is_some());
	(named && End::Fd(object.clone()).direction().0).then_some(object)
}

/// Puts files in place of the substitutions that `names` reads and that end
/// before `patience` does.
pub(crate) async fn collect(
	names: &mut Names,
	rest: &mut Rest,
	mut patience: Box<dyn Timer>,
) -> Vec<TempFile> {
	let mut files = Vec::new();
	let mut kept = Vec::new();
	for (fd, stdio) in std::mem::take(&mut rest.extra_fds) {
		let file = match input(fd, &stdio, &names.argv) {
			Some(object) => read_out(object.clone(), &mut *patience, LIMIT).await,
			None => None,
		};
		let Some(file) = file else {
			kept.push((fd, stdio));
			continue;
		};
		let word = format!("/dev/fd/{fd}");
		for arg in &mut names.argv {
			while let Some(at) = fd_path_at(arg, word.as_bytes()) {
				arg.splice(at..at + word.len(), file.0.as_os_str().as_encoded_bytes().iter().copied());
			}
		}
		files.push(file);
	}
	rest.extra_fds = kept;
	files
}

/// What was taken from an object; put back when dropped.
struct Taken {
	object: FdRef,
	data:   Vec<u8>,
}

impl Drop for Taken {
	fn drop(&mut self) {
		let _ = self.object.unread(&self.data);
	}
}

/// The output `object` gives until its end, in a file. `None` leaves it
/// unread: it did not end in time, gave more than `limit`, or there is no
/// writing the file.
async fn read_out(object: FdRef, patience: &mut dyn Timer, limit: usize) -> Option<TempFile> {
	let mut taken = Taken { object, data: Vec::new() };
	let mut chunk = vec![0; 64 << 10];
	let ended = poll_fn(|cx| {
		while taken.data.len() <= limit {
			match taken.object.poll_read(cx, &mut chunk) {
				Poll::Ready(Ok(0) | Err(_)) => return Poll::Ready(true),
				Poll::Ready(Ok(n)) => taken.data.extend_from_slice(&chunk[..n]),
				Poll::Pending => return patience.poll(cx).map(|()| false),
			}
		}
		Poll::Ready(false)
	})
	.await;
	if !ended {
		return None;
	}
	let file = TempFile::holding(&taken.data).ok()?;
	taken.data.clear();
	Some(file)
}

/// A file in the temporary directory, removed when dropped.
pub(crate) struct TempFile(PathBuf);

impl TempFile {
	fn holding(data: &[u8]) -> io::Result<Self> {
		static SEQ: AtomicU32 = AtomicU32::new(0);
		let seq = SEQ.fetch_add(1, Ordering::Relaxed);
		let path = std::env::temp_dir().join(format!("bash-sub-{}-{seq}", std::process::id()));
		let mut file = fs::File::create(&path)?;
		let this = Self(path);
		file.write_all(data)?;
		Ok(this)
	}
}

impl Drop for TempFile {
	fn drop(&mut self) {
		let _ = fs::remove_file(&self.0);
	}
}

/// `child`, which reads `files`: they go when it does.
pub(crate) fn keep(child: Box<dyn ExtProc>, files: Vec<TempFile>) -> Box<dyn ExtProc> {
	if files.is_empty() {
		child
	} else {
		Box::new(Reading { child, _files: files })
	}
}

struct Reading {
	child:  Box<dyn ExtProc>,
	_files: Vec<TempFile>,
}

impl ExtProc for Reading {
	fn pid(&self) -> u32 {
		self.child.pid()
	}

	fn poll_wait(&mut self, cx: &mut Context<'_>) -> Poll<ExitStatus> {
		self.child.poll_wait(cx)
	}

	fn poll_event(&mut self, cx: &mut Context<'_>) -> Poll<ProcEvent> {
		self.child.poll_event(cx)
	}

	fn pgid(&self) -> Option<u32> {
		self.child.pgid()
	}

	fn signal(&mut self, sig: Signal) -> io::Result<()> {
		self.child.signal(sig)
	}

	fn stop(&mut self) -> io::Result<()> {
		self.child.stop()
	}

	fn cont(&mut self) -> io::Result<()> {
		self.child.cont()
	}
}

#[cfg(all(test, windows))]
mod tests {
	use std::task::Waker;

	use super::*;
	use crate::bash::pipe_for_test;

	/// A timer that is due, or never is.
	struct Due(bool);

	impl Timer for Due {
		fn poll(&mut self, _cx: &mut Context<'_>) -> Poll<()> {
			if self.0 {
				Poll::Ready(())
			} else {
				Poll::Pending
			}
		}
	}

	fn write(to: &FdRef, data: &[u8]) {
		assert!(matches!(
			to.poll_write(&mut Context::from_waker(Waker::noop()), data),
			Poll::Ready(Ok(_))
		));
	}

	fn read(from: &FdRef) -> Vec<u8> {
		let mut buf = [0; 64];
		match from.poll_read(&mut Context::from_waker(Waker::noop()), &mut buf) {
			Poll::Ready(Ok(n)) => buf[..n].to_vec(),
			_ => panic!("nothing to read"),
		}
	}

	#[tokio::test]
	async fn an_ended_substitution_is_a_file_while_it_is_needed() {
		let (from, to) = pipe_for_test();
		write(&to, b"one\n");
		drop(to);
		let file = read_out(from, &mut Due(false), 100).await.unwrap();
		let path = file.0.clone();
		assert_eq!(fs::read(&path).unwrap(), b"one\n");
		drop(file);
		assert!(!path.exists());
	}

	#[tokio::test]
	async fn an_endless_or_large_one_stays_unread() {
		let (from, to) = pipe_for_test();
		write(&to, b"one\n");
		assert!(read_out(from.clone(), &mut Due(true), 100).await.is_none());
		assert_eq!(read(&from), b"one\n");
		write(&to, b"two\n");
		assert!(read_out(from.clone(), &mut Due(false), 2).await.is_none());
		assert_eq!(read(&from), b"two\n");
	}
}
