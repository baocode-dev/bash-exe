//! GNU's file modes where uucore has no parser for them: Windows.

/// `mode` (GNU's `[ugoa]*([-+=]([rwxXst]*|[ugo]))+` clauses, or an octal
/// number) applied to the permission bits `old` of a file (a directory with
/// `dir`); `None` for a mode that is not one. Without `ugoa` a clause is
/// for all, the umask aside.
pub(crate) fn apply(mode: &str, old: u32, dir: bool) -> Option<u32> {
	if !mode.is_empty() && mode.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
		return u32::from_str_radix(mode, 8).ok().filter(|m| *m <= 0o7777);
	}
	let mut bits = old;
	for clause in mode.split(',') {
		let who_end = clause
			.find(|c: char| !"ugoa".contains(c))
			.unwrap_or(clause.len());
		let mut who = clause[..who_end]
			.chars()
			.map(|c| match c {
				'u' => 0o4700,
				'g' => 0o2070,
				'o' => 0o1007,
				_ => 0o7777,
			})
			.fold(0, |all, one| all | one);
		if who == 0 {
			who = 0o7777;
		}
		let mut rest = &clause[who_end..];
		if rest.is_empty() {
			return None;
		}
		while let Some(op) = rest.chars().next() {
			if !"+-=".contains(op) {
				return None;
			}
			rest = &rest[1..];
			let end = rest.find(|c: char| "+-=".contains(c)).unwrap_or(rest.len());
			let (perms, next) = rest.split_at(end);
			rest = next;
			let mut given = 0;
			for c in perms.chars() {
				given |= match c {
					'r' => 0o444,
					'w' => 0o222,
					'x' => 0o111,
					'X' if dir || bits & 0o111 != 0 => 0o111,
					'X' => 0,
					's' => 0o6000,
					't' => 0o1000,
					'u' => (bits >> 6 & 7) * 0o111,
					'g' => (bits >> 3 & 7) * 0o111,
					'o' => (bits & 7) * 0o111,
					_ => return None,
				};
			}
			let given = given & who;
			bits = match op {
				'+' => bits | given,
				'-' => bits & !given,
				_ => (bits & !who) | given,
			};
		}
	}
	Some(bits)
}
