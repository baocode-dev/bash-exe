//! `bc`, `expr`, `factor` and `numfmt`.

use std::{
	collections::HashMap,
	io::{BufRead as _, BufReader, Write},
	rc::Rc,
};

use num_bigint::{BigInt, Sign};
use num_traits::{One as _, Signed as _, ToPrimitive as _, Zero as _};

use super::{Args, Fail, Run, Takes, open};
use crate::{
	bre::{Backrefs, bre_to_ere},
	host::Host,
};

fn ten_to(power: usize) -> BigInt {
	BigInt::from(10).pow(u32::try_from(power).unwrap_or(u32::MAX))
}

// ── bc ──────────────────────────────────────────────────────────────────────

/// A decimal: `digits / 10^scale`.
#[derive(Clone, Debug)]
struct Num {
	digits: BigInt,
	scale:  usize,
}

impl Num {
	fn int(value: impl Into<BigInt>) -> Self {
		Self { digits: value.into(), scale: 0 }
	}

	/// With `scale` digits after the point, the rest cut off.
	fn at(&self, scale: usize) -> Self {
		let digits = if scale >= self.scale {
			&self.digits * ten_to(scale - self.scale)
		} else {
			&self.digits / ten_to(self.scale - scale)
		};
		Self { digits, scale }
	}

	fn add(&self, other: &Self) -> Self {
		let scale = self.scale.max(other.scale);
		Self { digits: self.at(scale).digits + other.at(scale).digits, scale }
	}

	fn neg(&self) -> Self {
		Self { digits: -&self.digits, scale: self.scale }
	}

	fn sub(&self, other: &Self) -> Self {
		self.add(&other.neg())
	}

	fn mul(&self, other: &Self, scale: usize) -> Self {
		let full = self.scale + other.scale;
		Self { digits: &self.digits * &other.digits, scale: full }
			.at(full.min(scale.max(self.scale).max(other.scale)))
	}

	fn div(&self, other: &Self, scale: usize) -> Result<Self, String> {
		if other.digits.is_zero() {
			return Err("Divide by zero".into());
		}
		let digits = &self.digits * ten_to(scale + other.scale) / (&other.digits * ten_to(self.scale));
		Ok(Self { digits, scale })
	}

	fn rem(&self, other: &Self, scale: usize) -> Result<Self, String> {
		let quotient = self.div(other, scale)?;
		let full = self.scale.max(scale + other.scale);
		let product =
			Self { digits: quotient.digits * &other.digits, scale: quotient.scale + other.scale };
		Ok(self.sub(&product).at(full))
	}

	fn pow(&self, power: &Self, scale: usize) -> Result<Self, String> {
		let power = power.at(0).digits.to_i64().filter(|p| p.unsigned_abs() < 1_000_000);
		let power = power.ok_or("exponent too large in raise")?;
		let times = power.unsigned_abs() as usize;
		let full = Self { digits: self.digits.pow(times as u32), scale: self.scale * times };
		if power < 0 {
			Self::int(1).div(&full, scale)
		} else {
			let keep = full.scale.min(scale.max(self.scale));
			Ok(full.at(keep))
		}
	}

	fn sqrt(&self, scale: usize) -> Result<Self, String> {
		if self.digits.is_negative() {
			return Err("Square root of a negative number".into());
		}
		let scale = scale.max(self.scale);
		Ok(Self { digits: self.at(scale * 2).digits.sqrt(), scale })
	}

	fn is_zero(&self) -> bool {
		self.digits.is_zero()
	}

	fn less(&self, other: &Self) -> std::cmp::Ordering {
		self.sub(other).digits.cmp(&BigInt::zero())
	}

	/// In base `base`, as bc prints it: no zero before the point.
	fn show(&self, base: u32) -> String {
		if self.is_zero() {
			return "0".into();
		}
		let sign = if self.digits.is_negative() { "-" } else { "" };
		let unit = ten_to(self.scale);
		let magnitude = self.digits.abs();
		let (whole, mut part) = (&magnitude / &unit, &magnitude % &unit);
		let whole = if whole.is_zero() { String::new() } else { in_base(&whole, base) };
		let mut text = format!("{sign}{whole}");
		if self.scale > 0 {
			text.push('.');
			if base == 10 {
				text.push_str(&format!("{part:0>width$}", part = part.to_string(), width = self.scale));
			} else {
				let mut reached = BigInt::one();
				while reached < unit {
					reached *= base;
					part *= base;
					text.push_str(&digit(&(&part / &unit), base));
					part %= &unit;
				}
			}
		}
		text
	}
}

fn digit(value: &BigInt, base: u32) -> String {
	let value = value.to_u32().unwrap_or(0);
	if base <= 16 {
		char::from_digit(value, 16).unwrap_or('0').to_ascii_uppercase().to_string()
	} else {
		format!(" {value:0width$}", width = (base - 1).to_string().len())
	}
}

fn in_base(value: &BigInt, base: u32) -> String {
	if base <= 16 {
		return value.to_str_radix(base).to_uppercase();
	}
	let mut value = value.clone();
	let mut digits = Vec::new();
	while !value.is_zero() {
		digits.push(digit(&(&value % base), base));
		value /= base;
	}
	digits.reverse();
	digits.concat()
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
	Number(String),
	Name(String),
	Text(String),
	Sign(&'static str),
	Line,
}

fn tokens(source: &str) -> Result<Vec<Token>, String> {
	const SIGNS: [&str; 34] = [
		"^=", "*=", "/=", "%=", "+=", "-=", "==", "<=", ">=", "!=", "&&", "||", "++", "--", "^", "*",
		"/", "%", "+", "-", "=", "<", ">", "!", "(", ")", "{", "}", "[", "]", ";", ",", "**", "&",
	];
	let mut out = Vec::new();
	let mut rest = source;
	while let Some(c) = rest.chars().next() {
		if c == '\n' {
			out.push(Token::Line);
			rest = &rest[1..];
		} else if c.is_whitespace() {
			rest = &rest[c.len_utf8()..];
		} else if let Some(after) = rest.strip_prefix("\\\r\n").or_else(|| rest.strip_prefix("\\\n")) {
			rest = after;
		} else if let Some(comment) = rest.strip_prefix("/*") {
			rest = comment.split_once("*/").ok_or("unterminated comment")?.1;
		} else if c == '#' {
			rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
		} else if let Some(text) = rest.strip_prefix('"') {
			let (text, after) = text.split_once('"').ok_or("unterminated string")?;
			out.push(Token::Text(text.into()));
			rest = after;
		} else if c.is_ascii_digit() || c == '.' || ('A'..='F').contains(&c) {
			let end = rest
				.find(|c: char| !(c.is_ascii_digit() || c == '.' || ('A'..='F').contains(&c)))
				.unwrap_or(rest.len());
			out.push(Token::Number(rest[..end].into()));
			rest = &rest[end..];
		} else if c.is_ascii_lowercase() {
			let end = rest
				.find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'))
				.unwrap_or(rest.len());
			out.push(Token::Name(rest[..end].into()));
			rest = &rest[end..];
		} else if let Some(sign) = SIGNS.iter().find(|sign| rest.starts_with(**sign)) {
			out.push(Token::Sign(sign));
			rest = &rest[sign.len()..];
		} else {
			return Err(format!("illegal character: {c}"));
		}
	}
	out.push(Token::Line);
	Ok(out)
}

#[derive(Debug)]
enum Expr {
	Number(String),
	Var(String),
	Element(String, Box<Expr>),
	Call(String, Vec<Expr>),
	Unary(&'static str, Box<Expr>),
	Binary(&'static str, Box<Expr>, Box<Expr>),
	/// Target, operator, value.
	Assign(Box<Expr>, &'static str, Box<Expr>),
	/// Target, step, and whether the value is the one before.
	Step(Box<Expr>, i32, bool),
	/// In parentheses: an assignment inside is printed.
	Group(Box<Expr>),
}

#[derive(Debug)]
enum Stmt {
	Expr(Expr),
	Text(String),
	Print(Vec<Result<Expr, String>>),
	If(Expr, Box<Stmt>, Option<Box<Stmt>>),
	While(Expr, Box<Stmt>),
	For(Option<Expr>, Option<Expr>, Option<Expr>, Box<Stmt>),
	Block(Vec<Stmt>),
	Define(String, Rc<Function>),
	Return(Option<Expr>),
	Break,
	Continue,
	Quit,
}

#[derive(Debug)]
struct Function {
	parameters: Vec<String>,
	autos:      Vec<String>,
	body:       Stmt,
}

struct Parser {
	tokens: Vec<Token>,
	at:     usize,
}

type Parsed<T> = Result<T, String>;

impl Parser {
	fn peek(&self) -> &Token {
		self.tokens.get(self.at).unwrap_or(&Token::Line)
	}

	fn done(&self) -> bool {
		self.at >= self.tokens.len()
	}

	fn is(&self, sign: &str) -> bool {
		matches!(self.peek(), Token::Sign(s) if *s == sign)
	}

	fn eat(&mut self, sign: &str) -> bool {
		let found = self.is(sign);
		self.at += usize::from(found);
		found
	}

	fn need(&mut self, sign: &str) -> Parsed<()> {
		if self.eat(sign) { Ok(()) } else { Err("syntax error".into()) }
	}

	fn word(&mut self, word: &str) -> bool {
		let found = matches!(self.peek(), Token::Name(name) if name == word);
		self.at += usize::from(found);
		found
	}

	fn skip_lines(&mut self) {
		while !self.done() && *self.peek() == Token::Line {
			self.at += 1;
		}
	}

	fn name(&mut self) -> Parsed<String> {
		match self.peek().clone() {
			Token::Name(name) => {
				self.at += 1;
				Ok(name)
			},
			_ => Err("syntax error".into()),
		}
	}

	fn statement(&mut self) -> Parsed<Stmt> {
		if let Token::Text(text) = self.peek().clone() {
			self.at += 1;
			return Ok(Stmt::Text(text));
		}
		if self.eat("{") {
			let mut body = Vec::new();
			loop {
				while self.eat(";") || (!self.done() && *self.peek() == Token::Line) {
					if !self.done() && *self.peek() == Token::Line {
						self.at += 1;
					}
				}
				if self.eat("}") {
					return Ok(Stmt::Block(body));
				}
				if self.done() {
					return Err("syntax error: missing }".into());
				}
				body.push(self.statement()?);
			}
		}
		if self.word("if") {
			self.need("(")?;
			let test = self.expression()?;
			self.need(")")?;
			self.skip_lines();
			let then = Box::new(self.statement()?);
			let before = self.at;
			self.eat(";");
			self.skip_lines();
			if self.word("else") {
				self.skip_lines();
				return Ok(Stmt::If(test, then, Some(Box::new(self.statement()?))));
			}
			self.at = before;
			return Ok(Stmt::If(test, then, None));
		}
		if self.word("while") {
			self.need("(")?;
			let test = self.expression()?;
			self.need(")")?;
			self.skip_lines();
			return Ok(Stmt::While(test, Box::new(self.statement()?)));
		}
		if self.word("for") {
			self.need("(")?;
			let first = if self.is(";") { None } else { Some(self.expression()?) };
			self.need(";")?;
			let test = if self.is(";") { None } else { Some(self.expression()?) };
			self.need(";")?;
			let step = if self.is(")") { None } else { Some(self.expression()?) };
			self.need(")")?;
			self.skip_lines();
			return Ok(Stmt::For(first, test, step, Box::new(self.statement()?)));
		}
		if self.word("define") {
			self.word("void");
			return self.define();
		}
		if self.word("print") {
			let mut parts = Vec::new();
			loop {
				if let Token::Text(text) = self.peek().clone() {
					self.at += 1;
					parts.push(Err(text));
				} else {
					parts.push(Ok(self.expression()?));
				}
				if !self.eat(",") {
					return Ok(Stmt::Print(parts));
				}
			}
		}
		if self.word("return") {
			let bare = self.is(";") || self.is("}") || *self.peek() == Token::Line;
			return Ok(Stmt::Return(if bare { None } else { Some(self.expression()?) }));
		}
		for (word, statement) in
			[("break", Stmt::Break), ("continue", Stmt::Continue), ("quit", Stmt::Quit), ("halt", Stmt::Quit)]
		{
			if self.word(word) {
				return Ok(statement);
			}
		}
		Ok(Stmt::Expr(self.expression()?))
	}

	fn define(&mut self) -> Parsed<Stmt> {
		let name = self.name()?;
		self.need("(")?;
		let parameters = self.names(")")?;
		self.need(")")?;
		self.skip_lines();
		self.need("{")?;
		self.skip_lines();
		let mut autos = Vec::new();
		if self.word("auto") {
			autos = self.names(";")?;
			self.eat(";");
		}
		// The rest of the block, as one.
		self.at -= 1;
		self.tokens[self.at] = Token::Sign("{");
		let body = self.statement()?;
		Ok(Stmt::Define(name, Rc::new(Function { parameters, autos, body })))
	}

	/// Names between commas, arrays as `a[`.
	fn names(&mut self, end: &str) -> Parsed<Vec<String>> {
		let mut names = Vec::new();
		while !self.is(end) && *self.peek() != Token::Line {
			let mut name = self.name()?;
			if self.eat("[") {
				self.need("]")?;
				name.push('[');
			}
			names.push(name);
			self.eat(",");
		}
		Ok(names)
	}

	fn expression(&mut self) -> Parsed<Expr> {
		self.binary(0)
	}

	fn binary(&mut self, level: usize) -> Parsed<Expr> {
		// Loosest first; as in bc, comparison binds looser than assignment.
		const LEVELS: [&[&str]; 5] =
			[&["||"], &["&&"], &["==", "<=", ">=", "!=", "<", ">"], &["+", "-"], &["*", "/", "%"]];
		if level == 2 && self.eat("!") {
			return Ok(Expr::Unary("!", Box::new(self.binary(2)?)));
		}
		if level == LEVELS.len() {
			return self.power();
		}
		let mut left = self.binary(level + 1)?;
		if level == 3 {
			for sign in ["=", "^=", "*=", "/=", "%=", "+=", "-="] {
				if matches!(left, Expr::Var(_) | Expr::Element(..)) && self.eat(sign) {
					let value = self.binary(3)?;
					return Ok(Expr::Assign(Box::new(left), sign, Box::new(value)));
				}
			}
		}
		'more: loop {
			for sign in LEVELS[level] {
				if self.eat(sign) {
					let right = self.binary(level + 1)?;
					left = Expr::Binary(sign, Box::new(left), Box::new(right));
					continue 'more;
				}
			}
			return Ok(left);
		}
	}

	/// `^` groups to the right and binds looser than a minus sign before it.
	fn power(&mut self) -> Parsed<Expr> {
		let base = self.unary()?;
		if self.eat("^") {
			return Ok(Expr::Binary("^", Box::new(base), Box::new(self.power()?)));
		}
		Ok(base)
	}

	fn unary(&mut self) -> Parsed<Expr> {
		if self.eat("-") {
			return Ok(Expr::Unary("-", Box::new(self.unary()?)));
		}
		if self.eat("+") {
			return self.unary();
		}
		for (sign, step) in [("++", 1), ("--", -1)] {
			if self.eat(sign) {
				return Ok(Expr::Step(Box::new(self.primary()?), step, false));
			}
		}
		let value = self.primary()?;
		if matches!(value, Expr::Var(_) | Expr::Element(..)) {
			for (sign, step) in [("++", 1), ("--", -1)] {
				if self.eat(sign) {
					return Ok(Expr::Step(Box::new(value), step, true));
				}
			}
		}
		Ok(value)
	}

	fn primary(&mut self) -> Parsed<Expr> {
		if self.eat("(") {
			let inner = self.expression()?;
			self.need(")")?;
			return Ok(Expr::Group(Box::new(inner)));
		}
		if let Token::Number(number) = self.peek().clone() {
			self.at += 1;
			return Ok(Expr::Number(number));
		}
		let name = self.name()?;
		if self.eat("(") {
			let mut arguments = Vec::new();
			while !self.eat(")") {
				// An array: `f(a[])`.
				if let (Token::Name(array), Some(Token::Sign("[")), Some(Token::Sign("]"))) =
					(self.peek().clone(), self.tokens.get(self.at + 1), self.tokens.get(self.at + 2))
				{
					self.at += 3;
					arguments.push(Expr::Var(format!("{array}[")));
				} else {
					arguments.push(self.expression()?);
				}
				if !self.eat(",") && !self.is(")") {
					return Err("syntax error".into());
				}
			}
			return Ok(Expr::Call(name, arguments));
		}
		if self.eat("[") {
			let index = self.expression()?;
			self.need("]")?;
			return Ok(Expr::Element(name, Box::new(index)));
		}
		Ok(Expr::Var(name))
	}
}

enum Flow {
	Next,
	Break,
	Continue,
	Return(Num),
	Quit,
}

struct Machine<'a> {
	host:      &'a mut Host,
	vars:      HashMap<String, Num>,
	arrays:    HashMap<String, HashMap<u64, Num>>,
	functions: HashMap<String, Rc<Function>>,
	scale:     usize,
	ibase:     u32,
	obase:     u32,
	last:      Num,
	library:   bool,
	depth:     usize,
	/// Characters a line of output holds, `0` for any.
	width:     usize,
}

impl Machine<'_> {
	fn number(&self, text: &str) -> Num {
		let (whole, part) = text.split_once('.').unwrap_or((text, ""));
		// One digit alone keeps its value; others are cut to the base.
		let limit = if text.len() == 1 { 16 } else { self.ibase };
		let value = |c: char| c.to_digit(16).unwrap_or(0).min(limit - 1);
		let mut digits = BigInt::zero();
		for c in whole.chars() {
			digits = digits * self.ibase + value(c);
		}
		if self.ibase == 10 {
			for c in part.chars() {
				digits = digits * 10 + value(c);
			}
			return Num { digits, scale: part.len() };
		}
		let (mut top, mut bottom) = (BigInt::zero(), BigInt::one());
		for c in part.chars() {
			top = top * self.ibase + value(c);
			bottom *= self.ibase;
		}
		let part_value = Num { digits: top * ten_to(part.len()) / bottom, scale: part.len() };
		Num::int(digits).add(&part_value)
	}

	fn get(&mut self, target: &Expr) -> Parsed<Num> {
		Ok(match target {
			Expr::Var(name) => match name.as_str() {
				"scale" => Num::int(self.scale),
				"ibase" => Num::int(self.ibase),
				"obase" => Num::int(self.obase),
				"last" => self.last.clone(),
				_ => self.vars.get(name).cloned().unwrap_or_else(|| Num::int(0)),
			},
			Expr::Element(name, index) => {
				let index = self.index(index)?;
				self
					.arrays
					.get(name)
					.and_then(|array| array.get(&index))
					.cloned()
					.unwrap_or_else(|| Num::int(0))
			},
			_ => return Err("syntax error".into()),
		})
	}

	fn index(&mut self, index: &Expr) -> Parsed<u64> {
		self.eval(index)?.at(0).digits.to_u64().ok_or_else(|| "Array subscript out of bounds".into())
	}

	fn set(&mut self, target: &Expr, value: Num) -> Parsed<()> {
		match target {
			Expr::Var(name) => {
				let small = value.at(0).digits.to_u32();
				match name.as_str() {
					"scale" => {
						self.scale = small.filter(|&s| s <= 100_000).ok_or("scale out of range")? as usize;
					},
					"ibase" => self.ibase = small.unwrap_or(0).clamp(2, 16),
					"obase" => self.obase = small.unwrap_or(0).max(2),
					"last" => self.last = value,
					_ => {
						self.vars.insert(name.clone(), value);
					},
				}
			},
			Expr::Element(name, index) => {
				let index = self.index(index)?;
				self.arrays.entry(name.clone()).or_default().insert(index, value);
			},
			_ => return Err("syntax error".into()),
		}
		Ok(())
	}

	fn apply(&self, sign: &str, a: &Num, b: &Num) -> Parsed<Num> {
		use std::cmp::Ordering::{Equal, Greater, Less};
		let order = || a.less(b);
		let truth = |yes: bool| Num::int(i32::from(yes));
		Ok(match sign {
			"+" => a.add(b),
			"-" => a.sub(b),
			"*" => a.mul(b, self.scale),
			"/" => a.div(b, self.scale)?,
			"%" => a.rem(b, self.scale)?,
			"^" => a.pow(b, self.scale)?,
			"==" => truth(order() == Equal),
			"!=" => truth(order() != Equal),
			"<" => truth(order() == Less),
			">" => truth(order() == Greater),
			"<=" => truth(order() != Greater),
			_ => truth(order() != Less),
		})
	}

	fn eval(&mut self, expr: &Expr) -> Parsed<Num> {
		if self.host.is_cancelled() {
			return Err("interrupted".into());
		}
		Ok(match expr {
			Expr::Number(text) => self.number(text),
			Expr::Var(_) | Expr::Element(..) => self.get(expr)?,
			Expr::Group(inner) => self.eval(inner)?,
			Expr::Unary("-", inner) => self.eval(inner)?.neg(),
			Expr::Unary(_, inner) => Num::int(i32::from(self.eval(inner)?.is_zero())),
			Expr::Binary("&&", a, b) => {
				Num::int(i32::from(!self.eval(a)?.is_zero() && !self.eval(b)?.is_zero()))
			},
			Expr::Binary("||", a, b) => {
				Num::int(i32::from(!self.eval(a)?.is_zero() || !self.eval(b)?.is_zero()))
			},
			Expr::Binary(sign, a, b) => {
				let (a, b) = (self.eval(a)?, self.eval(b)?);
				self.apply(sign, &a, &b)?
			},
			Expr::Assign(target, sign, value) => {
				let mut value = self.eval(value)?;
				if *sign != "=" {
					let before = self.get(target)?;
					value = self.apply(&sign[..1], &before, &value)?;
				}
				self.set(target, value)?;
				self.get(target)?
			},
			Expr::Step(target, step, before) => {
				let old = self.get(target)?;
				self.set(target, old.add(&Num::int(*step)))?;
				if *before { old } else { self.get(target)? }
			},
			Expr::Call(name, arguments) => self.call(name, arguments)?,
		})
	}

	fn call(&mut self, name: &str, arguments: &[Expr]) -> Parsed<Num> {
		if let Some(function) = self.functions.get(name).cloned() {
			return self.call_defined(&function, arguments);
		}
		if name == "read" {
			let mut line = String::new();
			BufReader::with_capacity(1, self.host.stdin.try_clone().map_err(|e| e.to_string())?)
				.read_line(&mut line)
				.map_err(|error| error.to_string())?;
			let mut parser = Parser { tokens: tokens(&line)?, at: 0 };
			let value = parser.expression()?;
			return self.eval(&value);
		}
		let [first, rest @ ..] = arguments else {
			return Err(format!("Function {name} not defined."));
		};
		let x = self.eval(first)?;
		let scale = self.scale;
		match name {
			"sqrt" => return x.sqrt(scale),
			"scale" => return Ok(Num::int(x.scale)),
			"length" => {
				let digits = x.digits.abs().to_string().len();
				return Ok(Num::int(digits.max(x.scale)));
			},
			_ => {},
		}
		if !self.library {
			return Err(format!("Function {name} not defined."));
		}
		match name {
			"e" => exp(&x, scale),
			"l" => ln(&x, scale),
			"s" => sine(&x, scale),
			"c" => {
				let work = scale + 5 + whole_digits(&x);
				let half_pi = atan(&Num::int(1), work)?.mul(&Num::int(2), work);
				sine(&x.add(&half_pi), scale)
			},
			"a" => atan(&x, scale),
			"j" => {
				let y = rest.first().ok_or("function j takes two arguments")?;
				let y = self.eval(y)?;
				bessel(&x, &y, scale)
			},
			_ => Err(format!("Function {name} not defined.")),
		}
	}

	fn call_defined(&mut self, function: &Function, arguments: &[Expr]) -> Parsed<Num> {
		if arguments.len() != function.parameters.len() {
			return Err("Parameter number mismatch".into());
		}
		if self.depth > 2_000 {
			return Err("function calls nested too deeply".into());
		}
		enum Given {
			Number(Num),
			Array(HashMap<u64, Num>),
		}
		let mut given = Vec::new();
		for (argument, parameter) in arguments.iter().zip(&function.parameters) {
			given.push(match (argument, parameter.strip_suffix('[')) {
				(Expr::Var(name), Some(_)) => Given::Array(
					self.arrays.get(name.trim_end_matches('[')).cloned().unwrap_or_default(),
				),
				(_, Some(_)) => return Err("Parameter type mismatch".into()),
				_ => Given::Number(self.eval(argument)?),
			});
		}
		// What the names mean outside, put back after.
		let mut saved = Vec::new();
		for name in function.parameters.iter().chain(&function.autos) {
			if let Some(array) = name.strip_suffix('[') {
				saved.push((name, None, self.arrays.remove(array)));
			} else {
				saved.push((name, self.vars.remove(name), None));
			}
		}
		for (value, name) in given.into_iter().zip(&function.parameters) {
			match value {
				Given::Number(value) => {
					self.vars.insert(name.clone(), value);
				},
				Given::Array(array) => {
					self.arrays.insert(name.trim_end_matches('[').to_owned(), array);
				},
			}
		}
		self.depth += 1;
		let result = stacker::maybe_grow(256 * 1024, 4 * 1024 * 1024, || self.run(&function.body));
		self.depth -= 1;
		for (name, value, array) in saved.into_iter().rev() {
			if let Some(plain) = name.strip_suffix('[') {
				match array {
					Some(array) => self.arrays.insert(plain.to_owned(), array),
					None => self.arrays.remove(plain),
				};
			} else {
				match value {
					Some(value) => self.vars.insert(name.clone(), value),
					None => self.vars.remove(name),
				};
			}
		}
		Ok(match result? {
			Flow::Return(value) => value,
			_ => Num::int(0),
		})
	}

	fn truth(&mut self, test: Option<&Expr>) -> Parsed<bool> {
		test.map_or(Ok(true), |test| Ok(!self.eval(test)?.is_zero()))
	}

	fn run(&mut self, statement: &Stmt) -> Parsed<Flow> {
		match statement {
			Stmt::Expr(expr) => {
				let value = self.eval(expr)?;
				if !matches!(expr, Expr::Assign(..)) {
					let text = self.folded(&value.show(self.obase));
					self.last = value;
					writeln!(self.host.stdout, "{text}").map_err(|error| error.to_string())?;
				}
			},
			Stmt::Text(text) => self.put(text)?,
			Stmt::Print(parts) => {
				for part in parts {
					match part {
						Ok(expr) => {
							let value = self.eval(expr)?;
							self.put(&value.show(self.obase))?;
							self.last = value;
						},
						Err(text) => self.put(&unescape(text))?,
					}
				}
			},
			Stmt::If(test, then, other) => {
				if self.truth(Some(test))? {
					return self.run(then);
				} else if let Some(other) = other {
					return self.run(other);
				}
			},
			Stmt::While(test, body) => return self.repeat(Some(test), None, body),
			Stmt::For(first, test, step, body) => {
				if let Some(first) = first {
					self.eval(first)?;
				}
				return self.repeat(test.as_ref(), step.as_ref(), body);
			},
			Stmt::Block(body) => {
				for statement in body {
					match self.run(statement)? {
						Flow::Next => {},
						flow => return Ok(flow),
					}
				}
			},
			Stmt::Define(name, function) => {
				self.functions.insert(name.clone(), Rc::clone(function));
			},
			Stmt::Return(value) => {
				return Ok(Flow::Return(match value {
					Some(value) => self.eval(value)?,
					None => Num::int(0),
				}));
			},
			Stmt::Break => return Ok(Flow::Break),
			Stmt::Continue => return Ok(Flow::Continue),
			Stmt::Quit => return Ok(Flow::Quit),
		}
		Ok(Flow::Next)
	}

	fn repeat(&mut self, test: Option<&Expr>, step: Option<&Expr>, body: &Stmt) -> Parsed<Flow> {
		while self.truth(test)? {
			match self.run(body)? {
				Flow::Break => break,
				Flow::Next | Flow::Continue => {},
				flow => return Ok(flow),
			}
			if let Some(step) = step {
				self.eval(step)?;
			}
		}
		Ok(Flow::Next)
	}

	fn put(&mut self, text: &str) -> Parsed<()> {
		self.host.stdout.write_all(text.as_bytes()).map_err(|error| error.to_string())
	}

	/// `text` broken into lines ending in `\`, as bc prints long numbers.
	fn folded(&self, text: &str) -> String {
		if self.width < 3 || text.len() < self.width {
			return text.to_owned();
		}
		let parts: Vec<&str> = text
			.as_bytes()
			.chunks(self.width - 2)
			.map(|part| std::str::from_utf8(part).unwrap_or_default())
			.collect();
		parts.join("\\\n")
	}
}

fn unescape(text: &str) -> String {
	let mut out = String::new();
	let mut chars = text.chars();
	while let Some(c) = chars.next() {
		if c != '\\' {
			out.push(c);
			continue;
		}
		match chars.next() {
			Some('n') => out.push('\n'),
			Some('t') => out.push('\t'),
			Some('r') => out.push('\r'),
			Some('a') => out.push('\x07'),
			Some('b') => out.push('\x08'),
			Some('q') => out.push('"'),
			Some('\\') => out.push('\\'),
			Some(other) => out.extend(['\\', other]),
			None => out.push('\\'),
		}
	}
	out
}

fn whole_digits(x: &Num) -> usize {
	x.at(0).digits.abs().to_string().len()
}

/// The sum of `term` and what `next` makes of it, until that is nothing.
fn series(mut term: Num, mut next: impl FnMut(&Num, u64) -> Parsed<Num>) -> Parsed<Num> {
	let mut sum = term.clone();
	for n in 1_u64.. {
		term = next(&term, n)?;
		if term.is_zero() {
			break;
		}
		sum = sum.add(&term);
	}
	Ok(sum)
}

fn exp(x: &Num, scale: usize) -> Parsed<Num> {
	// ln 10 > 2.3: digits before the point of the result.
	let whole = x.at(0).digits.to_i64().filter(|w| w.abs() < 1_000_000);
	let whole = whole.ok_or("exponent too large")?;
	let work = scale + 10 + usize::try_from(whole.max(0) / 2).unwrap_or(0);
	let mut halvings = 0;
	let mut small = x.at(work);
	while small.digits.abs() > ten_to(work) {
		small = small.div(&Num::int(2), work)?;
		halvings += 1;
	}
	let work = work + halvings;
	let small = x.at(work).div(&Num::int(BigInt::one() << halvings), work)?;
	let mut value = series(Num::int(1).at(work), |term, n| {
		term.mul(&small, work).at(work).div(&Num::int(n), work)
	})?;
	for _ in 0..halvings {
		value = value.mul(&value, work).at(work);
	}
	Ok(value.at(scale))
}

fn ln(x: &Num, scale: usize) -> Parsed<Num> {
	if x.digits.sign() != Sign::Plus {
		return Ok(Num::int(1).sub(&Num::int(ten_to(scale))).at(scale));
	}
	let work = scale + 10 + whole_digits(x);
	// Square roots until near 1, then 2*atanh((x-1)/(x+1)).
	let mut near = x.at(work);
	let mut roots = 0;
	let (low, high) = (Num { digits: 9.into(), scale: 1 }, Num { digits: 11.into(), scale: 1 });
	while near.less(&low).is_lt() || near.less(&high).is_gt() {
		near = near.sqrt(work)?;
		roots += 1;
	}
	let ratio = near.sub(&Num::int(1)).div(&near.add(&Num::int(1)), work)?;
	let square = ratio.mul(&ratio, work).at(work);
	let mut power = ratio.clone();
	let sum = series(ratio, |_, n| {
		power = power.mul(&square, work).at(work);
		power.div(&Num::int(2 * n + 1), work)
	})?;
	Ok(sum.mul(&Num::int(BigInt::one() << (roots + 1)), work).at(scale))
}

fn atan(x: &Num, scale: usize) -> Parsed<Num> {
	let work = scale + 10;
	// atan x = 2 atan(x / (1 + sqrt(1 + x^2))), until x is small.
	let mut small = x.at(work.max(x.scale));
	let mut halvings = 0;
	let limit = Num { digits: 2.into(), scale: 1 };
	while (Num { digits: small.digits.abs(), scale: small.scale }).less(&limit).is_gt() {
		let root = Num::int(1).add(&small.mul(&small, work)).sqrt(work)?;
		small = small.div(&Num::int(1).add(&root), work)?;
		halvings += 1;
	}
	let square = small.mul(&small, work).at(work).neg();
	let mut power = small.clone();
	let sum = series(small, |_, n| {
		power = power.mul(&square, work).at(work);
		power.div(&Num::int(2 * n + 1), work)
	})?;
	Ok(sum.mul(&Num::int(BigInt::one() << halvings), work).at(scale))
}

fn sine(x: &Num, scale: usize) -> Parsed<Num> {
	let work = scale + 10 + whole_digits(x);
	let pi = atan(&Num::int(1), work)?.mul(&Num::int(4), work).at(work);
	// Less whole half turns, each changing the sign.
	let turns = x.div(&pi, 0)?.digits;
	let mut small = x.sub(&pi.mul(&Num::int(turns.clone()), work)).at(work);
	if (&turns % 2) != BigInt::zero() {
		small = small.neg();
	}
	let square = small.mul(&small, work).at(work).neg();
	let sum = series(small, |term, n| {
		term.mul(&square, work).at(work).div(&Num::int((2 * n) * (2 * n + 1)), work)
	})?;
	Ok(sum.at(scale))
}

/// The Bessel function of whole order `order`.
fn bessel(order: &Num, x: &Num, scale: usize) -> Parsed<Num> {
	let order = order.at(0).digits.to_i64().ok_or("order too large")?;
	let n = order.unsigned_abs();
	let work = scale + 10 + 2 * whole_digits(x) + x.at(0).digits.abs().to_usize().unwrap_or(0) / 2;
	let half = x.at(work.max(x.scale)).div(&Num::int(2), work)?;
	let mut first = Num::int(1).at(work);
	for i in 1..=n {
		first = first.mul(&half, work).at(work).div(&Num::int(i), work)?;
	}
	let square = half.mul(&half, work).at(work).neg();
	let sum = series(first, |term, i| {
		term.mul(&square, work).at(work).div(&Num::int(i * (n + i)), work)
	})?;
	Ok(if order < 0 && n % 2 == 1 { sum.neg() } else { sum }.at(scale))
}

pub(super) fn bc(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "lqisw", &[
		("mathlib", Takes::Nothing, 'l'),
		("quiet", Takes::Nothing, 'q'),
	])?;
	let library = args.has('l');
	let width = host.var("BC_LINE_LENGTH").and_then(|v| v.parse().ok()).unwrap_or(70);
	let mut sources = args.operands.clone();
	sources.push("-".into());
	let mut machine = Machine {
		host,
		vars: HashMap::new(),
		arrays: HashMap::new(),
		functions: HashMap::new(),
		scale: if library { 20 } else { 0 },
		ibase: 10,
		obase: 10,
		last: Num::int(0),
		library,
		depth: 0,
		width,
	};
	for source in sources {
		let mut input = BufReader::new(open(machine.host, &source)?);
		let mut pending = String::new();
		let mut line_number = 0;
		loop {
			let mut line = Vec::new();
			let ended = input.read_until(b'\n', &mut line).map_err(|e| Fail::file(&source, &e))? == 0;
			line_number += 1;
			pending.push_str(&String::from_utf8_lossy(&line));
			// Whole statements only: an answer comes as soon as its line does.
			if !ended && !complete(&pending) {
				continue;
			}
			let text = std::mem::take(&mut pending);
			let shown = if source == "-" { "(standard_in)" } else { source.as_str() };
			let parsed = tokens(&text).map(|tokens| Parser { tokens, at: 0 });
			let mut parser = match parsed {
				Ok(parser) => parser,
				Err(error) => {
					writeln!(machine.host.stderr, "{shown} {line_number}: {error}")?;
					if ended {
						break;
					}
					continue;
				},
			};
			loop {
				while parser.eat(";") {}
				parser.skip_lines();
				if parser.done() {
					break;
				}
				let statement = match parser.statement() {
					Ok(statement)
						if matches!(statement, Stmt::Define(..))
							|| parser.is(";") || *parser.peek() == Token::Line =>
					{
						statement
					},
					other => {
						let error = other.err().unwrap_or_else(|| "syntax error".into());
						writeln!(machine.host.stderr, "{shown} {line_number}: {error}")?;
						break;
					},
				};
				match machine.run(&statement) {
					Ok(Flow::Quit) => return Ok(0),
					Ok(_) => {},
					Err(_) if machine.host.sigpipe_hit() || machine.host.is_cancelled() => return Ok(130),
					Err(error) => {
						writeln!(machine.host.stderr, "Runtime error (func=(main), adr=0): {error}")?;
						break;
					},
				}
			}
			machine.host.stdout.flush()?;
			if ended {
				break;
			}
		}
	}
	Ok(0)
}

/// Whether `text` can be run: no brace, string or comment is open, and no
/// line is carried on.
fn complete(text: &str) -> bool {
	let mut depth = 0_i32;
	let mut rest = text;
	while let Some(c) = rest.chars().next() {
		if let Some(comment) = rest.strip_prefix("/*") {
			match comment.split_once("*/") {
				Some((_, after)) => rest = after,
				None => return false,
			}
			continue;
		}
		if let Some(string) = rest.strip_prefix('"') {
			match string.split_once('"') {
				Some((_, after)) => rest = after,
				None => return false,
			}
			continue;
		}
		if c == '#' {
			rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
			continue;
		}
		depth += i32::from(matches!(c, '{' | '(')) - i32::from(matches!(c, '}' | ')'));
		rest = &rest[c.len_utf8()..];
	}
	let end = text.trim_end_matches(['\n', '\r']);
	let last = end.rsplit('\n').next().unwrap_or("").trim();
	let header = depth == 0
		&& !last.contains('{')
		&& (last.starts_with("define") || last == "else" || last.ends_with(')') && {
			let word = last.trim_start_matches(['}', ' ']);
			word.starts_with("if") || word.starts_with("while") || word.starts_with("for")
		} && closes_at_end(last));
	depth <= 0 && !end.ends_with('\\') && !header
}

/// Whether the first parenthesis of `line` closes at its very end: the head
/// of an `if`, `while` or `for` whose body is on the next line.
fn closes_at_end(line: &str) -> bool {
	let mut depth = 0;
	for (at, c) in line.char_indices() {
		match c {
			'(' => depth += 1,
			')' => {
				depth -= 1;
				if depth == 0 {
					return at + 1 == line.len();
				}
			},
			_ => {},
		}
	}
	false
}

// ── expr ────────────────────────────────────────────────────────────────────

pub(super) fn expr(host: &mut Host, argv: &[String]) -> Run {
	let argv = if argv.first().is_some_and(|arg| arg == "--") { &argv[1..] } else { argv };
	if argv.is_empty() {
		return Err(Fail { message: "missing operand".into(), code: 2 });
	}
	let mut at = 0;
	let value = expr_level(argv, &mut at, 0)?;
	if let Some(extra) = argv.get(at) {
		return Err(syntax(&format!("unexpected argument '{extra}'")));
	}
	writeln!(host.stdout, "{value}")?;
	Ok(i32::from(is_null(&value)))
}

fn syntax(what: &str) -> Fail {
	Fail { message: format!("syntax error: {what}"), code: 2 }
}

fn is_null(value: &str) -> bool {
	value.is_empty() || value.parse::<BigInt>().is_ok_and(|n| n.is_zero())
}

fn expr_level(argv: &[String], at: &mut usize, level: usize) -> Result<String, Fail> {
	const LEVELS: [&[&str]; 6] = [
		&["|"],
		&["&"],
		&["<", "<=", "=", "==", "!=", ">=", ">"],
		&["+", "-"],
		&["*", "/", "%"],
		&[":"],
	];
	if level == LEVELS.len() {
		return expr_primary(argv, at);
	}
	let mut left = expr_level(argv, at, level + 1)?;
	while let Some(sign) = argv.get(*at).filter(|sign| LEVELS[level].contains(&sign.as_str())) {
		*at += 1;
		let right = expr_level(argv, at, level + 1)?;
		left = expr_apply(sign, left, &right)?;
	}
	Ok(left)
}

fn expr_apply(sign: &str, a: String, b: &str) -> Result<String, Fail> {
	let whole = |text: &str| {
		text.parse::<BigInt>()
			.map_err(|_| Fail { message: "non-integer argument".into(), code: 2 })
	};
	Ok(match sign {
		"|" if !is_null(&a) => a,
		"|" if !is_null(b) => b.to_owned(),
		"&" if !is_null(&a) && !is_null(b) => a,
		"|" | "&" => "0".into(),
		":" => expr_match(&a, b)?,
		"+" => (whole(&a)? + whole(b)?).to_string(),
		"-" => (whole(&a)? - whole(b)?).to_string(),
		"*" => (whole(&a)? * whole(b)?).to_string(),
		"/" | "%" => {
			let (a, b) = (whole(&a)?, whole(b)?);
			if b.is_zero() {
				return Err(Fail { message: "division by zero".into(), code: 2 });
			}
			if sign == "/" { a / b } else { a % b }.to_string()
		},
		_ => {
			let order = match (a.parse::<BigInt>(), b.parse::<BigInt>()) {
				(Ok(a), Ok(b)) => a.cmp(&b),
				_ => a.as_str().cmp(b),
			};
			let yes = match sign {
				"<" => order.is_lt(),
				"<=" => order.is_le(),
				"!=" => order.is_ne(),
				">=" => order.is_ge(),
				">" => order.is_gt(),
				_ => order.is_eq(),
			};
			i32::from(yes).to_string()
		},
	})
}

/// `TEXT : PATTERN`: what the first group matched, or how many characters.
fn expr_match(text: &str, pattern: &str) -> Result<String, Fail> {
	let ere = bre_to_ere(pattern, Backrefs::Supported)
		.map_err(|error| Fail { message: error.message().to_owned(), code: 2 })?;
	let regex = fancy_regex::Regex::new(&format!("^(?s:{ere})"))
		.map_err(|error| Fail { message: error.to_string(), code: 2 })?;
	let found = regex.captures(text).map_err(|error| Fail { message: error.to_string(), code: 2 })?;
	Ok(match found {
		Some(found) if regex.captures_len() > 1 => {
			found.get(1).map_or_else(String::new, |group| group.as_str().to_owned())
		},
		Some(found) => found.get(0).map_or(0, |all| all.as_str().chars().count()).to_string(),
		None if regex.captures_len() > 1 => String::new(),
		None => "0".into(),
	})
}

fn expr_primary(argv: &[String], at: &mut usize) -> Result<String, Fail> {
	let mut next = || {
		let arg = argv.get(*at).cloned();
		*at += 1;
		arg.ok_or_else(|| {
			syntax(&format!("missing argument after '{}'", argv.last().map_or("", String::as_str)))
		})
	};
	let word = next()?;
	// A keyword only with the operands it needs after it.
	let left = argv.len() - *at;
	match word.as_str() {
		"(" => {
			let value = expr_level(argv, at, 0)?;
			if argv.get(*at).is_none_or(|arg| arg != ")") {
				return Err(syntax("expecting ')'"));
			}
			*at += 1;
			Ok(value)
		},
		"+" if left > 0 => {
			*at += 1;
			Ok(argv[*at - 1].clone())
		},
		"length" if left > 0 => Ok(expr_primary(argv, at)?.chars().count().to_string()),
		"match" if left > 1 => {
			let (text, pattern) = (expr_primary(argv, at)?, expr_primary(argv, at)?);
			expr_match(&text, &pattern)
		},
		"index" if left > 1 => {
			let (text, set) = (expr_primary(argv, at)?, expr_primary(argv, at)?);
			Ok(text.chars().position(|c| set.contains(c)).map_or(0, |at| at + 1).to_string())
		},
		"substr" if left > 2 => {
			let text = expr_primary(argv, at)?;
			let (from, length) = (expr_primary(argv, at)?, expr_primary(argv, at)?);
			let number = |text: &str| text.parse::<usize>().unwrap_or(0);
			let (from, length) = (number(&from), number(&length));
			if from == 0 {
				return Ok(String::new());
			}
			Ok(text.chars().skip(from - 1).take(length).collect())
		},
		_ => Ok(word),
	}
}

// ── factor, numfmt ──────────────────────────────────────────────────────────

pub(super) fn factor(host: &mut Host, argv: &[String]) -> Run {
	let mut numbers = Args::parse(argv, "h", &[])?.operands;
	if numbers.is_empty() {
		let text = super::read(host, "-")?;
		numbers = String::from_utf8_lossy(&text).split_whitespace().map(str::to_owned).collect();
	}
	for text in numbers {
		let Ok(number) = text.trim_start_matches('+').parse::<u128>() else {
			host.error(format!("'{text}' is not a valid positive integer"), 1);
			continue;
		};
		let Ok(number) = u64::try_from(number) else {
			host.error(format!("'{text}' is too large"), 1);
			continue;
		};
		let mut factors = Vec::new();
		factorize(number, &mut factors);
		factors.sort_unstable();
		let factors: String = factors.iter().map(|factor| format!(" {factor}")).collect();
		writeln!(host.stdout, "{number}:{factors}")?;
	}
	Ok(host.exit_code())
}

fn mul_mod(a: u64, b: u64, modulus: u64) -> u64 {
	(u128::from(a) * u128::from(b) % u128::from(modulus)) as u64
}

fn pow_mod(mut base: u64, mut power: u64, modulus: u64) -> u64 {
	let mut result = 1;
	base %= modulus;
	while power > 0 {
		if power & 1 == 1 {
			result = mul_mod(result, base, modulus);
		}
		base = mul_mod(base, base, modulus);
		power >>= 1;
	}
	result
}

/// Miller-Rabin, with bases that settle every 64-bit number.
fn is_prime(n: u64) -> bool {
	const BASES: [u64; 12] = [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37];
	if n < 2 || BASES.iter().any(|&p| n % p == 0) {
		return BASES.contains(&n);
	}
	let shift = (n - 1).trailing_zeros();
	BASES.iter().all(|&base| {
		let mut x = pow_mod(base, (n - 1) >> shift, n);
		if x == 1 || x == n - 1 {
			return true;
		}
		for _ in 1..shift {
			x = mul_mod(x, x, n);
			if x == n - 1 {
				return true;
			}
		}
		false
	})
}

fn factorize(mut n: u64, factors: &mut Vec<u64>) {
	for p in (2..1000).filter(|&p| p == 2 || p % 2 == 1) {
		while n > 1 && n.is_multiple_of(p) {
			factors.push(p);
			n /= p;
		}
	}
	split_factor(n, factors);
}

/// Pollard's rho.
fn split_factor(n: u64, factors: &mut Vec<u64>) {
	fn gcd(a: u64, b: u64) -> u64 {
		if b == 0 { a } else { gcd(b, a % b) }
	}
	if n <= 1 {
		return;
	}
	if is_prime(n) {
		factors.push(n);
		return;
	}
	for c in 1_u64.. {
		let step = |x: u64| ((u128::from(mul_mod(x, x, n)) + u128::from(c)) % u128::from(n)) as u64;
		let (mut slow, mut fast, mut found) = (2, 2, 1);
		while found == 1 {
			slow = step(slow);
			fast = step(step(fast));
			found = gcd(slow.abs_diff(fast), n);
		}
		if found != n {
			split_factor(found, factors);
			split_factor(n / found, factors);
			return;
		}
	}
}

pub(super) fn numfmt(host: &mut Host, argv: &[String]) -> Run {
	let args = Args::parse(argv, "d:z", &[
		("from", Takes::Value, 'f'),
		("to", Takes::Value, 't'),
		("from-unit", Takes::Value, 'F'),
		("to-unit", Takes::Value, 'T'),
		("field", Takes::Value, 'i'),
		("delimiter", Takes::Value, 'd'),
		("suffix", Takes::Value, 's'),
		("padding", Takes::Value, 'p'),
		("round", Takes::Value, 'r'),
		("header", Takes::Optional, 'h'),
		("invalid", Takes::Value, 'v'),
		("format", Takes::Value, 'm'),
		("grouping", Takes::Nothing, 'g'),
		("zero-terminated", Takes::Nothing, 'z'),
	])?;
	let (from, to) = (args.value('f').unwrap_or("none"), args.value('t').unwrap_or("none"));
	for unit in [from, to] {
		if !["none", "si", "iec", "iec-i", "auto"].contains(&unit) || to == "auto" {
			return Err(Fail::new(format!("invalid argument '{unit}'")));
		}
	}
	let format = args.value('m').map(Format::parse).transpose()?;
	let field = args.value('i').unwrap_or("1");
	let wanted = |n: usize| {
		field == "-"
			|| field.split(',').any(|part| {
				let (low, high) = part.split_once('-').unwrap_or((part, part));
				let low = low.parse().unwrap_or(1);
				let high = if high.is_empty() { usize::MAX } else { high.parse().unwrap_or(0) };
				(low..=high).contains(&n)
			})
	};
	let end = if args.has('z') { b'\0' } else { b'\n' };
	let header = match args.value('h') {
		Some("") => 1,
		Some(count) => count.parse().unwrap_or(1),
		None => 0,
	};
	let input;
	let given: Vec<&[u8]> = if args.operands.is_empty() {
		input = super::read(host, "-")?;
		super::lines(&input, end).collect()
	} else {
		args.operands.iter().map(String::as_bytes).collect()
	};
	for (number, line) in given.into_iter().enumerate() {
		let line = String::from_utf8_lossy(line);
		if args.operands.is_empty() && number < header {
			writeln!(host.stdout, "{line}")?;
			continue;
		}
		let mut out = String::new();
		let convert = |out: &mut String, index: usize, blank: &str, text: &str| -> Result<(), Fail> {
			if !wanted(index) {
				out.push_str(blank);
				out.push_str(text);
				return Ok(());
			}
			let places = format.as_ref().and_then(|format| format.places);
			let value = convert_number(&args, from, to, text, places);
			let mut shown = value.map_err(|message| Fail { message, code: 2 })?;
			if let Some(format) = &format {
				shown = format.apply(&shown);
			}
			let width = args.number::<i64>('p')?.unwrap_or(0);
			// Without --padding, a number keeps the column it ended in.
			let full = if args.has('p') || args.has('d') { 0 } else { (blank.len() + text.len()) as i64 };
			let (lead, width) = if args.has('p') { (blank, width) } else { ("", full) };
			let lead = if index > 1 && lead.is_empty() && !blank.is_empty() && shown.len() as i64 >= width {
				" "
			} else {
				lead
			};
			let size = width.unsigned_abs() as usize;
			out.push_str(lead);
			if width < 0 {
				out.push_str(&format!("{shown:<size$}"));
			} else if blank.is_empty() && !args.has('p') {
				out.push_str(&shown);
			} else {
				out.push_str(&format!("{shown:>size$}"));
			}
			Ok(())
		};
		let result = if let Some(delimiter) = args.value('d') {
			line.split(delimiter).enumerate().try_for_each(|(index, text)| {
				if index > 0 {
					out.push_str(delimiter);
				}
				convert(&mut out, index + 1, "", text)
			})
		} else {
			let mut rest: &str = &line;
			let mut index = 0;
			let mut result = Ok(());
			while !rest.trim_start().is_empty() && result.is_ok() {
				let start = rest.len() - rest.trim_start().len();
				let stop = rest[start..].find(char::is_whitespace).map_or(rest.len(), |at| start + at);
				index += 1;
				result = convert(&mut out, index, &rest[..start], &rest[start..stop]);
				rest = &rest[stop..];
			}
			out.push_str(rest);
			result
		};
		match (result, args.value('v')) {
			(Ok(()), _) => {},
			(Err(fail), None | Some("abort")) => return Err(fail),
			(Err(fail), policy) => {
				if policy != Some("ignore") {
					host.error(fail.message, if policy == Some("fail") { 2 } else { 0 });
				}
				out = line.into_owned();
			},
		}
		host.stdout.write_all(out.as_bytes())?;
		host.stdout.write_all(&[end])?;
	}
	Ok(host.exit_code())
}

/// `--format`: `%f` with its flags, and the text around it.
struct Format<'a> {
	before: &'a str,
	after:  &'a str,
	left:   bool,
	zeros:  bool,
	width:  usize,
	places: Option<usize>,
}

impl<'a> Format<'a> {
	fn parse(text: &'a str) -> Result<Self, Fail> {
		let bad = || Fail::new(format!("invalid format '{text}', directive must be %[0]['][-][N][.][N]f"));
		let (before, rest) = text.split_once('%').ok_or_else(bad)?;
		let (directive, after) = rest.split_once('f').ok_or_else(bad)?;
		let size = directive.trim_start_matches(['0', '\'', '-']);
		let flags = &directive[..directive.len() - size.len()];
		let (width, places) = match size.split_once('.') {
			Some((width, places)) => (width, Some(if places.is_empty() { "0" } else { places })),
			None => (size, None),
		};
		let number = |text: &str| if text.is_empty() { Ok(0) } else { text.parse().map_err(|_| bad()) };
		Ok(Self {
			before,
			after,
			left: flags.contains('-'),
			zeros: flags.contains('0'),
			width: number(width)?,
			places: places.map(number).transpose()?,
		})
	}

	fn apply(&self, number: &str) -> String {
		let width = self.width;
		let number = if self.left {
			format!("{number:<width$}")
		} else if self.zeros {
			// The digits fill the width; a unit's letter comes on top.
			let (sign, rest) = number.strip_prefix('-').map_or(("", number), |rest| ("-", rest));
			let end = rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len());
			let (digits, unit) = rest.split_at(end);
			format!("{sign}{digits:0>0$}{unit}", width - sign.len().min(width))
		} else {
			format!("{number:>width$}")
		};
		format!("{}{number}{}", self.before, self.after)
	}
}

/// `places`: digits after the point, where the format says how many.
fn convert_number(
	args: &Args,
	from: &str,
	to: &str,
	text: &str,
	places: Option<usize>,
) -> Result<String, String> {
	const UNITS: &str = "KMGTPEZYRQ";
	let plain = args.value('s').and_then(|suffix| text.strip_suffix(suffix)).unwrap_or(text);
	let digits = plain.find(|c: char| !(c.is_ascii_digit() || "+-.".contains(c))).unwrap_or(plain.len());
	let (number, unit) = plain.split_at(digits);
	let mut value: f64 = number.parse().map_err(|_| format!("invalid number: '{text}'"))?;
	if !unit.is_empty() {
		let power = unit
			.chars()
			.next()
			.and_then(|c| UNITS.find(c.to_ascii_uppercase()))
			.ok_or_else(|| format!("invalid suffix in input: '{text}'"))? as i32
			+ 1;
		let base: f64 = match (from, &unit[1..]) {
			("none", _) => {
				return Err(format!("rejecting suffix in input: '{text}' (consider using --from)"));
			},
			("si", "") | ("auto", "") => 1000.0,
			("iec", "") | ("iec-i" | "auto", "i") => 1024.0,
			_ => return Err(format!("invalid suffix in input: '{text}'")),
		};
		value *= base.powi(power);
	}
	let unit_of = |letter| {
		args.value(letter).map_or(Ok(1.0), |size| {
			let digits = size.find(|c: char| !c.is_ascii_digit()).unwrap_or(size.len());
			let count = if digits == 0 { 1.0 } else { size[..digits].parse::<f64>().unwrap_or(1.0) };
			let power = match size[digits..].chars().next() {
				None => 0,
				Some(c) => UNITS.find(c.to_ascii_uppercase()).ok_or("invalid unit size")? as i32 + 1,
			};
			let base: f64 = if size.ends_with('i') { 1024.0 } else { 1000.0 };
			Ok::<f64, String>(count * base.powi(power))
		})
	};
	value = value * unit_of('F')? / unit_of('T')?;
	let round = |value: f64| {
		// 0.07 * 100 is a little more than 7.
		if (value - value.round()).abs() <= value.abs() * 1e-12 {
			return value.round();
		}
		match args.value('r').unwrap_or("from-zero") {
			"up" => value.ceil(),
			"down" => value.floor(),
			"towards-zero" => value.trunc(),
			"nearest" => value.round(),
			_ if value < 0.0 => value.floor(),
			_ => value.ceil(),
		}
	};
	let fixed = |value: f64, places: usize| {
		let scale = 10_f64.powi(places as i32);
		format!("{:.places$}", round(value * scale) / scale)
	};
	let suffix = args.value('s').unwrap_or("");
	if to == "none" {
		let given = number.split_once('.').map_or(0, |(_, part)| part.len());
		let given = if unit.is_empty() && !args.has('T') && !args.has('F') { given } else { 0 };
		return Ok(format!("{}{suffix}", fixed(value, places.unwrap_or(given))));
	}
	let base = if to == "si" { 1000.0 } else { 1024.0 };
	let mut power = 0;
	while value.abs() >= base && power < UNITS.len() {
		value /= base;
		power += 1;
	}
	if power == 0 {
		return Ok(format!("{}{suffix}", fixed(value, places.unwrap_or(0))));
	}
	let mut text = if let Some(places) = places {
		fixed(value, places)
	} else if value.abs() < 10.0 {
		fixed(value, 1)
	} else {
		format!("{}", round(value))
	};
	if text == "10.0" {
		text = "10".into();
	}
	if text.trim_start_matches('-').parse::<f64>().is_ok_and(|v| v >= base) && power < UNITS.len() {
		power += 1;
		text = format!("{:.*}", places.unwrap_or(1), 1.0);
	}
	let letter = &UNITS[power - 1..power];
	Ok(format!("{text}{letter}{}{suffix}", if to == "iec-i" { "i" } else { "" }))
}
