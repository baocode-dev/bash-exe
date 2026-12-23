//! POSIX matching over the `regex` crate: of the matches at the leftmost
//! position, the longest.
//!
//! The `regex` crate takes the first alternative that matches (`foo|foobar`
//! finds `foo` in `foobar`). The leftmost start is the same under both rules,
//! so a match is found with `regex` and then extended by an anchored
//! `MatchKind::All` lazy DFA search from its start, whose last match is the
//! longest one.

use std::cell::OnceCell;

use parking_lot::Mutex;
use regex::bytes::{Captures, Regex};
use regex_automata::{
	Anchored, Input, MatchKind,
	dfa::onepass,
	hybrid::dfa::{Cache, DFA},
	nfa::thompson,
	util::syntax,
};

/// Start and end of a match or group.
pub(crate) type Span = (usize, usize);

/// Extends a leftmost match to the longest.
#[derive(Debug)]
pub(crate) struct Longest {
	dfa:   DFA,
	cache: Mutex<Cache>,
}

impl Longest {
	/// For `pattern`, in the `regex` crate's syntax under `config`; `None`
	/// when its first match is the longest anyway.
	pub fn new(pattern: &str, config: syntax::Config) -> Option<Self> {
		// One repetition is greedy, and everything after it has one length.
		let repeats = pattern.bytes().filter(|b| matches!(b, b'*' | b'+' | b'?' | b'{')).count();
		if !pattern.contains('|') && (repeats < 2 || has_one_way(pattern, config)) {
			return None;
		}
		let dfa = DFA::builder()
			.configure(DFA::config().match_kind(MatchKind::All))
			.syntax(config.utf8(false))
			.thompson(thompson::Config::new().utf8(false))
			.build(pattern)
			.ok()?;
		let cache = Mutex::new(dfa.create_cache());
		Some(Self { dfa, cache })
	}

	/// Where the longest match that starts at `found.0` ends, at `limit` at
	/// most; `found` is a match there.
	pub fn end(&self, hay: &[u8], found: Span, limit: usize) -> usize {
		if found.0 > limit {
			return found.1;
		}
		let input = Input::new(hay).range(found.0..limit).anchored(Anchored::Yes);
		match self.dfa.try_search_fwd(&mut self.cache.lock(), &input) {
			Ok(Some(half)) => found.1.max(half.offset()),
			_ => found.1,
		}
	}
}

/// Whether any text can match `pattern`, which has no alternation, in one way
/// at most (`[a-z]+ [a-z]+`). Greedy as it is, its first match is then the
/// longest.
fn has_one_way(pattern: &str, config: syntax::Config) -> bool {
	let lazy = ["*?", "+?", "??", "}?"].iter().any(|mark| pattern.contains(mark));
	!lazy
		&& onepass::DFA::builder()
			.configure(onepass::Config::new().match_kind(MatchKind::All).size_limit(Some(1 << 20)))
			.syntax(config.utf8(false))
			.thompson(thompson::Config::new().utf8(false))
			.build(pattern)
			.is_ok()
}

/// A compiled regular expression without back-references.
#[derive(Debug)]
pub(crate) struct PosixRegex {
	re:      Regex,
	longest: Option<Longest>,
	/// The regex made to match up to the end, for the groups of a match that
	/// is not the first one.
	to_end:  OnceCell<Option<Regex>>,
}

impl PosixRegex {
	/// Compiles `pattern`, in the `regex` crate's syntax.
	pub fn new(pattern: &str) -> Result<Self, regex::Error> {
		Ok(Self {
			re:      Regex::new(pattern)?,
			longest: Longest::new(pattern, syntax::Config::new()),
			to_end:  OnceCell::new(),
		})
	}

	pub fn is_match(&self, hay: &[u8]) -> bool {
		self.re.is_match(hay)
	}

	/// The number of groups, the whole match being one.
	pub fn captures_len(&self) -> usize {
		self.re.captures_len()
	}

	/// The match that starts at or after `start`.
	pub fn find_at(&self, hay: &[u8], start: usize) -> Option<Span> {
		let found = self.re.find_at(hay, start)?;
		let found = (found.start(), found.end());
		Some(match &self.longest {
			Some(longest) => (found.0, longest.end(hay, found, hay.len())),
			None => found,
		})
	}

	/// What each group matched within `found`, a match [`Self::find_at`] gave
	/// (group 0).
	pub fn groups(&self, hay: &[u8], found: Span) -> Vec<Option<Span>> {
		let whole = |caps: &Captures<'_>| caps.get(0).is_some_and(|m| (m.start(), m.end()) == found);
		let caps = self.re.captures_at(hay, found.0).filter(whole).or_else(|| {
			// The longest match took other branches than the first one.
			let to_end = self
				.to_end
				.get_or_init(|| Regex::new(&format!(r"(?:{})\z", self.re.as_str())).ok());
			to_end.as_ref()?.captures_at(&hay[..found.1], found.0).filter(whole)
		});
		let Some(caps) = caps else {
			let mut groups = vec![None; self.captures_len()];
			groups[0] = Some(found);
			return groups;
		};
		spans(&caps)
	}

	/// The groups of the match that starts at or after `start`.
	pub fn captures_at(&self, hay: &[u8], start: usize) -> Option<Vec<Option<Span>>> {
		if self.longest.is_none() {
			return self.re.captures_at(hay, start).map(|caps| spans(&caps));
		}
		self.find_at(hay, start).map(|found| self.groups(hay, found))
	}

	/// The groups of each match in turn. An empty match right after another
	/// match is none.
	pub fn captures_iter<'t>(&'t self, hay: &'t [u8]) -> impl Iterator<Item = Vec<Option<Span>>> + 't {
		let (mut at, mut last) = (0, None);
		std::iter::from_fn(move || {
			while at <= hay.len() {
				let groups = self.captures_at(hay, at)?;
				let (start, end) = groups[0]?;
				at = end;
				if start == end {
					// On to the next character.
					at += 1;
					while hay.get(at).is_some_and(|b| b & 0xc0 == 0x80) {
						at += 1;
					}
					if last == Some(end) {
						continue;
					}
				}
				last = Some(end);
				return Some(groups);
			}
			None
		})
	}
}

fn spans(caps: &Captures<'_>) -> Vec<Option<Span>> {
	caps.iter().map(|group| group.map(|m| (m.start(), m.end()))).collect()
}

#[cfg(test)]
mod tests {
	use super::*;

	fn all(pattern: &str, hay: &str) -> Vec<Span> {
		let re = PosixRegex::new(pattern).unwrap();
		re.captures_iter(hay.as_bytes()).map(|groups| groups[0].unwrap()).collect()
	}

	#[test]
	fn the_longest_match_wins() {
		assert_eq!(all("foo|foobar", "a foobar"), [(2, 8)]);
		assert_eq!(all("a*(ab)?", "aab"), [(0, 3)]);
		assert_eq!(all("a+", "aa a"), [(0, 2), (3, 4)]);
		let re = PosixRegex::new("(a|ab)(c|bcd)?").unwrap();
		assert_eq!(re.captures_at(b"abcd", 0).unwrap(), [Some((0, 4)), Some((0, 1)), Some((1, 4))]);
	}

	#[test]
	fn only_patterns_that_match_in_one_way_skip_the_search_for_the_longest() {
		let skips = |pattern| Longest::new(pattern, syntax::Config::new()).is_none();
		for pattern in ["([a-z]+) ([a-z]+)", "a*b*", "(ab)*c?", "^ *x+$"] {
			assert!(skips(pattern), "{pattern}");
		}
		for pattern in ["a*(ab)?", "(a?)(ab)?", "a+?b*", "a|ab", "(a*)(a|b)*"] {
			assert!(!skips(pattern), "{pattern}");
		}
	}

	#[test]
	fn an_empty_match_after_a_match_is_none() {
		assert_eq!(all("a*", "baac"), [(0, 0), (1, 3), (4, 4)]);
		assert_eq!(all("x*", "é"), [(0, 0), (2, 2)]);
	}
}
