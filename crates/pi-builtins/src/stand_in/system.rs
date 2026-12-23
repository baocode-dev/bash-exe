//! Tools about the terminal, the machine and its processes.

use std::{collections::HashMap, io::Write, process::Stdio};

use super::{Args, Fail, Run, Takes};
use crate::{host::Host, proc_match::signal_number, proc_snapshot::ProcInfo};

/// Opens a file, folder or URL with its program, or starts a program in a
/// window of its own, through cmd's `start`.
pub(super) fn start(host: &mut Host, argv: &[String]) -> Run {
	if argv.is_empty() {
		return Err(Fail::new("nothing to start"));
	}
	let mut line = String::from("/d /s /c \"start \"\"");
	let mut switches = true;
	for arg in argv {
		// `//wait` as Git Bash needs it, `/wait` as cmd has it.
		let switch = arg.strip_prefix("//").or_else(|| arg.strip_prefix('/')).filter(|word| {
			let word = word.to_ascii_lowercase();
			["b", "wait", "w", "min", "max", "i", "low", "normal", "high", "belownormal", "abovenormal"]
				.contains(&word.as_str())
		});
		line.push(' ');
		if switches && let Some(switch) = switch {
			line.push('/');
			line.push_str(switch);
			continue;
		}
		let first = std::mem::replace(&mut switches, false);
		let named = first && !arg.contains("://") && host.fs().exists(host.resolve(arg));
		let word = if named {
			super::native(host, arg).to_string_lossy().replace('/', "\\")
		} else if let Some(rest) = arg.strip_prefix("//") {
			format!("/{rest}")
		} else {
			arg.clone()
		};
		// Inside quotes cmd leaves `&` and `|` alone; a quote itself would
		// end them.
		if word.contains(['"', '\n', '\r']) || names_variable(host, &word) {
			return Err(Fail::new(format!("cannot be passed on: {word}")));
		}
		if word.is_empty() || word.contains(|c: char| c.is_whitespace() || "&|<>^(),;=".contains(c)) {
			line.push_str(&format!("\"{word}\""));
		} else {
			line.push_str(&word);
		}
	}
	line.push('"');
	run_cmd(host, &line)
}

/// Whether cmd would put a variable's value into `text`: `%PATH%`, while
/// `a%20b%20c` stays as it is.
fn names_variable(host: &Host, text: &str) -> bool {
	let parts: Vec<&str> = text.split('%').collect();
	parts.get(1..parts.len() - 1).unwrap_or_default().iter().any(|part| {
		let name = part.split(':').next().unwrap_or("");
		["CD", "DATE", "TIME", "RANDOM", "ERRORLEVEL", "CMDCMDLINE", "CMDEXTVERSION"]
			.into_iter()
			.chain(host.env().map(|(name, _)| name))
			.any(|known| known.eq_ignore_ascii_case(name))
	})
}

#[cfg(windows)]
fn run_cmd(host: &mut Host, line: &str) -> Run {
	use std::os::windows::process::CommandExt as _;
	let env = host.child_env();
	let mut child =
		env.command("cmd.exe")?.raw_arg(line).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
	loop {
		if let Some(status) = child.try_wait()? {
			return Ok(status.code().unwrap_or(1));
		}
		if host.is_cancelled() {
			let _ = child.kill();
			return Ok(130);
		}
		std::thread::sleep(std::time::Duration::from_millis(5));
	}
}

#[cfg(not(windows))]
fn run_cmd(host: &mut Host, _line: &str) -> Run {
	let _ = (host.child_env(), Stdio::null());
	Err(Fail::new("only on Windows"))
}

pub(super) fn clear(host: &mut Host, _argv: &[String]) -> Run {
	host.stdout.write_all(b"\x1b[H\x1b[2J\x1b[3J")?;
	Ok(0)
}

/// Rows and columns: the environment's, or the console's.
fn screen(host: &Host) -> Option<(u32, u32)> {
	let var = |name| host.var(name).and_then(|value| value.parse().ok()).filter(|&n: &u32| n > 0);
	if let (Some(rows), Some(columns)) = (var("LINES"), var("COLUMNS")) {
		return Some((rows, columns));
	}
	#[cfg(windows)]
	{
		use windows_sys::Win32::System::Console::{
			CONSOLE_SCREEN_BUFFER_INFO, GetConsoleScreenBufferInfo, GetStdHandle, STD_ERROR_HANDLE,
			STD_OUTPUT_HANDLE,
		};
		for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
			let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
			// SAFETY: `info` is writable; a handle that is no console fails.
			if unsafe { GetConsoleScreenBufferInfo(GetStdHandle(id), &raw mut info) } != 0 {
				let window = info.srWindow;
				let size = |low: i16, high: i16| u32::try_from(high - low + 1).unwrap_or(0);
				return Some((size(window.Top, window.Bottom), size(window.Left, window.Right)));
			}
		}
	}
	None
}

pub(super) fn tput(host: &mut Host, argv: &[String]) -> Run {
	let mut argv = argv;
	if let [option, _, rest @ ..] = argv
		&& option == "-T"
	{
		argv = rest;
	}
	let [name, parameters @ ..] = argv else {
		return Err(Fail { message: "usage: tput CAPABILITY [PARAMETER]...".into(), code: 2 });
	};
	let number = |at: usize| parameters.get(at).and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
	let color = |base: u32| match number(0) {
		n @ 0..=7 => format!("\x1b[{}m", base + n),
		n @ 8..=15 => format!("\x1b[{}m", base + 60 + n - 8),
		n => format!("\x1b[{};5;{n}m", base + 8),
	};
	let text = match name.as_str() {
		"cols" => format!("{}\n", screen(host).map_or(80, |(_, columns)| columns)),
		"lines" => format!("{}\n", screen(host).map_or(24, |(rows, _)| rows)),
		"colors" => "256\n".into(),
		"longname" => "xterm with 256 colors".into(),
		"setaf" | "setf" => color(30),
		"setab" | "setb" => color(40),
		"sgr0" => "\x1b(B\x1b[m".into(),
		"op" => "\x1b[39;49m".into(),
		"bold" => "\x1b[1m".into(),
		"dim" => "\x1b[2m".into(),
		"sitm" => "\x1b[3m".into(),
		"ritm" => "\x1b[23m".into(),
		"smul" => "\x1b[4m".into(),
		"rmul" => "\x1b[24m".into(),
		"blink" => "\x1b[5m".into(),
		"rev" | "smso" => "\x1b[7m".into(),
		"rmso" => "\x1b[27m".into(),
		"invis" => "\x1b[8m".into(),
		"clear" => "\x1b[H\x1b[2J\x1b[3J".into(),
		"reset" | "init" => "\x1bc".into(),
		"el" => "\x1b[K".into(),
		"el1" => "\x1b[1K".into(),
		"ed" => "\x1b[J".into(),
		"home" => "\x1b[H".into(),
		"cup" => format!("\x1b[{};{}H", number(0) + 1, number(1) + 1),
		"cuu1" => "\x1b[A".into(),
		"cud1" => "\n".into(),
		"cuu" => format!("\x1b[{}A", number(0)),
		"cud" => format!("\x1b[{}B", number(0)),
		"cuf" => format!("\x1b[{}C", number(0)),
		"cub" => format!("\x1b[{}D", number(0)),
		"hpa" => format!("\x1b[{}G", number(0) + 1),
		"sc" => "\x1b7".into(),
		"rc" => "\x1b8".into(),
		"civis" => "\x1b[?25l".into(),
		"cnorm" | "cvvis" => "\x1b[?12l\x1b[?25h".into(),
		"smcup" => "\x1b[?1049h".into(),
		"rmcup" => "\x1b[?1049l".into(),
		"cr" => "\r".into(),
		"bel" => "\x07".into(),
		_ => return Err(Fail { message: format!("unknown terminfo capability '{name}'"), code: 4 }),
	};
	host.stdout.write_all(text.as_bytes())?;
	Ok(0)
}

pub(super) fn tty(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "s", &[
		("silent", Takes::Nothing, 's'),
		("quiet", Takes::Nothing, 's'),
	])?;
	let is = host.stdin.file().is_terminal();
	if !args.has('s') {
		writeln!(host.stdout, "{}", if is { "/dev/tty" } else { "not a tty" })?;
	}
	Ok(i32::from(!is))
}

pub(super) fn stty(host: &mut Host, argv: &[String]) -> Run {
	if !host.stdin.file().is_terminal() {
		return Err(Fail::new("'standard input': Inappropriate ioctl for device"));
	}
	let (rows, columns) = screen(host).unwrap_or((24, 80));
	match argv.first().map(String::as_str) {
		Some("size") => writeln!(host.stdout, "{rows} {columns}")?,
		None | Some("-a" | "--all") => {
			writeln!(host.stdout, "speed 38400 baud; rows {rows}; columns {columns};")?;
		},
		// The console starts sane, and each program sets its own modes.
		Some("sane") => {},
		Some(setting) => return Err(Fail::new(format!("setting not supported here: '{setting}'"))),
	}
	Ok(0)
}

#[cfg(windows)]
pub(super) fn free(host: &mut Host, argv: &[String]) -> Run {
	use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

	let args = Args::parse(argv, "bkmghtw", &[
		("bytes", Takes::Nothing, 'b'),
		("kibi", Takes::Nothing, 'k'),
		("mebi", Takes::Nothing, 'm'),
		("gibi", Takes::Nothing, 'g'),
		("human", Takes::Nothing, 'h'),
		("total", Takes::Nothing, 't'),
		("wide", Takes::Nothing, 'w'),
	])?;
	let mut memory = MEMORYSTATUSEX {
		dwLength: size_of::<MEMORYSTATUSEX>() as u32,
		..MEMORYSTATUSEX::default()
	};
	// SAFETY: `memory` says its size.
	if unsafe { GlobalMemoryStatusEx(&raw mut memory) } == 0 {
		return Err(std::io::Error::last_os_error().into());
	}
	let show = |bytes: u64| {
		if args.has('h') {
			let (mut value, mut unit) = (bytes as f64, 0);
			while value >= 1024.0 && unit < 4 {
				value /= 1024.0;
				unit += 1;
			}
			let suffix = ["B", "Ki", "Mi", "Gi", "Ti"][unit];
			return if value < 10.0 && unit > 0 {
				format!("{value:.1}{suffix}")
			} else {
				format!("{value:.0}{suffix}")
			};
		}
		let shift = [('b', 0), ('m', 20), ('g', 30)].into_iter().find(|(letter, _)| args.has(*letter));
		(bytes >> shift.map_or(10, |(_, shift)| shift)).to_string()
	};
	let (total, available) = (memory.ullTotalPhys, memory.ullAvailPhys);
	let used = total - available;
	// The page file alone: Windows counts memory in with it.
	let swap = memory.ullTotalPageFile.saturating_sub(total);
	let swap_used =
		(memory.ullTotalPageFile - memory.ullAvailPageFile).saturating_sub(used).min(swap);
	writeln!(host.stdout, "               total        used        free      shared  buff/cache   available")?;
	let row = [total, used, available, 0, 0, available].map(|bytes| format!("{:>12}", show(bytes)));
	writeln!(host.stdout, "Mem:    {}", row.join(""))?;
	let row = [swap, swap_used, swap - swap_used].map(|bytes| format!("{:>12}", show(bytes)));
	writeln!(host.stdout, "Swap:   {}", row.join(""))?;
	if args.has('t') {
		let row = [total + swap, used + swap_used, available + swap - swap_used]
			.map(|bytes| format!("{:>12}", show(bytes)));
		writeln!(host.stdout, "Total:  {}", row.join(""))?;
	}
	Ok(0)
}

#[cfg(not(windows))]
pub(super) fn free(_host: &mut Host, _argv: &[String]) -> Run {
	Err(Fail::new("only on Windows"))
}

fn user(host: &Host) -> String {
	let named = ["USERNAME", "LOGNAME", "USER"].into_iter().find_map(|name| host.var(name));
	named.unwrap_or("user").to_owned()
}

/// The one group `ls -l` shows as well.
pub(super) fn groups(host: &mut Host, argv: &[String]) -> Run {
	if argv.is_empty() {
		writeln!(host.stdout, "None")?;
	}
	for name in argv {
		writeln!(host.stdout, "{name} : None")?;
	}
	Ok(0)
}

pub(super) fn logname(host: &mut Host, _argv: &[String]) -> Run {
	let name = user(host);
	writeln!(host.stdout, "{name}")?;
	Ok(0)
}

pub(super) fn who(host: &mut Host, _argv: &[String]) -> Run {
	let line = format!("{:<8} console", user(host));
	writeln!(host.stdout, "{line}")?;
	Ok(0)
}

pub(super) fn locale(host: &mut Host, argv: &[String]) -> Run {
	match argv.first().map(String::as_str) {
		Some("-a" | "--all-locales") => writeln!(host.stdout, "C\nC.UTF-8\nPOSIX\nen_US.utf8")?,
		Some("charmap") => writeln!(host.stdout, "UTF-8")?,
		Some(other) => return Err(Fail::new(format!("not supported here: {other}"))),
		None => {
			let lang = host.var("LANG").unwrap_or("").to_owned();
			let all = host.var("LC_ALL").unwrap_or("").to_owned();
			writeln!(host.stdout, "LANG={lang}")?;
			for name in ["LC_CTYPE", "LC_NUMERIC", "LC_TIME", "LC_COLLATE", "LC_MONETARY", "LC_MESSAGES"] {
				// In quotes when it only follows from the others.
				let value = match host.var(name).filter(|_| all.is_empty()) {
					Some(own) => own.to_owned(),
					None if !all.is_empty() => format!("\"{all}\""),
					None if !lang.is_empty() => format!("\"{lang}\""),
					None => "\"C\"".to_owned(),
				};
				writeln!(host.stdout, "{name}={value}")?;
			}
			writeln!(host.stdout, "LC_ALL={all}")?;
		},
	}
	Ok(0)
}

/// A process's name without `.exe`, lowercase.
fn plain_name(name: &str) -> String {
	let name = name.to_ascii_lowercase();
	name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

pub(super) fn killall(host: &mut Host, argv: &[String]) -> Run {
	// `-9`, `-KILL`, `-SIGKILL` before the options proper.
	let mut signal = 15;
	let mut rest = Vec::new();
	for arg in argv {
		match arg.strip_prefix('-').filter(|name| name.len() > 1 || name.parse::<i32>().is_ok()) {
			Some(name) if signal_number(name).is_some() => signal = signal_number(name).unwrap_or(15),
			_ => rest.push(arg.clone()),
		}
	}
	let args = Args::parse(&rest, "s:qvweI", &[
		("signal", Takes::Value, 's'),
		("quiet", Takes::Nothing, 'q'),
		("verbose", Takes::Nothing, 'v'),
		("wait", Takes::Nothing, 'w'),
		("exact", Takes::Nothing, 'e'),
		("ignore-case", Takes::Nothing, 'I'),
	])?;
	if let Some(name) = args.value('s') {
		signal = signal_number(name).ok_or_else(|| Fail::new(format!("{name}: unknown signal")))?;
	}
	if args.operands.is_empty() {
		return Err(Fail::new("no process name given"));
	}
	let own = std::process::id().cast_signed();
	for name in &args.operands {
		let wanted = plain_name(name);
		let found: Vec<ProcInfo> = ProcInfo::all()
			.into_iter()
			.filter(|process| process.pid() != own && plain_name(&process.command_name()) == wanted)
			.collect();
		if found.is_empty() {
			if args.has('q') {
				host.fail(1);
			} else {
				writeln!(host.stderr, "{name}: no process found")?;
				host.fail(1);
			}
		}
		for process in &found {
			if !process.signal(signal, None) {
				host.error(format!("{name}({}): not permitted", process.pid()), 1);
			} else if args.has('v') {
				writeln!(host.stderr, "Killed {name}({}) with signal {signal}", process.pid())?;
			}
		}
		while args.has('w') && !host.is_cancelled() {
			let alive = ProcInfo::all();
			if !found.iter().any(|old| {
				alive.iter().any(|new| new.pid() == old.pid() && new.start_time() == old.start_time())
			}) {
				break;
			}
			std::thread::sleep(std::time::Duration::from_millis(100));
		}
	}
	Ok(host.exit_code())
}

pub(super) fn pstree(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "apAnlU", &[
		("arguments", Takes::Nothing, 'a'),
		("show-pids", Takes::Nothing, 'p'),
		("ascii", Takes::Nothing, 'A'),
	])?;
	let processes = ProcInfo::all();
	let by_pid: HashMap<i32, &ProcInfo> = processes.iter().map(|p| (p.pid(), p)).collect();
	// A pid is used again: a parent younger than its child is not its own.
	let parent = |process: &ProcInfo| {
		let parent = by_pid.get(&process.ppid()?)?;
		let real = parent.pid() != process.pid() && parent.start_time() <= process.start_time();
		real.then(|| parent.pid())
	};
	let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
	let mut roots = Vec::new();
	for process in &processes {
		match parent(process) {
			Some(parent) => children.entry(parent).or_default().push(process.pid()),
			None => roots.push(process.pid()),
		}
	}
	if let Some(root) = args.operands.first() {
		let root: i32 = root.parse().map_err(|_| Fail::new(format!("{root}: not a process number")))?;
		if !by_pid.contains_key(&root) {
			return Err(Fail::new(format!("{root}: no such process")));
		}
		roots = vec![root];
	}
	roots.sort_unstable();
	let label = |pid: i32| {
		let process = by_pid[&pid];
		let mut label = process.command_name();
		if args.has('p') {
			label.push_str(&format!("({pid})"));
		}
		if args.has('a') {
			for arg in process.args().iter().skip(1) {
				label.push(' ');
				label.push_str(arg);
			}
		}
		label
	};
	let mut out = String::new();
	// Pid, what goes before its line, and whether it is its parent's last.
	let mut stack: Vec<(i32, String, Option<bool>)> =
		roots.into_iter().rev().map(|pid| (pid, String::new(), None)).collect();
	while let Some((pid, before, last)) = stack.pop() {
		let (branch, below) = match last {
			None => ("", ""),
			Some(false) => ("|-", "| "),
			Some(true) => ("`-", "  "),
		};
		out.push_str(&format!("{before}{branch}{}\n", label(pid)));
		let mut own = children.remove(&pid).unwrap_or_default();
		own.sort_unstable();
		let count = own.len();
		for (n, child) in own.into_iter().enumerate().rev() {
			stack.push((child, format!("{before}{below}"), Some(n + 1 == count)));
		}
	}
	host.stdout.write_all(out.as_bytes())?;
	Ok(0)
}
