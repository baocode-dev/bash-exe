//! The files of `/proc` there are on Windows.

#![cfg(windows)]

use std::process::Command;

const BASH: &str = env!("CARGO_BIN_EXE_bash");

fn run(script: &str) -> String {
	let out = Command::new(BASH)
		.args(["-c", &format!("{{ {script}\n}} 2>&1"), "sh"])
		.output()
		.unwrap();
	String::from_utf8(out.stdout).unwrap()
}

#[test]
fn the_machine_is_described() {
	assert_eq!(run("[ $(grep -c ^processor /proc/cpuinfo) = $(nproc) ] && echo same"), "same\n");
	let total = "free | awk '/^Mem/{print $2}'; awk '/^MemTotal/{print $2}' /proc/meminfo";
	let total = run(total);
	let (tool, file) = total.trim().split_once('\n').unwrap();
	assert_eq!(tool, file);
	assert_eq!(run("read up idle < /proc/uptime; [ ${up%.*} -gt 0 ] && echo up"), "up\n");
	assert_eq!(run("read -r name _ < /proc/version; echo ${name%%_*}"), "MINGW64\n");
}

#[test]
fn the_shell_is_described() {
	assert_eq!(run("[ /proc/self/exe -ef \"$BASH\" ] && echo same"), "same\n");
	assert_eq!(run("[ \"$(readlink -f /proc/self/exe)\" -ef \"$BASH\" ] && echo same"), "same\n");
	let script = r#"A=1 "$BASH" -c 'tr "\0" "\n" < /proc/self/environ | grep ^A=
tr "\0" "\n" < /proc/self/cmdline | tail -n 2' sh x"#;
	assert_eq!(run(script), "A=1\nsh\nx\n");
}

#[test]
fn they_are_read_only_files() {
	let tests = "for t in '-e /proc' '-d /proc/self' '-f /proc/uptime' '-r /proc/meminfo' '-L \
	             /proc/self/exe' '-w /proc/version' '-e /proc/nope'; do [ $t ] && echo yes || echo \
	             no; done";
	assert_eq!(run(tests), "yes\nyes\nyes\nyes\nyes\nno\nno\n");
	assert_eq!(
		run("echo /proc/m* /proc/self/e*"),
		"/proc/meminfo /proc/self/environ /proc/self/exe\n"
	);
	assert_eq!(run("ls /proc | tr '\\n' ' '"), "cpuinfo meminfo self uptime version ");
	assert!(run("echo x > /proc/version").ends_with("/proc/version: Permission denied\n"));
	assert_eq!(run("cat /proc/nope"), "cat: /proc/nope: No such file or directory\n");
	assert_eq!(run("findstr MemTotal < /proc/meminfo | wc -l"), "1\n");
}
