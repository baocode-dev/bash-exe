//! `wget`, over the curl Windows has, and `nc`.

use std::{
	io::{self, Read, Write},
	net::{Shutdown, TcpStream, ToSocketAddrs},
	process::Stdio,
	time::Duration,
};

use super::{Args, Fail, Run, Takes, join};
use crate::host::Host;

pub(super) fn wget(host: &mut Host, argv: &[String]) -> Run {
	// `-nv`, `-nc`: letters after `-n` that are one option.
	let argv: Vec<String> = argv
		.iter()
		.map(|arg| match arg.as_str() {
			"-nv" => "--no-verbose".into(),
			"-nc" => "--no-clobber".into(),
			"-nH" | "-nd" => "--no-directories".into(),
			_ => arg.clone(),
		})
		.collect();
	let args = Args::parse(&argv, "cqSO:P:U:T:t:i:Nvbd", &[
		("continue", Takes::Nothing, 'c'),
		("quiet", Takes::Nothing, 'q'),
		("no-verbose", Takes::Nothing, 'V'),
		("verbose", Takes::Nothing, 'v'),
		("server-response", Takes::Nothing, 'S'),
		("output-document", Takes::Value, 'O'),
		("directory-prefix", Takes::Value, 'P'),
		("user-agent", Takes::Value, 'U'),
		("timeout", Takes::Value, 'T'),
		("connect-timeout", Takes::Value, 'C'),
		("tries", Takes::Value, 't'),
		("input-file", Takes::Value, 'i'),
		("header", Takes::Value, 'H'),
		("post-data", Takes::Value, 'p'),
		("method", Takes::Value, 'M'),
		("body-data", Takes::Value, 'p'),
		("referer", Takes::Value, 'R'),
		("user", Takes::Value, 'u'),
		("password", Takes::Value, 'w'),
		("no-check-certificate", Takes::Nothing, 'k'),
		("no-clobber", Takes::Nothing, 'n'),
		("no-directories", Takes::Nothing, 'D'),
		("spider", Takes::Nothing, 's'),
		("show-progress", Takes::Nothing, 'g'),
		("progress", Takes::Value, 'g'),
		("content-disposition", Takes::Nothing, 'J'),
		("no-proxy", Takes::Nothing, 'x'),
		("max-redirect", Takes::Value, 'r'),
	])?;
	if let Some(letter) = ['N', 'b'].into_iter().find(|&letter| args.has(letter)) {
		return Err(Fail { message: format!("option not supported here: -{letter}"), code: 2 });
	}
	let mut urls = args.operands.clone();
	if let Some(list) = args.value('i') {
		let list = super::read(host, list)?;
		urls.extend(super::lines(&list, b'\n').map(|l| String::from_utf8_lossy(l).trim().to_owned()));
		urls.retain(|url| !url.is_empty());
	}
	if urls.is_empty() {
		return Err(Fail { message: "missing URL".into(), code: 2 });
	}
	let single = args.value('O');
	if let Some(name) = single.filter(|name| *name != "-") {
		super::write(host, name, b"")?;
	}
	for url in &urls {
		let url = if url.contains("://") { url.clone() } else { format!("http://{url}") };
		let mut command = vec!["-L".to_owned(), "-f".into(), "-sS".into(), "--globoff".into()];
		let mut option = |name: &str, letter: char| {
			for (_, value) in args.options.iter().filter(|(l, _)| *l == letter) {
				command.extend([name.to_owned(), value.clone()]);
			}
		};
		option("-H", 'H');
		option("--data-raw", 'p');
		option("-X", 'M');
		option("-e", 'R');
		option("--max-redirs", 'r');
		option("--connect-timeout", 'C');
		// wget's is for each wait, not for the whole transfer.
		option("--connect-timeout", 'T');
		option("--speed-time", 'T');
		if let Some(user) = args.value('u') {
			command.extend(["-u".into(), format!("{user}:{}", args.value('w').unwrap_or(""))]);
		}
		command.extend(["-A".into(), args.value('U').unwrap_or("Wget/1.24.5").to_owned()]);
		let tries: u32 = args.number('t')?.unwrap_or(20);
		command.extend(["--retry".into(), if tries == 0 { 20 } else { tries - 1 }.to_string()]);
		if args.has('k') {
			command.push("-k".into());
		}
		if args.has('x') {
			command.extend(["--noproxy".into(), "*".into()]);
		}
		if args.has('S') {
			// On stderr, as wget has them.
			command.extend(["-D".into(), "-".into()]);
		}
		let mut target = None;
		if args.has('s') {
			command.extend(["-I".into(), "-o".into(), "NUL".into()]);
		} else if single != Some("-") {
			let name = match single {
				Some(name) => name.to_owned(),
				None => {
					let path = url.split("://").nth(1).unwrap_or("").split(['?', '#']).next().unwrap_or("");
					let last = path.split_once('/').map_or("", |(_, path)| path).rsplit('/').next();
					let query = url.split('#').next().and_then(|url| url.split_once('?'));
					let mut name = last.filter(|name| !name.is_empty()).unwrap_or("index.html").to_owned();
					if let Some((_, query)) = query {
						name = format!("{name}@{query}");
					}
					let name: String =
						name.chars().map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c }).collect();
					join(args.value('P').unwrap_or(""), &name)
				},
			};
			let there = |name: &str| host.fs().exists(host.resolve(name));
			let mut free = name.clone();
			if single.is_none() && there(&name) && !args.has('c') {
				if args.has('n') {
					writeln!(host.stderr, "File '{name}' already there; not retrieving.")?;
					continue;
				}
				free = (1..)
					.map(|n| format!("{name}.{n}"))
					.find(|name| !there(name))
					.unwrap_or(name);
			}
			if args.has('c') {
				command.extend(["-C".into(), "-".into()]);
			}
			let path = super::native(host, &free);
			if let Some(parent) = path.parent() {
				host.fs().create_dir_all(parent).map_err(|error| Fail::file(&free, &error))?;
			}
			command.extend(["-o".into(), path.to_string_lossy().into_owned()]);
			target = Some(free);
		}
		command.extend(["--".into(), url.clone()]);
		let env = host.child_env();
		let mut child = env
			.command(if cfg!(windows) { "curl.exe" } else { "curl" })?
			.args(&command)
			.stdin(Stdio::null())
			.stdout(Stdio::piped())
			.spawn()
			.map_err(|error| Fail::new(format!("curl, which this wget runs on: {error}")))?;
		let errors = child.stderr.take().map(|stderr| env.forward_stderr(stderr));
		let mut output = child.stdout.take().ok_or_else(|| Fail::new("no output"))?;
		let mut buffer = vec![0; 64 * 1024];
		// The headers of `-S`, when the document itself goes to a file.
		let to_stderr = args.has('S') && target.is_some();
		loop {
			if host.is_cancelled() {
				let _ = child.kill();
				let _ = child.wait();
				return Ok(130);
			}
			let n = output.read(&mut buffer)?;
			if n == 0 {
				break;
			}
			if to_stderr {
				host.stderr.write_all(&buffer[..n])?;
			} else if let Err(error) = host.stdout.write_all(&buffer[..n]) {
				let _ = child.kill();
				let _ = child.wait();
				return Err(error.into());
			}
		}
		let status = child.wait()?;
		if let Some(errors) = errors {
			let _ = errors.join();
		}
		if status.success() {
			if let Some(name) = target.filter(|_| !args.has('q')) {
				let size = host.fs().metadata(host.resolve(&name)).map_or(0, |meta| meta.len());
				writeln!(host.stderr, "{url} -> \"{name}\" [{size}]")?;
			}
			continue;
		}
		// wget's own statuses: server said no, network, TLS.
		host.fail(match status.code() {
			Some(22) => 8,
			Some(35 | 51 | 58 | 60) => 5,
			Some(23) => 3,
			_ => 4,
		});
	}
	Ok(host.exit_code())
}

pub(super) fn nc(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "vzw:n46Nq:lup:", &[])?;
	if let Some(letter) = ['l', 'u', 'p'].into_iter().find(|&letter| args.has(letter)) {
		return Err(Fail::new(format!("option not supported here: -{letter}")));
	}
	let [name, ports] = args.operands.as_slice() else {
		return Err(Fail::new("a host and a port are needed"));
	};
	let (low, high) = ports.split_once('-').unwrap_or((ports, ports));
	let bad = || Fail::new(format!("port number invalid: {ports}"));
	let (low, high): (u16, u16) = low.parse().ok().zip(high.parse().ok()).ok_or_else(bad)?;
	let wait = args.number::<u64>('w')?.filter(|&seconds| seconds > 0).unwrap_or(20);
	let mut connected = false;
	for port in low..=high {
		if host.is_cancelled() {
			return Ok(130);
		}
		let addresses = (name.as_str(), port)
			.to_socket_addrs()
			.map_err(|error| Fail::new(format!("getaddrinfo for host \"{name}\" port {port}: {error}")))?;
		let mut result = Err(io::Error::other("no address"));
		for address in addresses {
			if args.has('4') && !address.is_ipv4() || args.has('6') && !address.is_ipv6() {
				continue;
			}
			result = TcpStream::connect_timeout(&address, Duration::from_secs(wait));
			if result.is_ok() {
				break;
			}
		}
		let stream = match result {
			Ok(stream) => stream,
			Err(error) => {
				if args.has('v') {
					let why = match error.kind() {
						io::ErrorKind::ConnectionRefused => "Connection refused".into(),
						io::ErrorKind::TimedOut => "Operation timed out".into(),
						_ => error.to_string(),
					};
					writeln!(host.stderr, "nc: connect to {name} port {port} (tcp) failed: {why}")?;
				}
				continue;
			},
		};
		connected = true;
		if args.has('v') {
			writeln!(host.stderr, "Connection to {name} {port} port [tcp/*] succeeded!")?;
		}
		if args.has('z') {
			continue;
		}
		talk(host, stream)?;
	}
	Ok(i32::from(!connected))
}

/// Standard input to the other side, and what it says to standard output,
/// until it closes.
fn talk(host: &mut Host, stream: TcpStream) -> Result<(), Fail> {
	let mut input = host.stdin.try_clone()?;
	let mut to = stream.try_clone()?;
	// Not waited for: it may sit in a read that never ends.
	std::thread::spawn(move || {
		let _ = io::copy(&mut input, &mut to);
		let _ = to.shutdown(Shutdown::Write);
	});
	let mut from = stream;
	from.set_read_timeout(Some(Duration::from_millis(100)))?;
	let mut buffer = [0; 16 * 1024];
	loop {
		if host.is_cancelled() {
			let _ = from.shutdown(Shutdown::Both);
			return Err(Fail::new("interrupted"));
		}
		match from.read(&mut buffer) {
			Ok(0) => return Ok(()),
			Ok(n) => {
				host.stdout.write_all(&buffer[..n])?;
				host.stdout.flush()?;
			},
			Err(error)
				if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {},
			Err(error) if error.kind() == io::ErrorKind::ConnectionReset => return Ok(()),
			Err(error) => return Err(error.into()),
		}
	}
}
