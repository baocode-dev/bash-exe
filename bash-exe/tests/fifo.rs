//! FIFOs on Windows, between commands of one shell and between processes.

#![cfg(windows)]

use std::process::{Command, Stdio};

const BASH: &str = env!("CARGO_BIN_EXE_bash");

/// Runs `script` in an empty folder with a FIFO `ff`; what it prints. A
/// script that hangs is ended after 20 seconds.
fn run(script: &str) -> String {
	let dir = tempfile::tempdir().unwrap();
	let out = Command::new(BASH)
		.args(["-c", &format!("mkfifo ff && timeout 20 \"$BASH\" -c \"$1\" 2>&1"), "sh", script])
		.current_dir(dir.path())
		.stdin(Stdio::null())
		.output()
		.unwrap();
	String::from_utf8(out.stdout).unwrap()
}

#[test]
fn tools_tell_a_fifo_from_a_file() {
	let script = "[ -p ff ] && [ ! -f ff ] && echo p; ls -l ff | cut -c1; ls -F; find . -type p; \
	              stat -c %F ff; ln -s ff l; [ -p l ] && echo link; mkfifo ff; rm ff l; ls";
	assert_eq!(
		run(script),
		"p\np\nff|\n./ff\nfifo\nlink\nmkfifo: cannot create fifo 'ff': File exists\n"
	);
}

#[test]
fn each_end_waits_for_the_other() {
	assert_eq!(run("echo hi > ff & sleep 0.2; cat ff"), "hi\n");
	assert_eq!(run("{ sleep 0.2; echo hi > ff; } & cat < ff"), "hi\n");
	assert_eq!(run("timeout 0.3 cat ff; echo $?"), "124\n");
	assert_eq!(run("cat < ff & sleep 0.2; kill $!; wait $!; echo $?"), "143\n");
}

#[test]
fn an_external_program_has_either_end() {
	assert_eq!(run("seq 3 > ff & cmd //c findstr 2 < ff | tr -d '\\r'"), "2\n");
	assert_eq!(run("cmd //c echo hi > ff & cat ff | tr -d '\\r'"), "hi\n");
}

#[test]
fn nothing_is_lost_between_processes() {
	let script = "head -c 20000000 /dev/urandom > in; { \"$BASH\" -c 'cat in > ff' & }; cat ff | \
	              cmp - in && echo same";
	assert_eq!(run(script), "same\n");
}

#[test]
fn lines_of_many_writers_stay_whole() {
	let script = "{ for i in 1 2 3 4 5 6; do \"$BASH\" -c \"for j in {1..200}; do echo \
	              $i-\\$j-xxxxxxxx; done > ff\" & done; wait; } 9> ff & cat ff | sort -u | grep \
	              -cxE '[1-6]-[0-9]+-x{8}'";
	assert_eq!(run(script), "1200\n");
}

#[test]
fn one_descriptor_reads_what_it_writes() {
	let script = "exec 3<>ff; rm ff; echo one >&3; echo two >&3; read -u3 a; read -u3 b; echo $a \
	              $b; read -t 0.1 -u3 c || echo none";
	assert_eq!(run(script), "one two\nnone\n");
}

#[test]
fn an_open_reader_has_later_writers_too() {
	let script = "echo first > ff & exec 3<ff; cat <&3; echo end; echo late > ff; cat <&3; read \
	              -u3 x; echo $?";
	assert_eq!(run(script), "first\nend\nlate\n1\n");
	// A writer after the reader closed waits for the next one.
	assert_eq!(run("for i in 1 2 3 4 5; do echo $i > ff & cat ff; done"), "1\n2\n3\n4\n5\n");
}

#[test]
fn a_second_reader_is_refused() {
	assert_eq!(
		run("exec 3<>ff; cat ff; echo $?"),
		"cat: ff: another process is reading this FIFO\n1\n"
	);
}

#[test]
fn every_waiting_writer_gets_its_turn() {
	// More of them than a relay takes at once, in processes of their own.
	let script = "for i in {1..80}; do \"$BASH\" -c \"echo $i > ff\" & done; sleep 0.5; exec \
	              3<>ff; for i in {1..80}; do read -t 10 -u3 x && echo $x; done | sort -u | wc -l";
	assert_eq!(run(script), "80\n");
}

#[test]
fn a_killed_or_cancelled_writer_costs_the_others_nothing() {
	let script = "for i in 1 2 3 4 5 6; do \"$BASH\" -c \"echo $i > ff\" & p[i]=$!; done; sleep \
	              0.5; kill -9 ${p[1]} ${p[3]} ${p[5]}; timeout 0.2 bash -c 'echo no > ff'; exec \
	              3<>ff; for i in 1 2 3; do read -t 5 -u3 x && echo $x; done | sort | paste -sd' '";
	assert_eq!(run(script), "2 4 6\n");
}

#[test]
fn a_killed_reader_leaves_the_fifo_free() {
	let script = "\"$BASH\" -c 'exec 3<>ff; echo ready; sleep 20' > out & p=$!; until [ -s out ]; \
	              do sleep 0.05; done; kill -9 $p; echo hi > ff & cat ff";
	assert_eq!(run(script), "hi\n");
}

#[test]
fn the_next_reader_waits_for_the_one_that_closes() {
	let script = "\"$BASH\" -c 'exec 3<>ff; echo ready > out; sleep 0.4' & until [ -s out ]; do \
	              sleep 0.05; done; cat ff & sleep 0.6; echo hi > ff; wait";
	assert_eq!(run(script), "hi\n");
}

#[test]
fn readers_that_come_and_go_miss_no_writer() {
	let script = "for i in {1..60}; do \"$BASH\" -c \"echo $i > ff\" & done; : > out; until [ $(wc -l \
	              < out) = 60 ]; do timeout 5 cat ff >> out || break; done; sort -u out | wc -l";
	assert_eq!(run(script), "60\n");
}
