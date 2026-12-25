//! Looks up values in JSON text, for `json_extract()`, `->` and `->>`.
//!
//! Only text in the strict form of RFC 8259 is read. For anything else, versions of SQLite differ: some take JSON5,
//! others stop with an error.

use crate::value::{Val, portable_decimal};
use std::borrow::Cow;

/// Enough for real data, and less than any version of SQLite allows.
const DEPTH: u32 = 100;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Step<'a> {
    Key(&'a str),
    Index(usize),
    /// Counted from the end, where 1 is the last.
    Last(usize),
}

/// A path such as `$.a."b c"[0][#-1]`. `None` for what is wrong or not certain.
pub fn path(p: &str) -> Option<Vec<Step<'_>>> {
    let mut rest = p.strip_prefix('$')?;
    let mut steps = vec![];
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix(".\"") {
            let (key, r) = r.split_once('"')?;
            // Old versions refuse an empty name.
            steps.push(Step::Key(Some(key).filter(|k| !k.is_empty() && !k.contains('\\'))?));
            rest = r;
        } else if let Some(r) = rest.strip_prefix('.') {
            let (key, r) = r.split_at(r.find(['.', '[']).unwrap_or(r.len()));
            let plain = |k: &&str| !k.is_empty() && !k.contains(['"', '\\', ']', '\'']);
            steps.push(Step::Key(Some(key).filter(plain)?));
            rest = r;
        } else {
            let (n, r) = rest.strip_prefix('[')?.split_once(']')?;
            let (digits, step): (_, fn(usize) -> Step<'static>) = match n.strip_prefix("#-") {
                Some(n) => (n, Step::Last),
                None => (n, Step::Index),
            };
            // `parse` would allow a plus.
            let number = Some(digits).filter(|d| d.len() < 10 && d.bytes().all(|c| c.is_ascii_digit()));
            steps.push(step(number?.parse().ok()?));
            rest = r;
        }
    }
    Some(steps)
}

struct Text<'a> {
    s: &'a str,
    at: usize,
}

impl<'a> Text<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.as_bytes().get(self.at).copied()
    }

    fn eat(&mut self, c: u8) -> bool {
        let there = self.peek() == Some(c);
        self.at += usize::from(there);
        there
    }

    fn spaces(&mut self) {
        while self.peek().is_some_and(|c| b" \t\n\r".contains(&c)) {
            self.at += 1;
        }
    }

    /// `c`, perhaps with spaces around it.
    fn sign(&mut self, c: u8) -> bool {
        self.spaces();
        let there = self.eat(c);
        self.spaces();
        there
    }

    fn digits(&mut self) -> Option<()> {
        let from = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        (self.at > from).then_some(())
    }

    fn number(&mut self) -> Option<()> {
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        if self.eat(b'.') {
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _ = self.eat(b'-') || self.eat(b'+');
            self.digits()?;
        }
        Some(())
    }

    /// A string, without its quotes and with all escapes as they are.
    fn string(&mut self) -> Option<&'a str> {
        if !self.eat(b'"') {
            return None;
        }
        let from = self.at;
        loop {
            match self.peek()? {
                b'"' => break,
                b'\\' => {
                    self.at += 2;
                    match self.s.as_bytes().get(self.at - 1)? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            let hex = self.s.as_bytes().get(self.at..self.at + 4)?;
                            hex.iter().all(u8::is_ascii_hexdigit).then_some(())?;
                            self.at += 4;
                        }
                        _ => return None,
                    }
                }
                0..0x20 => return None,
                _ => self.at += 1,
            }
        }
        self.at += 1;
        self.s.get(from..self.at - 1)
    }

    /// Steps over a value.
    fn value(&mut self, depth: u32) -> Option<&'a str> {
        let from = self.at;
        match self.peek()? {
            b'{' => self.members(depth, |_, _| ())?,
            b'[' => self.elements(depth, |_| ())?,
            b'"' => drop(self.string()?),
            b'-' | b'0'..=b'9' => self.number()?,
            _ => {
                let word = ["true", "false", "null"].into_iter().find(|w| self.s[from..].starts_with(w))?;
                self.at += word.len();
            }
        }
        self.s.get(from..self.at)
    }

    fn members(&mut self, depth: u32, mut each: impl FnMut(&'a str, &'a str)) -> Option<()> {
        if depth == DEPTH || !self.sign(b'{') {
            return None;
        }
        if self.eat(b'}') {
            return Some(());
        }
        loop {
            let key = self.string()?;
            self.sign(b':').then_some(())?;
            each(key, self.value(depth + 1)?);
            if !self.sign(b',') {
                return self.eat(b'}').then_some(());
            }
        }
    }

    fn elements(&mut self, depth: u32, mut each: impl FnMut(&'a str)) -> Option<()> {
        if depth == DEPTH || !self.sign(b'[') {
            return None;
        }
        if self.eat(b']') {
            return Some(());
        }
        loop {
            each(self.value(depth + 1)?);
            if !self.sign(b',') {
                return self.eat(b']').then_some(());
            }
        }
    }
}

/// The value in the text, without the spaces around it. `None` if it is no strict JSON.
pub fn valid(s: &str) -> Option<&str> {
    let mut t = Text { s, at: 0 };
    t.spaces();
    let value = t.value(0)?;
    t.spaces();
    (t.at == s.len()).then_some(value)
}

/// What `json_type()` says about a value from [`valid`].
pub fn kind(v: &str) -> &'static str {
    match v.as_bytes().first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        Some(b'"') => "text",
        Some(b't') => "true",
        Some(b'f') => "false",
        Some(b'n') => "null",
        _ if v.contains(['.', 'e', 'E']) => "real",
        _ => "integer",
    }
}

/// How many elements an array from [`valid`] has; 0 for anything else.
pub fn elements(v: &str) -> usize {
    let mut n = 0;
    let _ = Text { s: v, at: 0 }.elements(0, |_| n += 1);
    n
}

/// The value at the end of the path, inside a value from [`valid`]. `None` if it is not certain, `Some(None)` if
/// there is nothing.
pub fn find<'a>(mut value: &'a str, path: &[Step]) -> Option<Option<&'a str>> {
    for step in path {
        let mut t = Text { s: value, at: 0 };
        let mut found = vec![];
        match step {
            Step::Key(want) => {
                if !value.starts_with('{') {
                    return Some(None);
                }
                // Whether "\u0061" is the key a depends on the version.
                let mut escaped = false;
                t.members(0, |key, v| {
                    escaped |= key.contains('\\');
                    if key == *want {
                        found.push(v);
                    }
                })?;
                if escaped || found.len() > 1 {
                    return None;
                }
            }
            Step::Index(_) | Step::Last(_) => {
                if !value.starts_with('[') {
                    return Some(None);
                }
                t.elements(0, |v| found.push(v))?;
                let at = match *step {
                    Step::Last(n) => found.len().checked_sub(n),
                    Step::Index(n) => Some(n),
                    Step::Key(_) => None,
                };
                found = at.and_then(|at| found.get(at)).map(|v| vec![*v]).unwrap_or_default();
            }
        }
        match found.pop() {
            Some(v) => value = v,
            None => return Some(None),
        }
    }
    Some(Some(value))
}

/// A value as JSON, which is written without spaces.
pub fn minified(value: &str) -> String {
    let (mut inside, mut escaped) = (false, false);
    let keep = |c: &char| {
        let space = !inside && matches!(c, ' ' | '\t' | '\n' | '\r');
        inside ^= *c == '"' && !escaped;
        escaped = *c == '\\' && !escaped;
        !space
    };
    value.chars().filter(keep).collect()
}

/// A value as SQL has it, with text in UTF-8. `None` if it is not certain.
pub fn sql(value: &str) -> Option<Val<'static>> {
    Some(match value.as_bytes().first()? {
        b'n' => Val::Null,
        b't' => Val::Int(1),
        b'f' => Val::Int(0),
        b'"' => Val::Text(Cow::Owned(unescaped(value.get(1..value.len() - 1)?)?.into_bytes())),
        b'{' | b'[' => Val::Text(Cow::Owned(minified(value).into_bytes())),
        _ if value.contains(['.', 'e', 'E']) => Val::Real(Some(value).filter(|v| portable_decimal(v))?.parse().ok()?),
        // Too large, it becomes a floating-point number.
        _ => Val::Int(value.parse().ok().filter(|_| value != "-0")?),
    })
}

fn unescaped(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some((before, after)) = rest.split_once('\\') {
        out.push_str(before);
        let c = after.chars().next()?;
        let mut len = 1;
        out.push(match c {
            'b' => '\x08',
            'f' => '\x0c',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => {
                let unit = |at: usize| u32::from_str_radix(after.get(at..at + 4)?, 16).ok();
                len = 5;
                let mut c = unit(1)?;
                if (0xd800..0xdc00).contains(&c) && after.get(5..7) == Some("\\u") {
                    let low = unit(7).filter(|l| (0xdc00..0xe000).contains(l))?;
                    c = 0x10000 + ((c - 0xd800) << 10) + (low - 0xdc00);
                    len = 11;
                }
                // Not for half a pair, or the end of the text.
                char::from_u32(c).filter(|c| *c != '\0')?
            }
            c => c,
        });
        rest = after.get(len..)?;
    }
    out.push_str(rest);
    Some(out)
}
