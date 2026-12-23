//! `/dev/tcp/HOST/PORT`: a TCP connection as an engine file.

use std::{
	io,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll, Waker, ready},
};

use bstr::{BStr, ByteSlice};
use tokio::{net::TcpStream, runtime::Handle};
use tokio_util::task::AbortOnDropHandle;

use super::pump::Wakers;
use crate::bash::{File, FileKind, FsPending, FsPoll, OsHandle};

/// Connects to what `path` names; `None` when it is no `/dev/tcp/HOST/PORT`.
pub fn open(path: &BStr) -> Option<FsPoll<Box<dyn File>>> {
	let (host, port) = path.strip_prefix(b"/dev/tcp/")?.rsplit_once_str("/")?;
	let (host, port) = (host.to_str().ok()?.to_owned(), port.to_str().ok()?);
	let Ok(port) = port.parse::<u16>() else {
		return Some(FsPoll::Ready(Err(io::ErrorKind::InvalidInput.into())));
	};
	let Ok(runtime) = Handle::try_current() else {
		return Some(FsPoll::Ready(Err(io::ErrorKind::Unsupported.into())));
	};
	let connect = runtime.spawn(async move { TcpStream::connect((host.as_str(), port)).await });
	Some(FsPoll::Pending(Box::new(Connecting(AbortOnDropHandle::new(connect)))))
}

/// A connect in flight; dropping it gives it up.
struct Connecting(AbortOnDropHandle<io::Result<TcpStream>>);

impl FsPending<Box<dyn File>> for Connecting {
	fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Box<dyn File>>> {
		let connected = ready!(Pin::new(&mut self.0).poll(cx)).map_err(io::Error::other)?;
		Poll::Ready(connected.map(|stream| {
			Box::new(Connection {
				stream:  Arc::new(stream),
				readers: Arc::default(),
				writers: Arc::default(),
			}) as Box<dyn File>
		}))
	}

	/// The other end has seen this one come.
	fn reissuable(&self) -> bool {
		false
	}
}

/// A connection, shared by the duplicates of its descriptor, each of which
/// may have a task waiting on it. It gives out no handle, being for
/// asynchronous I/O: what an external program reads or writes is pumped.
struct Connection {
	stream:  Arc<TcpStream>,
	readers: Arc<Wakers>,
	writers: Arc<Wakers>,
}

/// Does `io` once `ready` says so, for the task of `cx` and all that wait
/// already in `wakers`: the stream itself remembers only one.
fn poll_io(
	cx: &Context<'_>,
	wakers: &Arc<Wakers>,
	ready: impl Fn(&mut Context<'_>) -> Poll<io::Result<()>>,
	mut io: impl FnMut() -> io::Result<usize>,
) -> Poll<io::Result<usize>> {
	wakers.add(cx.waker());
	let waker = Waker::from(Arc::clone(wakers));
	let mut shared = Context::from_waker(&waker);
	let done = loop {
		if let Err(error) = ready!(ready(&mut shared)) {
			break Err(error);
		}
		match io() {
			Err(error) if error.kind() == io::ErrorKind::WouldBlock => {},
			done => break done,
		}
	};
	// The others' turn.
	waker.wake();
	Poll::Ready(done)
}

impl File for Connection {
	fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
		let stream = &self.stream;
		poll_io(cx, &self.readers, |cx| stream.poll_read_ready(cx), || stream.try_read(buf))
	}

	fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		let stream = &self.stream;
		poll_io(cx, &self.writers, |cx| stream.poll_write_ready(cx), || stream.try_write(buf))
	}

	fn poll_flush(&mut self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		Poll::Ready(Ok(()))
	}

	fn seek(&mut self, _pos: io::SeekFrom) -> io::Result<u64> {
		Err(io::ErrorKind::NotSeekable.into())
	}

	fn kind(&self) -> FileKind {
		FileKind::Socket
	}

	fn os_handle(&self) -> Option<OsHandle> {
		None
	}

	fn dup(&self) -> io::Result<Box<dyn File>> {
		Ok(Box::new(Self {
			stream:  Arc::clone(&self.stream),
			readers: Arc::clone(&self.readers),
			writers: Arc::clone(&self.writers),
		}))
	}
}

#[cfg(test)]
mod tests {
	use std::{
		future::poll_fn,
		io::{Read, Write},
		net::TcpListener,
	};

	use super::*;

	async fn connect(path: &str) -> io::Result<Box<dyn File>> {
		match open(path.into()).expect("a /dev/tcp path") {
			FsPoll::Ready(opened) => opened,
			FsPoll::Pending(mut pending) => poll_fn(|cx| pending.poll(cx)).await,
		}
	}

	#[tokio::test]
	async fn a_connection_carries_bytes_both_ways() {
		let listener = TcpListener::bind("127.0.0.1:0").unwrap();
		let port = listener.local_addr().unwrap().port();
		let server = std::thread::spawn(move || {
			let (mut peer, _) = listener.accept().unwrap();
			let mut got = [0; 4];
			peer.read_exact(&mut got).unwrap();
			peer.write_all(b"pong").unwrap();
			got
		});
		let mut file = connect(&format!("/dev/tcp/127.0.0.1/{port}")).await.unwrap();
		let mut copy = file.dup().unwrap();
		assert_eq!(poll_fn(|cx| copy.poll_write(cx, b"ping")).await.unwrap(), 4);
		let mut got = Vec::new();
		loop {
			let mut buf = [0; 16];
			match poll_fn(|cx| file.poll_read(cx, &mut buf)).await.unwrap() {
				0 => break,
				n => got.extend_from_slice(&buf[..n]),
			}
		}
		assert_eq!(got, b"pong");
		assert_eq!(&server.join().unwrap(), b"ping");
	}

	#[tokio::test]
	async fn other_paths_and_bad_ports_do_not_connect() {
		assert!(open("/dev/tcp/127.0.0.1".into()).is_none());
		assert!(open("/dev/null".into()).is_none());
		let error = connect("/dev/tcp/127.0.0.1/x").await.err().unwrap();
		assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
	}
}
