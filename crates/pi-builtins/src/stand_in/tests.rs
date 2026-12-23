//! What each stand-in answers, checked against the real tools' output.

use super::*;
use crate::host::{Utility, run_util};

/// Runs `U` as `line`, its name first (split at blanks; none in the arguments).
fn sh<U: Utility>(line: &str, stdin: &str, cwd: &std::path::Path) -> (i32, String) {
	let argv: Vec<&str> = line.split(' ').skip(1).collect();
	let (code, capture) = run_util::<U>(&argv, stdin, cwd);
	(code, capture.out())
}

fn dir() -> tempfile::TempDir {
	tempfile::tempdir().expect("temp dir")
}

#[test]
fn options_as_getopt_takes_them() {
	let argv = ["-ab1", "x", "--long=2", "-c", "3", "--", "-y"].map(str::to_owned);
	let args = Args::parse(&argv, "ab::c:", &[("long", Takes::Value, 'l')]).ok().expect("parses");
	assert_eq!(args.operands, ["x", "-y"]);
	let values = ['b', 'l', 'c'].map(|letter| args.value(letter));
	assert_eq!(values, [Some("1"), Some("2"), Some("3")]);
	assert!(args.has('a'));
	for bad in ["-z", "--nope", "--lon", "-c"] {
		let parsed = Args::parse(&[bad.to_owned()], "c:", &[("long", Takes::Value, 'l')]);
		assert!(parsed.is_err(), "{bad}");
	}
}

#[test]
fn compressors_undo_themselves() {
	let dir = dir();
	let text = "line\n".repeat(5000);
	std::fs::write(dir.path().join("f"), &text).unwrap();
	assert_eq!(sh::<Gzip>("gzip f", "", dir.path()).0, 0);
	assert!(!dir.path().join("f").exists());
	assert_eq!(sh::<Zcat>("zcat f.gz", "", dir.path()), (0, text.clone()));
	assert_eq!(sh::<Gunzip>("gunzip f.gz", "", dir.path()).0, 0);
	assert_eq!(sh::<Bzip2>("bzip2 -k f", "", dir.path()).0, 0);
	assert_eq!(sh::<Bzcat>("bzcat f.bz2", "", dir.path()), (0, text.clone()));
	assert_eq!(sh::<Xz>("xz -k f", "", dir.path()).0, 0);
	assert_eq!(sh::<Xzcat>("xzcat f.xz", "", dir.path()), (0, text));
	assert_eq!(sh::<Gzip>("gzip -d f", "", dir.path()).0, 2, "no known suffix: a warning");
}

#[test]
fn zstd_keeps_its_input_and_takes_levels() {
	let dir = dir();
	let text = "line\n".repeat(5000);
	std::fs::write(dir.path().join("f"), &text).unwrap();
	assert_eq!(sh::<Zstd>("zstd -q19 f", "", dir.path()).0, 0);
	assert!(dir.path().join("f").exists());
	assert_eq!(sh::<Zstdcat>("zstdcat f.zst", "", dir.path()), (0, text.clone()));
	assert_eq!(sh::<Zstd>("zstd f", "", dir.path()).0, 1, "never over a file there");
	assert_eq!(sh::<Unzstd>("unzstd --rm f.zst -o g", "", dir.path()).0, 0);
	assert_eq!(std::fs::read_to_string(dir.path().join("g")).unwrap(), text);
	assert!(!dir.path().join("f.zst").exists());
	assert_eq!(sh::<Zstd>("zstd -D d f", "", dir.path()).0, 1, "an unknown option");
}

#[test]
fn envsubst_replaces_plain_names_only() {
	let here = dir();
	let text = "$ $1 ${A:-x} ${A $$ $NO_SUCH_NAME.";
	assert_eq!(sh::<Envsubst>("envsubst", text, here.path()), (0, "$ $1 ${A:-x} ${A $$ .".into()));
	assert_eq!(sh::<Envsubst>("envsubst $B", text, here.path()), (0, text.into()));
	assert_eq!(sh::<Envsubst>("envsubst -v $A${B}", "", here.path()), (0, "A\nB\n".into()));
}

#[test]
fn flock_says_what_is_wrong() {
	let here = dir();
	for (line, status) in [("flock 99", 65), ("flock", 64), ("flock x", 64), ("flock -w x 9", 64), ("flock no/l true", 66)] {
		assert_eq!(sh::<Flock>(line, "", here.path()).0, status, "{line}");
	}
}

#[test]
fn a_failed_compressor_leaves_the_files_there() {
	let dir = dir();
	let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
	std::fs::write(dir.path().join("f"), "good").unwrap();
	std::fs::write(dir.path().join("f.gz"), "junk").unwrap();
	assert_eq!(sh::<Gzip>("gzip -df f.gz", "", dir.path()).0, 1);
	assert_eq!((read("f"), read("f.gz")), ("good".into(), "junk".into()));
	for line in ["gzip -f -S  f", "gzip -df -S  f"] {
		assert_eq!(sh::<Gzip>(line, "", dir.path()).0, 1, "{line}");
		assert_eq!(read("f"), "good");
	}
}

#[test]
fn zip_never_takes_itself_in() {
	let dir = dir();
	std::fs::write(dir.path().join("f"), "x").unwrap();
	assert_eq!(sh::<Zip>("zip -q a.zip f", "", dir.path()).0, 0);
	assert_eq!(sh::<Zip>("zip -qrm a.zip ./", "", dir.path()).0, 0);
	assert!(!dir.path().join("f").exists());
	assert_eq!(sh::<Unzip>("unzip -Z1 a.zip", "", dir.path()), (0, "f\n".into()));
}

#[test]
fn patch_stays_in_its_folder() {
	let dir = dir();
	std::fs::create_dir(dir.path().join("in")).unwrap();
	std::fs::write(dir.path().join("in/f"), "a\n").unwrap();
	let outside = dir.path().join("evil").to_string_lossy().replace('\\', "/");
	for name in ["../evil", outside.as_str()] {
		let new = format!("--- /dev/null\n+++ {name}\n@@ -0,0 +1 @@\n+x\n");
		let moved = format!("rename from f\nrename to {name}\n");
		for diff in [new, moved] {
			let (code, _) = sh::<Patch>("patch -p0", &diff, &dir.path().join("in"));
			assert_eq!(code, 2, "{diff}");
			assert!(!dir.path().join("evil").exists(), "{diff}");
		}
	}
}

#[test]
fn unzip_stays_in_its_folder() {
	use ::zip::write::SimpleFileOptions;
	let dir = dir();
	let file = std::fs::File::create(dir.path().join("e.zip")).unwrap();
	let mut writer = ::zip::ZipWriter::new(file);
	for name in ["../evil", "C:/evil", "/evil", "ok"] {
		writer.start_file(name, SimpleFileOptions::default()).unwrap();
		writer.write_all(b"x").unwrap();
	}
	writer.finish().unwrap();
	std::fs::create_dir(dir.path().join("in")).unwrap();
	sh::<Unzip>("unzip -q ../e.zip", "", &dir.path().join("in"));
	assert!(dir.path().join("in/ok").exists());
	assert!(!dir.path().join("evil").exists());
	assert!(!std::path::Path::new("C:/evil").exists());
}

#[test]
fn numbers() {
	let here = dir();
	for (program, answer) in [
		("2^64\n", "18446744073709551616\n"),
		("scale=3; 1/3\n", ".333\n"),
		("obase=16; 255\n", "FF\n"),
		("define f(x) { return x*x; }\nf(12)\n", "144\n"),
	] {
		assert_eq!(sh::<Bc>("bc", program, here.path()), (0, answer.into()), "{program}");
	}
	assert_eq!(sh::<Expr>("expr 2 + 3 * 4", "", here.path()), (0, "14\n".into()));
	assert_eq!(sh::<Expr>("expr 1 - 1", "", here.path()), (1, "0\n".into()));
	assert_eq!(sh::<Expr>(r"expr v1.2 : v\(.*\)", "", here.path()), (0, "1.2\n".into()));
	assert_eq!(sh::<Factor>("factor 360", "", here.path()), (0, "360: 2 2 2 3 3 5\n".into()));
	assert_eq!(sh::<Numfmt>("numfmt --to=iec 1536", "", here.path()), (0, "1.5K\n".into()));
}

const DIFF: &str = "--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n";

#[test]
fn patch_applies_undoes_and_refuses() {
	let dir = dir();
	let file = dir.path().join("f");
	std::fs::write(&file, "0\na\nb\nc\n").unwrap();
	assert_eq!(sh::<Patch>("patch -p1", DIFF, dir.path()).0, 0);
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "0\na\nB\nc\n");
	assert_eq!(sh::<Patch>("patch -p1 -R", DIFF, dir.path()).0, 0);
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "0\na\nb\nc\n");
	std::fs::write(&file, "other\n").unwrap();
	assert_eq!(sh::<Patch>("patch -p1", DIFF, dir.path()).0, 1);
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "other\n");
	assert!(dir.path().join("f.rej").exists());
}

#[test]
fn patch_keeps_the_files_own_line_ends() {
	let dir = dir();
	let file = dir.path().join("f");
	std::fs::write(&file, "a\r\nb\r\nc\r\n").unwrap();
	assert_eq!(sh::<Patch>("patch -p1", DIFF, dir.path()).0, 0);
	assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\r\nB\r\nc\r\n");
}

#[test]
fn dumps_and_back() {
	let here = dir();
	let line = "00000000: 6869 0a                                  hi.\n";
	assert_eq!(sh::<Xxd>("xxd", "hi\n", here.path()), (0, line.into()));
	assert_eq!(sh::<Xxd>("xxd -r", line, here.path()), (0, "hi\n".into()));
	let canonical = format!("00000000  68 69 0a{}|hi.|\n00000003\n", " ".repeat(42));
	assert_eq!(sh::<Hexdump>("hexdump -C", "hi\n", here.path()), (0, canonical));
}

#[test]
fn files_named_by_content() {
	let dir = dir();
	for (data, kind) in [
		(&b"text\n"[..], "ASCII text"),
		(b"a\r\n", "ASCII text, with CRLF line terminators"),
		(b"#!/bin/sh\n", "POSIX shell script, ASCII text executable"),
		(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR\0\0\0\x10\0\0\0\x20\x08\x06\0\0\0", "PNG image data, 16 x 32, 8-bit/color RGBA, non-interlaced"),
		(b"", "empty"),
		(b"\x00\x01\x02\x03", "data"),
	] {
		std::fs::write(dir.path().join("f"), data).unwrap();
		assert_eq!(sh::<FileType>("file -b f", "", dir.path()), (0, format!("{kind}\n")));
	}
}

#[test]
fn text_tools() {
	let dir = dir();
	assert_eq!(sh::<Column>("column -t", "a bb\ncc d\n", dir.path()), (0, "a   bb\ncc  d\n".into()));
	assert_eq!(sh::<Tsort>("tsort", "a b b c", dir.path()), (0, "a\nb\nc\n".into()));
	assert_eq!(sh::<Dos2unix>("dos2unix", "a\r\nb\r\n", dir.path()), (0, "a\nb\n".into()));
	assert_eq!(sh::<Unix2dos>("unix2dos", "a\nb\r\n", dir.path()), (0, "a\r\nb\r\n".into()));
	std::fs::write(dir.path().join("g"), b"\xc4\xe3\xba\xc3").unwrap();
	assert_eq!(sh::<Iconv>("iconv -f GBK -t UTF-8 g", "", dir.path()), (0, "你好".into()));
	std::fs::write(dir.path().join("l"), "a 1\nb 2\n").unwrap();
	std::fs::write(dir.path().join("r"), "b x\nc y\n").unwrap();
	assert_eq!(sh::<Join>("join -a1 l r", "", dir.path()), (0, "a 1\nb 2 x\n".into()));
	let mut lines: Vec<String> = sh::<Shuf>("shuf -i 1-9", "", dir.path()).1.lines().map(str::to_owned).collect();
	lines.sort_unstable();
	assert_eq!(lines.concat(), "123456789");
}

#[test]
fn split_and_its_pieces() {
	let dir = dir();
	assert_eq!(sh::<Split>("split -l 2 - p", "1\n2\n3\n", dir.path()).0, 0);
	assert_eq!(std::fs::read_to_string(dir.path().join("paa")).unwrap(), "1\n2\n");
	assert_eq!(std::fs::read_to_string(dir.path().join("pab")).unwrap(), "3\n");
	std::fs::write(dir.path().join("f"), "1\n2\n3\n").unwrap();
	assert_eq!(sh::<Csplit>("csplit f /2/", "", dir.path()), (0, "2\n4\n".into()));
}

#[test]
fn getopt_orders_and_quotes() {
	let here = dir();
	let answer = " -a --beta '2' -- 'x' 'y'\n";
	let line = "getopt -o a -l beta: -- x -a --beta=2 y";
	assert_eq!(sh::<Getopt>(line, "", here.path()), (0, answer.into()));
	assert_eq!(sh::<Getopt>("getopt -o a -- -z", "", here.path()).0, 1);
}

#[test]
fn unknown_options_are_refused_by_name() {
	let here = dir();
	let (code, capture) = run_util::<Gzip>(&["--frobnicate"], "", here.path());
	assert_eq!(code, 1);
	assert!(capture.err().contains("--frobnicate"), "{}", capture.err());
}
