//! Regular expressions with the syntax of PostgreSQL ("advanced" ones), which are translated to
//! that of the `regex` crate. That one needs time linear in the text for any expression.
//!
//! What it cannot do is refused: back references, lookahead and lookbehind.

use std::cell::RefCell;
use std::iter::Peekable;
use std::str::Chars;

use regex::{Regex, RegexBuilder};

use crate::error::{Result, SqlError};

/// Longest pattern, in bytes.
const MAX_LEN: usize = 32 * 1024;
/// Largest size of a compiled expression, and of the memory that matching may use for each of
/// its caches, in bytes. This also bounds the time to compile, and the factor by which matching
/// is slower than the text is long.
const MAX_SIZE: usize = 1024 * 1024;
/// How deep the groups of a pattern can nest.
const MAX_NESTING: u32 = 100;
/// Largest number of repetitions, as in PostgreSQL.
const MAX_REPEAT: u32 = 255;
/// How many compiled expressions each thread keeps.
const CACHED: usize = 8;

thread_local! {
    /// The expressions used last, the latest one at the end. A connection has its own thread.
    static CACHE: RefCell<Vec<(String, bool, Regex)>> = const { RefCell::new(Vec::new()) };
}

/// Returns whether some part of `text` matches `pattern`.
pub(crate) fn is_match(text: &str, pattern: &str, ignore_case: bool) -> Result<bool> {
    CACHE.with_borrow_mut(|cache| {
        let found = (cache.iter()).position(|(p, i, _)| p == pattern && *i == ignore_case);
        let entry = match found {
            Some(idx) => cache.remove(idx),
            None => {
                if cache.len() >= CACHED {
                    cache.remove(0);
                }
                (pattern.into(), ignore_case, compile(pattern, ignore_case)?)
            }
        };
        let matches = entry.2.is_match(text);
        cache.push(entry);
        Ok(matches)
    })
}

fn compile(pattern: &str, ignore_case: bool) -> Result<Regex> {
    if pattern.len() > MAX_LEN {
        return Err(invalid("the pattern is too long"));
    }
    let translated = translate(pattern, ignore_case)?;
    RegexBuilder::new(&translated)
        .size_limit(MAX_SIZE)
        .dfa_size_limit(MAX_SIZE)
        .nest_limit(MAX_NESTING)
        .build()
        .map_err(|e| match e {
            regex::Error::CompiledTooBig(_) => invalid("the expression is too complex"),
            _ => invalid("the syntax is wrong or nested too deeply"),
        })
}

fn invalid(msg: &str) -> SqlError {
    SqlError::Other {
        sqlstate: "2201B",
        msg: format!("invalid regular expression: {msg}"),
    }
}

fn unsupported(what: &str) -> SqlError {
    SqlError::Unsupported(format!("{what} in regular expressions are not supported"))
}

/// What came last, which decides whether a quantifier can follow.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Last {
    /// Nothing that can be repeated, such as `^`.
    Nothing,
    Atom,
    Quantifier,
}

struct Translator<'a> {
    chars: Peekable<Chars<'a>>,
    out: String,
    ignore_case: bool,
    /// Whether `.` and `[^a]` leave out newlines.
    stop_at_newline: bool,
    /// Whether `^` and `$` also match at newlines.
    match_lines: bool,
    /// Whether white space and comments in the pattern have no meaning.
    expanded: bool,
    /// Number of capturing groups so far, which tells back references from octal numbers.
    groups: u32,
}

/// Returns `pattern` in the syntax of the `regex` crate.
fn translate(pattern: &str, ignore_case: bool) -> Result<String> {
    let mut t = Translator {
        chars: pattern.chars().peekable(),
        out: String::with_capacity(pattern.len() + 8),
        ignore_case,
        stop_at_newline: false,
        match_lines: false,
        expanded: false,
        groups: 0,
    };
    let mut rest = pattern;
    if let Some(after) = rest.strip_prefix("***") {
        if let Some(literal) = after.strip_prefix('=') {
            t.literal_pattern(literal);
            return Ok(t.finish());
        }
        rest = after
            .strip_prefix(':')
            .ok_or_else(|| invalid("quantifier operand invalid"))?;
    }
    if let Some(after) = rest.strip_prefix("(?")
        && after.starts_with(|c: char| c.is_ascii_alphabetic())
    {
        let (options, after) =
            (after.split_once(')')).ok_or_else(|| invalid("invalid embedded option"))?;
        rest = after;
        if t.options(options)? {
            t.literal_pattern(rest);
            return Ok(t.finish());
        }
    }
    t.chars = rest.chars().peekable();
    t.run()?;
    Ok(t.finish())
}

impl Translator<'_> {
    fn finish(self) -> String {
        format!(
            "(?{}s){}",
            if self.ignore_case { "i" } else { "" },
            self.out
        )
    }

    /// Applies the options in `(?...)` at the start. Returns whether the rest stands for itself.
    fn options(&mut self, options: &str) -> Result<bool> {
        let mut literal = false;
        for option in options.chars() {
            match option {
                'i' => self.ignore_case = true,
                'c' => self.ignore_case = false,
                's' => (self.stop_at_newline, self.match_lines) = (false, false),
                'n' | 'm' => (self.stop_at_newline, self.match_lines) = (true, true),
                'p' => (self.stop_at_newline, self.match_lines) = (true, false),
                'w' => (self.stop_at_newline, self.match_lines) = (false, true),
                'x' => self.expanded = true,
                't' => self.expanded = false,
                'q' => literal = true,
                'b' | 'e' => return Err(unsupported("the options b and e")),
                _ => return Err(invalid("invalid embedded option")),
            }
        }
        Ok(literal)
    }

    fn literal_pattern(&mut self, pattern: &str) {
        for c in pattern.chars() {
            self.literal(c);
        }
    }

    fn literal(&mut self, c: char) {
        push_char(&mut self.out, c);
    }

    fn run(&mut self) -> Result<()> {
        let mut last = Last::Nothing;
        let mut depth = 0usize;
        while let Some(c) = self.chars.next() {
            match c {
                c if self.expanded && c.is_whitespace() => {}
                '#' if self.expanded => while self.chars.next().is_some_and(|c| c != '\n') {},
                '|' => {
                    self.out.push('|');
                    last = Last::Nothing;
                }
                '(' => {
                    let opened = self.group()?;
                    if opened {
                        depth += 1;
                        last = Last::Nothing;
                    }
                }
                ')' => {
                    depth = (depth.checked_sub(1))
                        .ok_or_else(|| invalid("parentheses () not balanced"))?;
                    self.out.push(')');
                    last = Last::Atom;
                }
                '^' | '$' => {
                    self.out.push_str(match (c, self.match_lines) {
                        ('^', false) => r"\A",
                        ('^', true) => "(?m:^)",
                        (_, false) => r"\z",
                        (_, true) => "(?m:$)",
                    });
                    last = Last::Nothing;
                }
                '*' | '+' | '?' => {
                    self.check_operand(last)?;
                    self.out.push(c);
                    last = self.end_quantifier();
                }
                '{' if self.chars.peek().is_some_and(char::is_ascii_digit) => {
                    self.check_operand(last)?;
                    self.repetitions()?;
                    last = self.end_quantifier();
                }
                '.' => {
                    self.out
                        .push_str(if self.stop_at_newline { r"[^\n]" } else { "." });
                    last = Last::Atom;
                }
                '[' => last = self.bracket()?,
                '\\' => last = self.escape()?,
                c => {
                    self.literal(c);
                    last = Last::Atom;
                }
            }
        }
        if depth > 0 {
            return Err(invalid("parentheses () not balanced"));
        }
        Ok(())
    }

    fn check_operand(&self, last: Last) -> Result<()> {
        match last {
            Last::Atom => Ok(()),
            Last::Nothing | Last::Quantifier => Err(invalid("quantifier operand invalid")),
        }
    }

    /// Takes the `?` that prefers a short match. Whether there is a match does not depend on it.
    fn end_quantifier(&mut self) -> Last {
        let _ = self.chars.next_if_eq(&'?');
        Last::Quantifier
    }

    /// Reads what follows an opening parenthesis. Returns whether that was a group.
    fn group(&mut self) -> Result<bool> {
        if self.chars.next_if_eq(&'?').is_none() {
            self.groups += 1;
            // No use is made of what the group matches.
            self.out.push_str("(?:");
            return Ok(true);
        }
        match self.chars.next() {
            Some(':') => {
                self.out.push_str("(?:");
                Ok(true)
            }
            // A comment.
            Some('#') => {
                for c in self.chars.by_ref() {
                    if c == ')' {
                        return Ok(false);
                    }
                }
                Err(invalid("parentheses () not balanced"))
            }
            Some('=' | '!') => Err(unsupported("lookahead constraints")),
            Some('<') if matches!(self.chars.peek(), Some('=' | '!')) => {
                Err(unsupported("lookbehind constraints"))
            }
            _ => Err(invalid("quantifier operand invalid")),
        }
    }

    fn number(&mut self) -> Result<u32> {
        let mut number = None;
        while let Some(digit) = self.chars.peek().and_then(|c| c.to_digit(10)) {
            self.chars.next();
            let next = number.unwrap_or(0) * 10 + digit;
            if next > MAX_REPEAT {
                return Err(invalid("invalid repetition count(s)"));
            }
            number = Some(next);
        }
        number.ok_or_else(|| invalid("invalid repetition count(s)"))
    }

    /// Reads `m}`, `m,}` or `m,n}`.
    fn repetitions(&mut self) -> Result<()> {
        let min = self.number()?;
        let mut max = Some(min);
        if self.chars.next_if_eq(&',').is_some() {
            max = match self.chars.peek() {
                Some('}') => None,
                _ => Some(self.number()?),
            };
        }
        if self.chars.next() != Some('}') || max.is_some_and(|max| max < min) {
            return Err(invalid("invalid repetition count(s)"));
        }
        self.out.push_str(&match max {
            Some(max) => format!("{{{min},{max}}}"),
            None => format!("{{{min},}}"),
        });
        Ok(())
    }

    /// Reads an escape outside of brackets, after the backslash.
    fn escape(&mut self) -> Result<Last> {
        let c = self.escaped_char()?;
        let constraint = match c {
            'A' => r"\A",
            'Z' => r"\z",
            'm' => r"\b{start}",
            'M' => r"\b{end}",
            'y' => r"\b",
            'Y' => r"\B",
            'd' | 's' | 'w' | 'D' | 'S' | 'W' => {
                self.shorthand(c)?;
                return Ok(Last::Atom);
            }
            '1'..='9' => {
                let c = self.octal_or_reference(c)?;
                self.literal(c);
                return Ok(Last::Atom);
            }
            c => {
                let c = self.char_escape(c)?;
                self.literal(c);
                return Ok(Last::Atom);
            }
        };
        self.out.push_str(constraint);
        Ok(Last::Nothing)
    }

    fn escaped_char(&mut self) -> Result<char> {
        self.chars
            .next()
            .ok_or_else(|| invalid("invalid escape \\ sequence"))
    }

    /// Writes `\d` and the like, which stand for a class.
    fn shorthand(&mut self, c: char) -> Result<()> {
        let class = match c.to_ascii_lowercase() {
            'd' => "digit",
            's' => "space",
            _ => "word",
        };
        let set = self.class(class)?;
        let negated = c.is_ascii_uppercase();
        self.out.push_str(if negated { "[^" } else { "[" });
        self.out.push_str(set);
        if negated && self.stop_at_newline {
            self.out.push_str(r"\n");
        }
        self.out.push(']');
        Ok(())
    }

    /// Reads an escape that stands for one character.
    fn char_escape(&mut self, c: char) -> Result<char> {
        Ok(match c {
            'a' => '\x07',
            'b' => '\x08',
            'B' => '\\',
            'e' => '\x1b',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'v' => '\x0b',
            'c' => {
                let c = self.escaped_char()?;
                char::from_u32(u32::from(c) & 0x1f).unwrap_or(c)
            }
            'u' => self.hex(4, 4)?,
            'U' => self.hex(8, 8)?,
            'x' => self.hex(1, 255)?,
            '0' => self.octal(0, 2)?,
            c if c.is_ascii_alphanumeric() => {
                return Err(invalid("invalid escape \\ sequence"));
            }
            c => c,
        })
    }

    fn hex(&mut self, min: usize, max: usize) -> Result<char> {
        let mut code = 0u32;
        let mut count = 0;
        while count < max
            && let Some(digit) = self.chars.peek().and_then(|c| c.to_digit(16))
        {
            self.chars.next();
            count += 1;
            code = (code.checked_mul(16)).map_or(u32::MAX, |c| c.saturating_add(digit));
        }
        char::from_u32(code)
            .filter(|_| count >= min)
            .ok_or_else(|| invalid("invalid escape \\ sequence"))
    }

    /// Reads up to `max` more octal digits.
    fn octal(&mut self, mut code: u32, max: usize) -> Result<char> {
        for _ in 0..max {
            let Some(digit) = self.chars.peek().and_then(|c| c.to_digit(8)) else {
                break;
            };
            self.chars.next();
            code = code * 8 + digit;
        }
        char::from_u32(code).ok_or_else(|| invalid("invalid escape \\ sequence"))
    }

    /// Reads a number after a backslash that begins with `first`, which is not zero. As in
    /// PostgreSQL it is a back reference if there are that many groups, or if it has one digit.
    fn octal_or_reference(&mut self, first: char) -> Result<char> {
        let mut digits = String::from(first);
        let mut ahead = self.chars.clone();
        while let Some(digit) = ahead.next_if(char::is_ascii_digit) {
            digits.push(digit);
        }
        let number = digits.parse::<u32>().unwrap_or(u32::MAX);
        if number <= self.groups {
            return Err(unsupported("back references"));
        }
        match first.to_digit(8) {
            Some(code) if digits.len() > 1 => self.octal(code, 2),
            _ => Err(invalid("invalid backreference number")),
        }
    }

    /// Returns the characters of a class as items of a bracket expression. Upper and lower case
    /// and letters are those of Unicode, like for `lower`.
    fn class(&self, name: &str) -> Result<&'static str> {
        Ok(match name {
            "alpha" => r"\p{Alphabetic}",
            // As in PostgreSQL, since either case matches.
            "upper" | "lower" if self.ignore_case => r"\p{Alphabetic}",
            "upper" => r"\p{Uppercase}",
            "lower" => r"\p{Lowercase}",
            "digit" => "0-9",
            "alnum" => r"\p{Alphabetic}0-9",
            "word" => r"\p{Alphabetic}0-9_",
            "xdigit" => "0-9A-Fa-f",
            "space" => r"\p{White_Space}",
            "blank" => r"\t\p{Zs}",
            "cntrl" => r"\p{Cc}",
            "punct" => r"\p{P}\p{S}",
            "graph" => r"\p{L}\p{M}\p{N}\p{P}\p{S}\p{Cf}\p{Co}",
            "print" => r"\p{L}\p{M}\p{N}\p{P}\p{S}\p{Cf}\p{Co}\p{Zs}",
            _ => return Err(invalid("invalid character class")),
        })
    }

    /// Reads a bracket expression after the opening bracket.
    fn bracket(&mut self) -> Result<Last> {
        let unbalanced = || invalid("brackets [] not balanced");
        // `[[:<:]]` and `[[:>:]]` stand for the start and end of a word.
        for (word, constraint) in [("[:<:]]", r"\b{start}"), ("[:>:]]", r"\b{end}")] {
            if self.chars.clone().take(word.len()).eq(word.chars()) {
                self.chars.nth(word.len() - 1);
                self.out.push_str(constraint);
                return Ok(Last::Nothing);
            }
        }
        let negated = self.chars.next_if_eq(&'^').is_some();
        self.out.push_str(if negated { "[^" } else { "[" });
        if negated && self.stop_at_newline {
            self.out.push_str(r"\n");
        }
        let mut first = true;
        loop {
            let c = self.chars.next().ok_or_else(unbalanced)?;
            if c == ']' && !first {
                break;
            }
            // Only allowed at the start and the end, and to end a range.
            if c == '-' && !first && self.chars.peek() != Some(&']') {
                return Err(invalid("invalid character range"));
            }
            first = false;
            let Some(from) = self.bracket_item(c)? else {
                // A class cannot begin a range.
                if self.chars.peek() == Some(&'-') && self.chars.clone().nth(1) != Some(']') {
                    return Err(invalid("invalid character range"));
                }
                continue;
            };
            let is_range =
                self.chars.peek() == Some(&'-') && self.chars.clone().nth(1) != Some(']');
            self.literal(from);
            if !is_range {
                continue;
            }
            self.chars.next();
            let c = self.chars.next().ok_or_else(unbalanced)?;
            let to = (self.bracket_item(c)?)
                .filter(|to| *to >= from)
                .ok_or_else(|| invalid("invalid character range"))?;
            self.out.push('-');
            self.literal(to);
        }
        self.out.push(']');
        Ok(Last::Atom)
    }

    /// Reads an item in brackets that begins with `c`. Returns `None` if it was a class, which
    /// is already written.
    fn bracket_item(&mut self, c: char) -> Result<Option<char>> {
        match c {
            '\\' => {
                let c = self.escaped_char()?;
                if matches!(c, 'd' | 's' | 'w' | 'D' | 'S' | 'W') {
                    self.shorthand(c)?;
                    return Ok(None);
                }
                self.char_escape(c).map(Some)
            }
            '[' if matches!(self.chars.peek(), Some(':' | '.' | '=')) => {
                let kind = self.escaped_char()?;
                let mut name = String::new();
                loop {
                    let c = self
                        .chars
                        .next()
                        .ok_or_else(|| invalid("brackets [] not balanced"))?;
                    if c == kind && self.chars.next_if_eq(&']').is_some() {
                        break;
                    }
                    name.push(c);
                }
                if kind == ':' {
                    let set = self.class(&name)?;
                    self.out.push_str(set);
                    return Ok(None);
                }
                // `[.a.]` and `[=a=]`. No character has others that are equal to it.
                let mut chars = name.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) => Ok(Some(c)),
                    _ => Err(invalid("invalid collating element")),
                }
            }
            c => Ok(Some(c)),
        }
    }
}

/// Writes a character that stands for itself, also in brackets.
fn push_char(out: &mut String, c: char) {
    if c.is_alphanumeric() {
        out.push(c);
    } else {
        out.push_str(&format!(r"\x{{{:x}}}", u32::from(c)));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(pattern: &str, matching: &[&str], others: &[&str]) {
        for (texts, expected) in [(matching, true), (others, false)] {
            for text in texts {
                let found = is_match(text, pattern, false).unwrap();
                assert_eq!(found, expected, "{pattern:?} on {text:?}");
            }
        }
    }

    #[test]
    fn syntax_is_that_of_postgresql() {
        check(
            "^(people|notes)$",
            &["people", "notes"],
            &["people2", "x\nnotes"],
        );
        check("b", &["abc"], &["B", ""]);
        check("", &["", "a"], &[]);
        check("a||b", &["c"], &[]);
        check("^a.c$", &["abc", "a\nc"], &["ac", "abc\n"]);
        check("^a{2,3}$", &["aa", "aaa"], &["a", "aaaa"]);
        check("^a{2}b{1,}?$", &["aab", "aabbb"], &["ab"]);
        check("^a{,2}$", &["a{,2}"], &["a", "aa"]);
        check("^(ab)*?c+?$", &["ababcc", "c"], &["ab"]);
        check("^(?:a|b)(?#two)c$", &["ac"], &["c"]);
        check(r"^\$\.\{\-\\$", &["$.{-\\"], &[]);
        check(
            r"^\x41\u0042\U00000043\0\012\e\cA$",
            &["ABC\0\n\x1b\x01"],
            &[],
        );
        check(r"^\101$", &["A"], &[]);
        check(r"^\B\b$", &["\\\x08"], &[]);
        check(r"\mcat\M", &["a cat", "cat"], &["concat", "cats"]);
        check("[[:<:]]cat[[:>:]]", &["a cat"], &["cats"]);
        check(r"\Aa\Z", &["a"], &["ba", "a\n"]);
        check(r"a\y", &["a b"], &["ab"]);
        check(r"a\Y", &["ab"], &["a b"]);
        check("a # b", &["a # b"], &["ab"]);
        check("& ~ - &&", &["& ~ - &&"], &[]);
    }

    #[test]
    fn brackets_are_those_of_postgresql() {
        check("^[]a]+$", &["]a"], &["b"]);
        check("^[^]a]$", &["b", "\n"], &["]", "a"]);
        check("^[a-c-]+$", &["ab-"], &["d"]);
        check("^[-a]+$", &["-a"], &["b"]);
        check(r"^[\]\-x]+$", &["]-x"], &["\\"]);
        check("^[a&&b~~[|]+$", &["a&b~[|"], &["-"]);
        check("^[%--]+$", &["%&'()*+,-"], &["."]);
        check(r"^[\d\s_]+$", &["1 _"], &["a"]);
        check(r"^[\D]$", &["a"], &["1"]);
        check(r"^[^\D]$", &["1"], &["a"]);
        check("^[[:alpha:]0-9]+$", &["a1\u{e9}"], &["_"]);
        check("^[[:upper:]]$", &["\u{c9}"], &["\u{e9}"]);
        check("^[[.a.]-[.c.][=x=]]+$", &["abcx"], &["d"]);
        check("^[[:punct:]]+$", &["$.,\u{ab}"], &["a", " "]);
        check(r"^\w\W\d\D\s\S$", &["a-1a a"], &["a-1aaa"]);
        for class in [
            "alnum", "blank", "cntrl", "digit", "graph", "lower", "print", "space",
        ] {
            check(&format!("[[:{class}:]]"), &["\u{7} a1"], &[""]);
        }
    }

    #[test]
    fn options_and_prefixes_apply() {
        assert!(is_match("ABC", "b", true).unwrap());
        assert!(is_match("\u{c9}", "\u{e9}", true).unwrap());
        assert!(!is_match("ABC", "(?c)b", true).unwrap());
        assert!(!is_match("B", "[^b]", true).unwrap());
        assert!(is_match("b", "[[:upper:]]", true).unwrap());
        check("(?i)b", &["ABC"], &[]);
        check("(?n)^b.c$", &["a\nbxc\nd"], &["b\nc"]);
        check("(?p)^b[^x]c$", &["bac"], &["a\nbac", "b\nc"]);
        check(r"(?p)b\Dc", &["bac"], &["b\nc", "b1c"]);
        check("(?w)^b.c$", &["a\nb\nc\nd"], &[]);
        check("(?x)^ a\\ b # note\n [ ]c$", &["a b c"], &["abc"]);
        check("(?q)a.b", &["xa.bx"], &["axb"]);
        check("***=a.b", &["xa.bx"], &["axb"]);
        check("***:(?i)a", &["A"], &[]);
    }

    #[test]
    fn bad_and_unsupported_patterns_are_refused() {
        for (pattern, state) in [
            ("(", "2201B"),
            (")", "2201B"),
            ("(?#a", "2201B"),
            ("[a", "2201B"),
            ("[[:nope:]]", "2201B"),
            ("[b-a]", "2201B"),
            ("[a-c-e]", "2201B"),
            (r"[a-\d]", "2201B"),
            (r"[\d-z]", "2201B"),
            ("*a", "2201B"),
            ("^*", "2201B"),
            ("(*a)", "2201B"),
            ("a|*b", "2201B"),
            ("a**", "2201B"),
            ("a*??", "2201B"),
            ("a{1", "2201B"),
            ("a{2,1}", "2201B"),
            ("a{256}", "2201B"),
            ("a{99999999999}", "2201B"),
            ("a\\", "2201B"),
            (r"\q", "2201B"),
            (r"[\y]", "2201B"),
            (r"\ud800", "2201B"),
            (r"\x1ffffffffff", "2201B"),
            (r"\u12", "2201B"),
            (r"\1", "2201B"),
            ("(?z)a", "2201B"),
            ("***a", "2201B"),
            (r"(a)\1", "0A000"),
            ("(?=a)", "0A000"),
            ("(?!a)", "0A000"),
            ("(?<=a)b", "0A000"),
            ("(?b)a", "0A000"),
        ] {
            let error = is_match("a", pattern, false).unwrap_err();
            assert_eq!(error.sqlstate(), state, "{pattern}: {error}");
        }
    }

    #[test]
    fn hostile_patterns_take_little_time_and_space() {
        let nested = format!("{}a{}", "(".repeat(5_000), ")".repeat(5_000));
        for pattern in [
            "(((a{255}){255}){255}){255}",
            r"(\w{255}){255}",
            &nested,
            &"a".repeat(MAX_LEN + 1),
        ] {
            let error = is_match("a", pattern, false).unwrap_err();
            assert_eq!(error.sqlstate(), "2201B");
        }
        // Would take ages with backtracking.
        let text = "a".repeat(20_000);
        assert!(!is_match(&text, "^(a+)+$b", false).unwrap());
        assert!(!is_match(&text, "(a|aa)+c", false).unwrap());
        assert!(!is_match(&text, "(a*)*(a*)*(a*)*b", false).unwrap());
        for i in 0..CACHED * 2 {
            assert!(is_match("a1", &format!("a|{i}"), false).unwrap());
        }
        assert_eq!(CACHE.with_borrow(Vec::len), CACHED);
    }
}
