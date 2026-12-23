//! SQL tokenizer and a small expression evaluator for partial-index and CHECK conditions.
//!
//! Only expressions whose meaning is certain are evaluated. Everything else is
//! reported as unsupported by the parser, and the caller says so in its output.

use crate::value::{Coll, Encoding, Val, compare, portable_decimal, text_to_number};
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Clone, PartialEq, Debug)]
pub enum Tok {
    /// Identifier or keyword; `true` when it was quoted.
    Id(String, bool),
    Str(String),
    Num(String),
    Blob(Vec<u8>),
    Sym(&'static str),
}

impl Tok {
    pub fn is_kw(&self, kw: &str) -> bool {
        matches!(self, Tok::Id(s, false) if s.eq_ignore_ascii_case(kw))
    }
    pub fn is_sym(&self, s: &str) -> bool {
        matches!(self, Tok::Sym(x) if *x == s)
    }
    /// A name: SQLite also accepts string literals where a name is required.
    pub fn name(&self) -> Option<&str> {
        match self {
            Tok::Id(s, _) | Tok::Str(s) => Some(s),
            _ => None,
        }
    }
}

const SYMS: [&str; 28] = [
    "->>", "->", "||", "<<", ">>", "<=", "<>", "<", ">=", ">", "==", "=", "!=", "(", ")", ",", ".", ";", "+", "-", "*",
    "/", "%", "&", "|", "~", "?", ":",
];

pub fn tokenize(sql: &str) -> Option<Vec<Tok>> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
        } else if b[i..].starts_with(b"--") {
            i = b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |n| i + n);
        } else if b[i..].starts_with(b"/*") {
            i = sql[i + 2..].find("*/").map_or(b.len(), |n| i + n + 4);
        } else if matches!(c, b'\'' | b'"' | b'`' | b'[') {
            let (s, end) = quoted(sql, i)?;
            i = end;
            out.push(if c == b'\'' { Tok::Str(s) } else { Tok::Id(s, true) });
        } else if matches!(c, b'x' | b'X') && b.get(i + 1) == Some(&b'\'') {
            let (s, end) = quoted(sql, i + 1)?;
            i = end;
            let hex = s.as_bytes();
            if hex.len() % 2 != 0 {
                return None;
            }
            let nib = |c: u8| (c as char).to_digit(16);
            let v: Option<Vec<u8>> = hex.chunks(2).map(|p| Some((nib(p[0])? << 4 | nib(p[1])?) as u8)).collect();
            out.push(Tok::Blob(v?));
        } else if c.is_ascii_digit() || (c == b'.' && b.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let st = i;
            let hex = c == b'0' && matches!(b.get(i + 1), Some(b'x' | b'X'));
            while i < b.len()
                && (b[i].is_ascii_alphanumeric()
                    || matches!(b[i], b'.' | b'_')
                    || (!hex && matches!(b[i], b'+' | b'-') && matches!(b[i - 1], b'e' | b'E')))
            {
                i += 1;
            }
            // SQLite allows no name directly after a number, nor letters within one.
            let n = &sql[st..i];
            let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit() || c == b'_');
            let (mantissa, exp) = n.split_once(['e', 'E']).unwrap_or((n, "0"));
            let valid = if hex {
                n.len() > 2 && n[2..].bytes().all(|c| c.is_ascii_hexdigit() || c == b'_')
            } else {
                mantissa.splitn(2, '.').all(digits) && !exp.is_empty() && digits(exp.trim_start_matches(['+', '-']))
            };
            if !valid || b.get(i).is_some_and(|&c| c >= 0x80 || c == b'$') {
                return None;
            }
            out.push(Tok::Num(sql[st..i].to_string()));
        } else if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            let st = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || matches!(b[i], b'_' | b'$') || b[i] >= 0x80) {
                i += 1;
            }
            out.push(Tok::Id(sql[st..i].to_string(), false));
        } else {
            let s = SYMS.iter().find(|s| b[i..].starts_with(s.as_bytes()))?;
            i += s.len();
            out.push(Tok::Sym(s));
        }
    }
    Some(out)
}

fn quoted(sql: &str, start: usize) -> Option<(String, usize)> {
    let close = match sql[start..].chars().next()? {
        '[' => ']',
        q => q,
    };
    let mut out = String::new();
    let mut it = sql[start + 1..].char_indices().peekable();
    while let Some((n, c)) = it.next() {
        if c != close {
            out.push(c);
        } else if close != ']' && it.peek().is_some_and(|&(_, c)| c == close) {
            it.next();
            out.push(close);
        } else {
            return Some((out, start + 1 + n + 1));
        }
    }
    None
}

/// Index just past the parenthesis matching the one at `open`.
pub fn close_paren(t: &[Tok], open: usize) -> Option<usize> {
    let mut depth = 0;
    for (i, k) in t.iter().enumerate().skip(open) {
        if k.is_sym("(") {
            depth += 1;
        } else if k.is_sym(")") {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
    }
    None
}

pub fn split_commas(t: &[Tok]) -> Vec<&[Tok]> {
    let mut depth = 0;
    t.split(|k| {
        if k.is_sym("(") {
            depth += 1;
        } else if k.is_sym(")") {
            depth -= 1;
        }
        depth == 0 && k.is_sym(",")
    })
    .collect()
}

pub fn strip_parens(mut t: &[Tok]) -> &[Tok] {
    while t.first().is_some_and(|k| k.is_sym("(")) && close_paren(t, 0) == Some(t.len()) {
        t = &t[1..t.len() - 1];
    }
    t
}

/// A rough syntax check for expressions that are not evaluated. False if a word is neither a
/// column, a function, nor a keyword: SQLite would refuse such a definition.
pub fn plausible(t: &[Tok], is_col: &dyn Fn(&str) -> bool) -> bool {
    const WORDS: [&str; 27] = [
        "and", "or", "not", "is", "null", "isnull", "notnull", "in", "like", "glob", "regexp", "match", "between",
        "collate", "case", "when", "then", "else", "end", "as", "escape", "distinct", "from", "true", "false",
        "filter", "where",
    ];
    if let [Tok::Id(name, true), rest @ ..] = t
        && !is_col(name)
        && !rest.first().is_some_and(|k| k.is_sym("(") || k.is_sym("."))
    {
        return false;
    }
    let sign = |k: &Tok| ["-", "+", "~", "("].iter().any(|s| k.is_sym(s));
    if t.first().is_some_and(|k| matches!(k, Tok::Sym(_)) && !sign(k))
        || t.last().is_some_and(|k| matches!(k, Tok::Sym(_)) && !k.is_sym(")"))
    {
        return false;
    }
    let mut depth = 0i64;
    let mut type_depth = None;
    for (i, k) in t.iter().enumerate() {
        if k.is_sym("(") {
            depth += 1;
        } else if k.is_sym(")") {
            depth -= 1;
            if type_depth.is_some_and(|d| depth < d) {
                type_depth = None;
            }
        }
        if depth < 0 {
            return false;
        }
        let Tok::Id(name, false) = k else { continue };
        let before = i.checked_sub(1).map(|i| &t[i]);
        let after = t.get(i + 1);
        if k.is_kw("as") {
            // CAST(x AS TYPE NAME)
            type_depth = Some(depth);
        }
        let ok = type_depth.is_some()
            || WORDS.iter().any(|w| k.is_kw(w))
            || is_col(name)
            || name.to_ascii_lowercase().starts_with("current_")
            || after.is_some_and(|a| a.is_sym("(") || a.is_sym("."))
            || before.is_some_and(|b| b.is_kw("collate"));
        // Two operands in a row, as in "a COLLETE b".
        let operand = |t: &Tok| !matches!(t, Tok::Sym(_)) && !WORDS.iter().any(|w| t.is_kw(w));
        let twice = type_depth.is_none()
            && operand(k)
            && before.is_some_and(operand)
            && !(i >= 2 && t[i - 2].is_kw("collate"));
        if !ok || twice {
            return false;
        }
    }
    depth == 0
}

/// A literal value, optionally signed. Text is stored in the database encoding.
pub fn literal(t: &[Tok], enc: Encoding) -> Option<Val<'static>> {
    let t = strip_parens(t);
    let (neg, t) = match t.first()? {
        Tok::Sym("-") => (true, &t[1..]),
        Tok::Sym("+") => (false, &t[1..]),
        _ => (false, t),
    };
    let signed = neg;
    let [k] = t else { return None };
    match k {
        Tok::Num(n) => {
            let s = if signed { format!("-{n}") } else { n.clone() };
            // Keep the written type: 1.0 is a real, 1 is an integer.
            if n.bytes().all(|c| c.is_ascii_digit()) {
                return s.parse().map(Val::Int).ok();
            }
            portable_decimal(n).then(|| text_to_number(s.as_bytes()))??;
            s.parse().map(Val::Real).ok()
        }
        _ if signed => None,
        Tok::Str(s) => Some(Val::Text(Cow::Owned(enc.encode(s)))),
        Tok::Blob(b) => Some(Val::Blob(Cow::Owned(b.clone()))),
        k if k.is_kw("null") => Some(Val::Null),
        k if k.is_kw("true") => Some(Val::Int(1)),
        k if k.is_kw("false") => Some(Val::Int(0)),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Affinity {
    Blob,
    Text,
    Numeric,
    Integer,
    Real,
}

impl Affinity {
    pub fn is_numeric(self) -> bool {
        matches!(self, Affinity::Numeric | Affinity::Integer | Affinity::Real)
    }
}

/// What the evaluator needs to know about a column.
pub struct ColInfo {
    pub index: usize,
    pub affinity: Affinity,
    pub coll: Coll,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Is,
    IsNot,
}

#[derive(Debug, Clone)]
pub enum Pred {
    Const(Option<bool>),
    IsNull(usize),
    Truth(usize),
    Cmp(usize, Op, Val<'static>, Coll),
    CmpCols(usize, Op, usize, Coll),
    In(usize, Vec<Val<'static>>, Coll),
    Not(Box<Pred>),
    And(Vec<Pred>),
    Or(Vec<Pred>),
}

/// The value could not be interpreted with certainty.
#[derive(Debug)]
pub struct Unsure;

impl Pred {
    /// Three-valued logic; `Ok(None)` is SQL NULL.
    pub fn eval<'v>(&self, get: &dyn Fn(usize) -> Option<&'v Val<'v>>, enc: Encoding) -> Result<Option<bool>, Unsure> {
        let val = |c: usize| get(c).ok_or(Unsure);
        let test = |a: &Val, op: Op, b: &Val, coll: &Coll| -> Result<Option<bool>, Unsure> {
            if a.is_null() || b.is_null() {
                return Ok(match op {
                    Op::Is => Some(a.is_null() == b.is_null()),
                    Op::IsNot => Some(a.is_null() != b.is_null()),
                    _ => None,
                });
            }
            let o = compare(a, b, coll, enc).ok_or(Unsure)?;
            Ok(Some(match op {
                Op::Eq | Op::Is => o == Ordering::Equal,
                Op::Ne | Op::IsNot => o != Ordering::Equal,
                Op::Lt => o == Ordering::Less,
                Op::Le => o != Ordering::Greater,
                Op::Gt => o == Ordering::Greater,
                Op::Ge => o != Ordering::Less,
            }))
        };
        Ok(match self {
            Pred::Const(b) => *b,
            Pred::IsNull(c) => Some(val(*c)?.is_null()),
            Pred::Truth(c) => match val(*c)? {
                Val::Null => None,
                Val::Int(i) => Some(*i != 0),
                Val::Real(r) => Some(*r != 0.0),
                _ => return Err(Unsure),
            },
            Pred::Cmp(c, op, lit, coll) => test(val(*c)?, *op, lit, coll)?,
            Pred::CmpCols(a, op, b, coll) => test(val(*a)?, *op, val(*b)?, coll)?,
            Pred::In(c, list, coll) => {
                let v = val(*c)?;
                let mut res = Some(false);
                for x in list {
                    match test(v, Op::Eq, x, coll)? {
                        Some(true) => return Ok(Some(true)),
                        None => res = None,
                        _ => {}
                    }
                }
                res
            }
            Pred::Not(p) => p.eval(get, enc)?.map(|b| !b),
            Pred::And(ps) | Pred::Or(ps) => {
                let stop = matches!(self, Pred::Or(_));
                let mut res = Some(!stop);
                let mut unsure = false;
                for p in ps {
                    match p.eval(get, enc) {
                        Ok(Some(b)) if b == stop => return Ok(Some(stop)),
                        Ok(None) => res = None,
                        Err(Unsure) => unsure = true,
                        _ => {}
                    }
                }
                if unsure {
                    return Err(Unsure);
                }
                res
            }
        })
    }

    pub fn parse(t: &[Tok], cols: &dyn Fn(&str) -> Option<ColInfo>, enc: Encoding) -> Option<Pred> {
        let mut p = Parser { t, i: 0, cols, enc };
        let r = p.or()?;
        (p.i == t.len()).then_some(r)
    }
}

struct Parser<'t> {
    t: &'t [Tok],
    i: usize,
    cols: &'t dyn Fn(&str) -> Option<ColInfo>,
    enc: Encoding,
}

enum Operand {
    Col(ColInfo),
    Lit(Val<'static>),
}

impl Parser<'_> {
    fn kw(&mut self, k: &str) -> bool {
        let hit = self.t.get(self.i).is_some_and(|t| t.is_kw(k));
        self.i += usize::from(hit);
        hit
    }

    fn or(&mut self) -> Option<Pred> {
        let mut v = vec![self.and()?];
        while self.kw("or") {
            v.push(self.and()?);
        }
        Some(if v.len() == 1 { v.remove(0) } else { Pred::Or(v) })
    }

    fn and(&mut self) -> Option<Pred> {
        let mut v = vec![self.not()?];
        while self.kw("and") {
            v.push(self.not()?);
        }
        Some(if v.len() == 1 { v.remove(0) } else { Pred::And(v) })
    }

    fn not(&mut self) -> Option<Pred> {
        if self.kw("not") { Some(Pred::Not(Box::new(self.not()?))) } else { self.term() }
    }

    fn operand(&mut self) -> Option<Operand> {
        let t = self.t.get(self.i)?;
        if let Tok::Id(n, quoted) = t {
            // Function calls, qualified names and unknown names are not supported.
            if !self.t.get(self.i + 1).is_some_and(|n| n.is_sym("(") || n.is_sym(".")) {
                if let Some(c) = (self.cols)(n) {
                    self.i += 1;
                    return Some(Operand::Col(c));
                }
                if *quoted {
                    // Legacy: an unknown "name" is a string literal.
                    self.i += 1;
                    return Some(Operand::Lit(Val::Text(Cow::Owned(self.enc.encode(n)))));
                }
            }
        }
        let len = 1 + usize::from(t.is_sym("-") || t.is_sym("+"));
        let v = literal(self.t.get(self.i..self.i + len)?, self.enc)?;
        self.i += len;
        Some(Operand::Lit(v))
    }

    fn term(&mut self) -> Option<Pred> {
        if self.t.get(self.i)?.is_sym("(") {
            // Either a parenthesised condition or a parenthesised operand; only the former is supported,
            // plus "(col)" followed by nothing that would make it an operand.
            let end = close_paren(self.t, self.i)?;
            let sub = Pred::parse(&self.t[self.i + 1..end - 1], self.cols, self.enc)?;
            self.i = end;
            let ends = self.t.get(end).is_none_or(|k| k.is_kw("and") || k.is_kw("or"));
            return ends.then_some(sub);
        }
        let lhs = self.operand()?;
        let Some(k) = self.t.get(self.i) else { return truth(lhs) };
        if k.is_kw("and") || k.is_kw("or") {
            return truth(lhs);
        }
        if self.kw("isnull") {
            return null_test(lhs, true);
        }
        if self.kw("notnull") {
            return null_test(lhs, false);
        }
        let negated = self.kw("not");
        if negated && self.kw("null") {
            return null_test(lhs, false);
        }
        let wrap = |p| if negated { Pred::Not(Box::new(p)) } else { p };
        if self.kw("in") {
            let Operand::Col(c) = lhs else { return None };
            let end = close_paren(self.t, self.i)?;
            let list: Option<Vec<_>> =
                split_commas(&self.t[self.i + 1..end - 1]).into_iter().map(|t| literal(t, self.enc)).collect();
            let list = list?;
            if list.iter().any(|v| !literal_fits(c.affinity, v)) {
                return None;
            }
            self.i = end;
            return Some(wrap(Pred::In(c.index, list, c.coll)));
        }
        if self.kw("between") {
            let Operand::Col(c) = lhs else { return None };
            let Operand::Lit(lo) = self.operand()? else { return None };
            if !self.kw("and") {
                return None;
            }
            let Operand::Lit(hi) = self.operand()? else { return None };
            if !literal_fits(c.affinity, &lo) || !literal_fits(c.affinity, &hi) {
                return None;
            }
            return Some(wrap(Pred::And(vec![
                Pred::Cmp(c.index, Op::Ge, lo, c.coll.clone()),
                Pred::Cmp(c.index, Op::Le, hi, c.coll),
            ])));
        }
        if negated {
            return None;
        }
        let op = if self.kw("is") {
            let not = self.kw("not");
            if self.t.get(self.i).is_some_and(|t| t.is_kw("distinct") || t.is_kw("true") || t.is_kw("false")) {
                return None;
            }
            if not { Op::IsNot } else { Op::Is }
        } else {
            let Tok::Sym(s) = self.t.get(self.i)? else { return None };
            self.i += 1;
            match *s {
                "=" | "==" => Op::Eq,
                "<>" | "!=" => Op::Ne,
                "<" => Op::Lt,
                "<=" => Op::Le,
                ">" => Op::Gt,
                ">=" => Op::Ge,
                _ => return None,
            }
        };
        let rhs = self.operand()?;
        // Anything but AND/OR/end here means the operand was part of a larger expression.
        if self.t.get(self.i).is_some_and(|k| !k.is_kw("and") && !k.is_kw("or")) {
            return None;
        }
        match (lhs, rhs) {
            (Operand::Col(c), Operand::Lit(v)) => {
                literal_fits(c.affinity, &v).then_some(Pred::Cmp(c.index, op, v, c.coll))
            }
            (Operand::Lit(v), Operand::Col(c)) => {
                let op = match op {
                    Op::Lt => Op::Gt,
                    Op::Le => Op::Ge,
                    Op::Gt => Op::Lt,
                    Op::Ge => Op::Le,
                    o => o,
                };
                literal_fits(c.affinity, &v).then_some(Pred::Cmp(c.index, op, v, c.coll))
            }
            (Operand::Col(a), Operand::Col(b)) => {
                let same = a.affinity == b.affinity || (a.affinity.is_numeric() && b.affinity.is_numeric());
                same.then_some(Pred::CmpCols(a.index, op, b.index, a.coll))
            }
            _ => None,
        }
    }
}

/// True when comparing the column with the literal involves no type conversion.
fn literal_fits(a: Affinity, v: &Val) -> bool {
    match v {
        Val::Null | Val::Blob(_) => true,
        Val::Int(_) | Val::Real(_) => a != Affinity::Text,
        Val::Text(_) => !a.is_numeric(),
    }
}

fn truth(o: Operand) -> Option<Pred> {
    Some(match o {
        Operand::Col(c) => Pred::Truth(c.index),
        Operand::Lit(Val::Null) => Pred::Const(None),
        Operand::Lit(Val::Int(i)) => Pred::Const(Some(i != 0)),
        _ => return None,
    })
}

fn null_test(o: Operand, want: bool) -> Option<Pred> {
    let Operand::Col(c) = o else { return None };
    let p = Pred::IsNull(c.index);
    Some(if want { p } else { Pred::Not(Box::new(p)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(sql: &str, vals: &[Val<'static>]) -> Option<Result<Option<bool>, Unsure>> {
        let t = tokenize(sql).unwrap();
        let cols = |n: &str| {
            let index = ["i", "t", "b"].iter().position(|c| n.eq_ignore_ascii_case(c))?;
            let affinity = [Affinity::Integer, Affinity::Text, Affinity::Blob][index];
            Some(ColInfo { index, affinity, coll: Coll::Binary })
        };
        let p = Pred::parse(&t, &cols, Encoding::Utf8)?;
        Some(p.eval(&|c| vals.get(c), Encoding::Utf8))
    }

    #[test]
    fn evaluates_simple_conditions() {
        let v = [Val::Int(5), Val::Text(Cow::Borrowed(b"abc")), Val::Null];
        for (sql, want) in [
            ("i = 5", Some(true)),
            ("i > 5 OR t = 'abc'", Some(true)),
            ("(i > 5) AND t = 'abc'", Some(false)),
            ("b IS NULL AND i NOT IN (1, 2)", Some(true)),
            ("b = 1", None),
            ("NOT b = 1", None),
            ("b NOT NULL", Some(false)),
            ("i BETWEEN 1 AND 5 AND t <> 'x'", Some(true)),
            ("-1 < i", Some(true)),
            ("i", Some(true)),
        ] {
            assert_eq!(run(sql, &v).expect(sql).unwrap(), want, "{sql}");
        }
    }

    #[test]
    fn plausibility() {
        let ok = |s: &str| plausible(&tokenize(s).unwrap(), &|n| ["a", "b"].contains(&n));
        for s in ["lower(a) || b", "CAST(a AS VARCHAR(10)) + 1", "a COLLATE custom", "CASE WHEN a THEN b ELSE 1 END", "json_extract(a, '$.x')", "a IS NOT NULL AND t.b > 'q'"] {
            assert!(ok(s), "{s}");
        }
        for s in ["c + 1", "a COLLETE b", "a c", "lower(c)", "a b", "(a", "[c]", "%", "a +", "a |O b"] {
            assert!(!ok(s), "{s}");
        }
    }

    #[test]
    fn refuses_what_it_does_not_understand() {
        for sql in ["i + 1 > 3", "length(t) > 2", "t = 5", "i = '5'", "i = 5 + 1", "t LIKE 'a%'", "x.i = 5", "nope = 1", "(i) = 5"] {
            assert!(run(sql, &[]).is_none(), "{sql}");
        }
    }
}
