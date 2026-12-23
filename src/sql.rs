//! SQL tokens and the cursor that the parsers share. The rules are those of SQLite's own
//! tokenizer, including which keywords may double as names.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Quote {
    None,
    /// `"x"` turns into a string if there is no such column.
    Double,
    /// `[x]` or `` `x` ``.
    Other,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Tok {
    /// Identifier or keyword.
    Id(String, Quote),
    Str(String),
    /// Without digit separators.
    Num(String),
    Blob(Vec<u8>),
    /// A bound parameter; false if it can never be valid.
    Var(bool),
    Sym(&'static str),
    /// Something SQLite does not accept. Always the last token.
    Illegal,
}

/// Keywords that never serve as names.
const RESERVED: [&str; 51] = [
    "add",
    "all",
    "alter",
    "and",
    "as",
    "autoincrement",
    "between",
    "case",
    "check",
    "collate",
    "commit",
    "constraint",
    "create",
    "default",
    "deferrable",
    "delete",
    "distinct",
    "drop",
    "else",
    "escape",
    "exists",
    "foreign",
    "from",
    "group",
    "having",
    "in",
    "index",
    "insert",
    "into",
    "is",
    "isnull",
    "join",
    "limit",
    "not",
    "nothing",
    "notnull",
    "null",
    "on",
    "or",
    "order",
    "primary",
    "references",
    "returning",
    "select",
    "set",
    "table",
    "then",
    "to",
    "transaction",
    "unique",
    "update",
];
const RESERVED_TOO: [&str; 7] = ["using", "values", "when", "where", "except", "intersect", "union"];
/// Allowed as names of things, but not as words of a type or collation.
pub fn is_join_word(s: &str) -> bool {
    listed(s, &JOIN)
}

const JOIN: [&str; 7] = ["cross", "full", "inner", "left", "natural", "outer", "right"];

fn listed(word: &str, list: &[&str]) -> bool {
    list.iter().any(|w| word.eq_ignore_ascii_case(w))
}

impl Tok {
    pub fn is_kw(&self, kw: &str) -> bool {
        matches!(self, Tok::Id(s, Quote::None) if s.eq_ignore_ascii_case(kw))
    }
    pub fn is_sym(&self, s: &str) -> bool {
        matches!(self, Tok::Sym(x) if *x == s)
    }
    /// The name of a table, column and the like. String literals are accepted as well.
    pub fn name(&self) -> Option<&str> {
        match self {
            Tok::Id(s, Quote::None) if listed(s, &RESERVED) || listed(s, &RESERVED_TOO) => None,
            Tok::Id(s, _) | Tok::Str(s) => Some(s),
            _ => None,
        }
    }
    /// A word of a type name, or the name of a collation.
    pub fn plain_name(&self) -> Option<&str> {
        match self {
            Tok::Id(s, Quote::None) if is_join_word(s) || s.eq_ignore_ascii_case("indexed") => None,
            _ => self.name(),
        }
    }
}

const SYMS: [&str; 26] = [
    "->>", "->", "||", "<<", ">>", "<=", "<>", "<", ">=", ">", "==", "=", "!=", "(", ")", ",", ".", ";", "+", "-", "*",
    "/", "%", "&", "|", "~",
];

fn is_id(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$') || c >= 0x80
}

/// Tokens and where they are in the text.
pub struct Tokens<'s> {
    sql: &'s str,
    toks: Vec<Tok>,
    at: Vec<(usize, usize)>,
}

impl std::ops::Deref for Tokens<'_> {
    type Target = [Tok];

    fn deref(&self) -> &[Tok] {
        &self.toks
    }
}

pub fn tokenize(sql: &str) -> Tokens<'_> {
    // To SQLite, a NUL character ends the statement.
    let sql = sql.split('\0').next().unwrap_or_default();
    let mut out = Tokens { sql, toks: vec![], at: vec![] };
    let mut i = 0;
    while i < sql.len() {
        let start = i;
        match token(sql, &mut i) {
            Some(Some(t)) => {
                out.toks.push(t);
                out.at.push((start, i));
            }
            Some(None) => {}
            None => {
                out.toks.push(Tok::Illegal);
                break;
            }
        }
    }
    // Newer versions of SQLite allow nothing after the end of the statement.
    if out.last().is_some_and(|t| t.is_sym(";")) && !sql.ends_with(';') {
        out.toks.push(Tok::Illegal);
    }
    out
}

/// `Some(None)` for spaces and comments, `None` for an illegal token.
fn token(sql: &str, at: &mut usize) -> Option<Option<Tok>> {
    let b = &sql.as_bytes()[*at..];
    let c = b[0];
    let get = |i: usize| b.get(i).copied().unwrap_or(0);
    let run = |from: usize, f: &dyn Fn(u8) -> bool| b[from..].iter().position(|&c| !f(c)).map_or(b.len(), |n| from + n);
    let (tok, len) = match c {
        // A vertical tab is a space only after another one.
        b' ' | b'\t' | b'\n' | b'\r' | b'\x0c' => (None, run(1, &|c| c == b' ' || (9..14).contains(&c))),
        b'-' if get(1) == b'-' => (None, run(2, &|c| c != b'\n')),
        b'/' if get(1) == b'*' && b.len() > 2 => (None, sql[*at + 2..].find("*/").map_or(b.len(), |n| n + 4)),
        0xef if b.starts_with(b"\xef\xbb\xbf") => (None, 3),
        b'\'' | b'"' | b'`' | b'[' => {
            let (s, len) = quoted(&sql[*at..])?;
            let tok = match c {
                b'\'' => Tok::Str(s),
                b'"' => Tok::Id(s, Quote::Double),
                _ => Tok::Id(s, Quote::Other),
            };
            (Some(tok), len)
        }
        b'x' | b'X' if get(1) == b'\'' => {
            let end = run(2, &|c| c.is_ascii_hexdigit());
            if get(end) != b'\'' || end % 2 != 0 {
                return None;
            }
            let nib = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
            (Some(Tok::Blob(b[2..end].chunks(2).map(|p| nib(p[0]) << 4 | nib(p[1])).collect())), end + 1)
        }
        _ if c.is_ascii_digit() || (c == b'.' && get(1).is_ascii_digit()) => {
            let digit = |c: u8| c.is_ascii_digit() || c == b'_';
            let hex = c == b'0' && matches!(get(1), b'x' | b'X') && get(2).is_ascii_hexdigit();
            let mut end = if hex { run(3, &|c| c.is_ascii_hexdigit() || c == b'_') } else { run(0, &digit) };
            if !hex {
                if get(end) == b'.' {
                    end = run(end + 1, &digit);
                }
                let sign = usize::from(matches!(get(end + 1), b'+' | b'-'));
                if matches!(get(end), b'e' | b'E') && get(end + 1 + sign).is_ascii_digit() {
                    end = run(end + 1 + sign, &digit);
                }
            }
            let part = |c: u8| if hex { c.is_ascii_hexdigit() } else { c.is_ascii_digit() };
            let separates = |i: usize| i > 0 && part(b[i - 1]) && part(get(i + 1));
            if is_id(get(end)) || !(0..end).all(|i| b[i] != b'_' || separates(i)) {
                return None;
            }
            (Some(Tok::Num(sql[*at..*at + end].replace('_', ""))), end)
        }
        b'?' => {
            let end = run(1, &|c| c.is_ascii_digit());
            let n = &sql[*at + 1..*at + end];
            (Some(Tok::Var(n.is_empty() || n.parse().is_ok_and(|n: u32| (1..=32766).contains(&n)))), end)
        }
        b'$' | b'@' | b':' | b'#' => {
            let end = run(1, &is_id);
            // The Tcl forms $a(b) and $a::b are not worth supporting.
            if end == 1 || matches!(get(end), b'(' | b':') {
                return None;
            }
            (Some(Tok::Var(!(c == b'#' && get(1).is_ascii_digit()))), end)
        }
        _ if is_id(c) => {
            let end = run(0, &is_id);
            (Some(Tok::Id(sql[*at..*at + end].to_string(), Quote::None)), end)
        }
        _ => {
            let s = SYMS.iter().find(|s| b.starts_with(s.as_bytes()))?;
            (Some(Tok::Sym(s)), s.len())
        }
    };
    *at += len;
    Some(tok)
}

/// The text of a quoted token and its full length.
fn quoted(sql: &str) -> Option<(String, usize)> {
    let mut it = sql.char_indices().peekable();
    let close = match it.next()?.1 {
        '[' => ']',
        q => q,
    };
    let mut out = String::new();
    while let Some((n, c)) = it.next() {
        if c != close {
            out.push(c);
        } else if close != ']' && it.peek().is_some_and(|&(_, c)| c == close) {
            it.next();
            out.push(close);
        } else {
            return Some((out, n + 1));
        }
    }
    None
}

/// Cursor over tokens.
pub struct Cur<'t> {
    pub t: &'t Tokens<'t>,
    pub i: usize,
    /// The height of the highest expression so far.
    pub high: u32,
}

impl<'t> Cur<'t> {
    /// The text of the tokens from number `from` up to here, with any comments between them.
    pub fn text(&self, from: usize) -> &'t str {
        match (self.t.at.get(from), self.i.checked_sub(1).and_then(|i| self.t.at.get(i))) {
            (Some((a, _)), Some((_, b))) if a < b => &self.t.sql[*a..*b],
            _ => "",
        }
    }

    pub fn new(t: &'t Tokens<'t>) -> Cur<'t> {
        Cur { t, i: 0, high: 0 }
    }
    pub fn peek(&self) -> Option<&'t Tok> {
        self.t.get(self.i)
    }
    pub fn peek2(&self) -> Option<&'t Tok> {
        self.t.get(self.i + 1)
    }
    pub fn next(&mut self) -> Option<&'t Tok> {
        self.i += 1;
        self.t.get(self.i - 1)
    }
    pub fn at(&self, kw: &str) -> bool {
        self.peek().is_some_and(|t| t.is_kw(kw))
    }
    pub fn at_sym(&self, s: &str) -> bool {
        self.peek().is_some_and(|t| t.is_sym(s))
    }
    fn skip_if(&mut self, hit: bool) -> bool {
        self.i += usize::from(hit);
        hit
    }
    pub fn kw(&mut self, kw: &str) -> bool {
        self.skip_if(self.at(kw))
    }
    pub fn sym(&mut self, s: &str) -> bool {
        self.skip_if(self.at_sym(s))
    }
    /// Consumes all the given keywords, which must follow.
    pub fn need(&mut self, words: &[&str]) -> Option<()> {
        words.iter().all(|w| self.kw(w)).then_some(())
    }
    pub fn need_sym(&mut self, s: &str) -> Option<()> {
        self.sym(s).then_some(())
    }
    pub fn one_of(&mut self, words: &[&str]) -> Option<usize> {
        words.iter().position(|w| self.kw(w))
    }
    pub fn name(&mut self) -> Option<&'t str> {
        self.next()?.name()
    }
    /// The end of the statement, with or without a semicolon.
    pub fn end(&self) -> Option<()> {
        (self.i == self.t.len() || self.at_sym(";") && self.i + 1 == self.t.len()).then_some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens() {
        let id = |s: &str| Tok::Id(s.into(), Quote::None);
        assert_eq!(
            tokenize("a--x\n\"b\"\"c\"/* */[d]'e''f'x'0A'1_0.5e-3 0x1F->>?1 $v\0 junk").toks,
            [
                id("a"),
                Tok::Id("b\"c".into(), Quote::Double),
                Tok::Id("d".into(), Quote::Other),
                Tok::Str("e'f".into()),
                Tok::Blob(vec![10]),
                Tok::Num("10.5e-3".into()),
                Tok::Num("0x1F".into()),
                Tok::Sym("->>"),
                Tok::Var(true),
                Tok::Var(true),
            ]
        );
        assert_eq!(tokenize("a /* open").toks, [id("a")]);
        assert_eq!(tokenize("a \x0b\t\x0bb").toks, [id("a"), id("b")]);
        for bad in ["'a", "x'1'", "x'0g'", "1a", "1_", "1__0", "0x", "1.5e", "!", "\x0b", "{", "$", "[a", "1$"] {
            assert_eq!(tokenize(bad).last(), Some(&Tok::Illegal), "{bad}");
        }
    }

    #[test]
    fn names() {
        let t = |s: &str| tokenize(s).toks.remove(0);
        assert!(t("select").name().is_none() && t("\"select\"").name().is_some() && t("key").name().is_some());
        assert!(t("left").name().is_some() && t("left").plain_name().is_none() && t("'x'").plain_name().is_some());
    }
}
