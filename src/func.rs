//! Functions of SQLite, as far as their results do not depend on its version.

use crate::expr::{Affinity, Func, Unsure, apply, apply_affinity, is_inf, numeric};
use crate::json::{self, Step};
use crate::value::{Coll, Encoding, Val, compare};
use std::borrow::Cow;
use std::cmp::Ordering;

/// SQLite stops with an error where a result is too long. Its limit can be changed, but nobody needs less than this.
pub const LONGEST: usize = 1_000_000;

/// What SQLite gets as the text of a value. What follows a NUL counts for some functions only, and some versions
/// replace the other two characters.
pub fn plain(v: &Val, enc: Encoding) -> Result<String, Unsure> {
    let Val::Text(t) = apply(v, Some(Affinity::Text), enc)? else { return Err(Unsure) };
    let t = String::from_utf8(enc.decode(&t).into_owned()).map_err(|_| Unsure)?;
    if t.contains(['\0', '\u{fffe}', '\u{ffff}']) { Err(Unsure) } else { Ok(t) }
}

pub fn call<'a>(f: Func, args: &[Val<'a>], coll: &Coll, enc: Encoding) -> Result<Val<'a>, Unsure> {
    let text = |s: &str| Ok(Val::Text(Cow::Owned(enc.encode_result(s).ok_or(Unsure)?)));
    if let (Func::Hex, [v]) = (f, args) {
        return text(&hex(v, enc)?);
    }
    if f == Func::Replace {
        return replace(args, enc);
    }
    if args.iter().any(Val::is_null) {
        let unsure = match f {
            // Broken JSON is an error even so.
            Func::JsonExtract | Func::JsonValue | Func::JsonPart => !args[0].is_null(),
            // It was 0 before.
            Func::JsonValid => true,
            _ => false,
        };
        return if unsure { Err(Unsure) } else { Ok(Val::Null) };
    }
    match (f, args) {
        (Func::Trim | Func::TrimStart | Func::TrimEnd, [v, rest @ ..]) => {
            let v = plain(v, enc)?;
            let set = rest.first().map_or(Ok(" ".into()), |s| plain(s, enc))?;
            let mut s = v.as_str();
            if f != Func::TrimEnd {
                s = s.trim_start_matches(|c| set.contains(c));
            }
            if f != Func::TrimStart {
                s = s.trim_end_matches(|c| set.contains(c));
            }
            text(s)
        }
        (Func::Instr, [a, b]) => instr(a, b, enc).map(Val::Int),
        (Func::Round, [v, rest @ ..]) => {
            let digits = match rest.first() {
                None => 0,
                Some(Val::Int(n)) => *n,
                _ => return Err(Unsure),
            };
            match numeric(v.borrow(), enc)? {
                Val::Int(i) => round(i as f64, digits),
                Val::Real(r) => round(r, digits),
                _ => Err(Unsure),
            }
            .map(Val::Real)
        }
        (Func::Sign, [v]) => {
            if matches!(v, Val::Text(t) if is_inf(&enc.decode(t))) {
                return Err(Unsure);
            }
            Ok(match apply_affinity(v.borrow(), Affinity::Numeric, enc)? {
                Val::Int(i) => Val::Int(i.signum()),
                Val::Real(r) => Val::Int(i64::from(r > 0.0) - i64::from(r < 0.0)),
                _ => Val::Null,
            })
        }
        (Func::Min | Func::Max, [first, rest @ ..]) => {
            let mut best = first;
            for v in rest {
                let o = compare(best, v, coll, enc).ok_or(Unsure)?;
                // Old versions take the order of UTF-8 if no column decides.
                if let (Val::Text(a), Val::Text(b), Coll::Binary) = (best, v, coll)
                    && enc != Encoding::Utf8
                    && enc.decode(a).cmp(&enc.decode(b)) != o
                {
                    return Err(Unsure);
                }
                // Of equal ones, min() takes the last and max() the first.
                if if f == Func::Min { o != Ordering::Less } else { o == Ordering::Less } {
                    best = v;
                }
            }
            Ok(best.clone())
        }
        (Func::JsonValid, [Val::Text(_)]) => {
            // Some versions are less strict than others.
            json::valid(&plain(&args[0], enc)?).map(|_| Val::Int(1)).ok_or(Unsure)
        }
        (Func::JsonExtract | Func::JsonValue | Func::JsonPart, [Val::Text(_), place]) => {
            let s = plain(&args[0], enc)?;
            let all = json::valid(&s).ok_or(Unsure)?;
            let short;
            let path = match place {
                Val::Int(i) if f != Func::JsonExtract => vec![Step::Index(usize::try_from(*i).map_err(|_| Unsure)?)],
                Val::Text(_) => {
                    short = plain(place, enc)?;
                    // Only the operators take the name alone, and not all versions agree on which ones.
                    let name = f != Func::JsonExtract
                        && short.starts_with(|c: char| c.is_ascii_alphabetic())
                        && short.bytes().all(|c| c.is_ascii_alphanumeric());
                    if name { vec![Step::Key(&short)] } else { json::path(&short).ok_or(Unsure)? }
                }
                _ => return Err(Unsure),
            };
            match json::find(all, &path).ok_or(Unsure)? {
                None => Ok(Val::Null),
                Some(v) if f == Func::JsonPart => text(&json::minified(v)),
                Some(v) => match json::sql(v).ok_or(Unsure)? {
                    Val::Text(t) => text(std::str::from_utf8(&t).map_err(|_| Unsure)?),
                    v => Ok(v),
                },
            }
        }
        _ => Err(Unsure),
    }
}

/// Of text, the bytes in the encoding of the database.
fn hex(v: &Val, enc: Encoding) -> Result<String, Unsure> {
    let digits = match v {
        v if v.is_null() => return Ok(String::new()),
        Val::Text(t) | Val::Blob(t) => t.clone(),
        v => Cow::Owned(plain(v, enc)?.into_bytes()),
    };
    if digits.len() > LONGEST / 2 {
        return Err(Unsure);
    }
    let digit = |d: u8| char::from(b"0123456789ABCDEF"[usize::from(d)]);
    Ok(digits.iter().flat_map(|b| [digit(b >> 4), digit(b & 15)]).collect())
}

fn replace<'a>(args: &[Val<'a>], enc: Encoding) -> Result<Val<'a>, Unsure> {
    let [v, from, to] = args else { return Err(Unsure) };
    if v.is_null() || from.is_null() {
        return Ok(Val::Null);
    }
    let (s, from) = (plain(v, enc)?, plain(from, enc)?);
    if from.is_empty() {
        // Without looking at the other text. Whether a number becomes text depends on the version.
        return if matches!(v, Val::Text(_)) { Ok(v.clone()) } else { Err(Unsure) };
    }
    if to.is_null() {
        return Ok(Val::Null);
    }
    let to = plain(to, enc)?;
    if s.matches(&from).count().saturating_mul(to.len()).saturating_add(s.len()) > LONGEST {
        return Err(Unsure);
    }
    Ok(Val::Text(Cow::Owned(enc.encode_result(&s.replace(&from, &to)).ok_or(Unsure)?)))
}

fn instr(a: &Val, b: &Val, enc: Encoding) -> Result<i64, Unsure> {
    let at = match (a, b) {
        (Val::Blob(_), Val::Blob(b)) if b.is_empty() => Some(0),
        (Val::Blob(a), Val::Blob(b)) => a.windows(b.len()).position(|w| w == &b[..]),
        // Depends on the version.
        (Val::Blob(_), _) | (_, Val::Blob(_)) => return Err(Unsure),
        _ => {
            let (a, b) = (plain(a, enc)?, plain(b, enc)?);
            a.find(&b).map(|at| a[..at].chars().count())
        }
    };
    Ok(at.map_or(0, |at| at as i64 + 1))
}

/// Versions of SQLite compute this in different ways, which agree unless the number is, or almost is, in the middle
/// between two results.
fn round(r: f64, digits: i64) -> Result<f64, Unsure> {
    const POWERS: [f64; 8] = [1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7];
    let digits = usize::try_from(digits.max(0)).map_err(|_| Unsure)?;
    let power = *POWERS.get(digits).ok_or(Unsure)?;
    let x = r.abs() * power;
    if x >= 1e15 {
        return Err(Unsure);
    }
    let middle = x.fract() - 0.5;
    let close = middle.abs() <= x * 2f64.powi(-46);
    if close && !(digits == 0 && middle == 0.0) {
        return Err(Unsure);
    }
    let whole = if middle >= 0.0 { x.floor() + 1.0 } else { x.floor() };
    // Reading the result, SQLite must get the same number, too.
    if !crate::value::portable_decimal(&format!("{whole}e-{digits}")) {
        return Err(Unsure);
    }
    Ok((whole / power).copysign(r))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::{Ast, NoRow, Place, Scope};
    use crate::sql::{Cur, tokenize};
    use rayon::prelude::*;
    use rusqlite::{Connection, types::ValueRef};

    /// A value with its type and all of its bytes, as tests/versions/values.py writes it.
    fn show(v: ValueRef) -> String {
        let hex = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect::<String>();
        match v {
            ValueRef::Null => "N".into(),
            ValueRef::Integer(i) => format!("I{i}"),
            // The sign of zero makes no difference anywhere.
            ValueRef::Real(r) => format!("R{}", hex(&(r + 0.0).to_be_bytes())),
            ValueRef::Text(t) => format!("T{}", hex(t)),
            ValueRef::Blob(b) => format!("B{}", hex(b)),
        }
    }

    fn show_ours(v: &Val, enc: Encoding) -> String {
        match v {
            Val::Null => show(ValueRef::Null),
            Val::Int(i) => show(ValueRef::Integer(*i)),
            Val::Real(r) => show(ValueRef::Real(*r)),
            Val::Text(t) => show(ValueRef::Text(&enc.decode(t))),
            Val::Blob(b) => show(ValueRef::Blob(b)),
        }
    }

    /// Computes constant expressions here and with SQLite. Returns how many are certain. With VALUES_DIR, the values
    /// are written to files there, to be compared with other versions.
    fn compare_all(name: &str, all: &[String]) -> usize {
        let certain = [(Encoding::Utf8, "UTF-8"), (Encoding::Utf16le, "UTF-16le"), (Encoding::Utf16be, "UTF-16be")]
            .into_par_iter()
            .map(|(enc, pragma)| {
                let c = Connection::open_in_memory().unwrap();
                c.execute_batch(&format!("PRAGMA encoding = '{pragma}'; CREATE TABLE t(a)")).unwrap();
                let s = Scope { table: "t", cols: &[], rowid: true, rowid_alias: None, place: Place::Check, enc };
                let (mut file, mut certain, mut problems) = (String::new(), 0, vec![]);
                for sql in all {
                    let tokens = tokenize(sql);
                    let Some(e) = Ast::parse(&mut Cur::new(&tokens)).and_then(|a| a.resolve(&s)) else {
                        panic!("{sql} is not understood");
                    };
                    let Ok(ours) = e.eval(&NoRow, enc) else { continue };
                    let ours = show_ours(&ours, enc);
                    let theirs = c.query_row(&format!("SELECT {sql}"), [], |r| Ok(show(r.get_ref(0)?)));
                    certain += 1;
                    if theirs.as_ref() != Ok(&ours) {
                        problems.push(format!("{pragma} {sql}\n    SQLite: {theirs:?}, here: {ours}"));
                    }
                    file += &format!("{ours} {sql}\0");
                }
                assert!(problems.is_empty(), "{}\n{}", problems.len(), problems[..problems.len().min(12)].join("\n"));
                if let Ok(dir) = std::env::var("VALUES_DIR") {
                    std::fs::write(format!("{dir}/{name}.{pragma}.txt"), file).unwrap();
                }
                certain
            })
            .collect::<Vec<usize>>();
        println!("{name}: {} expressions, certain with each encoding: {certain:?}", all.len());
        certain[0]
    }

    const TEXTS: &str = "|' '|'a'|'b'|'ab'|'abc'|'  abc  '|'aXbXc'|'aaa'|'aa'|'X'|'xyx'|'\u{e9}'|'\u{e9}\u{e9}a'|'\u{1f600}x'|\
        'x\u{1f600}'|'\u{1f600}'|'\u{303}a'|'it''s'|'5'|' 5 '|'-2.5'|'1e3'|'12ab'|'ABC'|'inf'|'-Inf'|'.5'|'0'|'2.50'|'-0'|\
        '\t5'|'\ta\t'|'\u{a0}a'|'-9223372036854775808'|'1e10'|'\u{fffd}'|'0x10'|'nan'|'+7'|'1e'|'-'";
    const NUMBERS: &str = "0|1|2|3|7|8|-1|5|10|30|31|12345|9223372036854775807|-9223372036854775808|0.0|0.5|1.5|2.5|-0.5|\
        -2.5|2.675|1.005|0.125|0.05|1e10|1e22|1e300|123456.789|-0.4|-0.04|4503599627370495.5|4503599627370496.0|\
        4503599627370497|9007199254740993|99.995|1e-9|-7.125|3.14159265358979|2.0|1e15|1e14|0.49999999999999994";
    const BLOBS: &str = "x''|x'61'|x'6162'|x'616263'|x'ff'|x'35'|x'00'|x'6100'|x'c3a9'|x'a9'|NULL";

    fn values() -> Vec<String> {
        let texts = TEXTS.split('|').map(|t| if t.is_empty() { "''" } else { t });
        texts.chain(NUMBERS.split('|')).chain(BLOBS.split('|')).map(String::from).collect()
    }

    #[test]
    fn all_values() {
        let v = values();
        let mut all = vec![];
        for f in ["trim", "ltrim", "rtrim", "round", "hex", "sign", "json_valid"] {
            all.extend(v.iter().map(|a| format!("{f}({a})")));
        }
        assert_eq!(compare_all("one", &all), ONE);
        let mut all = vec![];
        for f in ["trim", "ltrim", "rtrim", "instr", "round", "min", "max"] {
            all.extend(v.iter().flat_map(|a| v.iter().map(move |b| format!("{f}({a}, {b})"))));
        }
        for f in ["min", "max"] {
            for c in ["NOCASE", "RTRIM"] {
                all.extend(v.iter().flat_map(|a| v.iter().map(move |b| format!("{f}({a} COLLATE {c}, {b})"))));
                all.extend(v.iter().flat_map(|a| v.iter().map(move |b| format!("{f}({a}, {b} COLLATE {c})"))));
            }
        }
        assert_eq!(compare_all("two", &all), TWO);
        let some: Vec<_> = v.iter().step_by(3).collect();
        let mut all = vec![];
        for f in ["replace", "min", "max"] {
            for (a, b) in v.iter().flat_map(|a| v.iter().map(move |b| (a, b))) {
                all.extend(some.iter().map(|c| format!("{f}({a}, {b}, {c})")));
            }
        }
        assert_eq!(compare_all("three", &all), THREE);
    }

    const ONE: usize = 421;
    const TWO: usize = 97_869;
    const THREE: usize = 586_455;

    /// The same for what was there before these functions.
    #[test]
    fn other_values() {
        let v = values();
        let mut all = vec![];
        for f in ["length", "lower", "upper", "abs", "typeof", "likely", "-", "+", "~", "NOT "] {
            all.extend(v.iter().map(|a| format!("{f}({a})")));
        }
        for ty in ["TEXT", "INT", "REAL", "NUMERIC", "BLOB"] {
            all.extend(v.iter().map(|a| format!("CAST({a} AS {ty})")));
        }
        for f in ["substr", "nullif", "coalesce", "like", "glob"] {
            all.extend(v.iter().flat_map(|a| v.iter().map(move |b| format!("{f}({a}, {b})"))));
        }
        for op in ["+", "-", "*", "/", "%", "||", "<", "<=", "=", "IS", "&", "|", "<<", ">>", "AND", "OR"] {
            all.extend(v.iter().flat_map(|a| v.iter().map(move |b| format!("({a}) {op} ({b})"))));
        }
        let places: Vec<i64> = [1i64 << 31, 1 << 32].iter().flat_map(|n| n - 2..n + 3).chain(1..5).collect();
        let places: Vec<i64> = places.iter().flat_map(|n| [*n, -n]).chain([0]).collect();
        for t in ["'abc'", "'\u{e9}\u{1f600}x'", "x'616263'", "''", "12345"] {
            all.extend(places.iter().flat_map(|a| places.iter().map(move |b| format!("substr({t}, {a}, {b})"))));
        }
        assert_eq!(compare_all("other", &all), OTHER);
    }

    const OTHER: usize = 145_649;

    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            ((self.0 >> 20) % n as u64) as usize
        }
        fn pick<'a>(&mut self, of: &[&'a str]) -> &'a str {
            of[self.below(of.len())]
        }
    }

    fn rounds() -> usize {
        std::env::var("EXPR_ROUNDS").map_or(20_000, |s| s.parse().unwrap())
    }

    /// Numbers as they occur, and those next to the middle between two results.
    #[test]
    fn rounding() {
        let mut r = Rng(0x1234_5678_9abc_def1);
        let mut all = vec![];
        for _ in 0..rounds() * 2 {
            let digits = r.below(8);
            let size = 10f64.powi(r.below(9) as i32);
            let x = match r.below(4) {
                0 => {
                    let unit = (1 << 20) as f64;
                    (r.below(1 << 20) as f64 + r.below(1 << 20) as f64 / unit) / unit * size
                }
                1 => (r.below(1 << 20) as f64 + 0.5) / 10f64.powi(digits as i32),
                2 => r.below(1 << 30) as f64 / 10f64.powi(r.below(9) as i32),
                _ => r.below(1 << 12) as f64 / 8.0,
            };
            let x = f64::from_bits((x.to_bits() + r.below(5) as u64).saturating_sub(2));
            // SQLite computes the number from parts that are exact, so that it is the same in every version.
            let (bits, exp) = (x.to_bits() & ((1 << 52) - 1), (x.to_bits() >> 52) as i32 - 1075);
            if x < 1e-3 || exp > 0 {
                continue;
            }
            let half = 1u64 << (-exp).min(52);
            let rest = 1u64 << (-exp - 52).max(0);
            let sign = if r.below(3) == 0 { "-" } else { "" };
            all.push(format!("round({sign}({} + 0.0) / {half} / {rest}, {digits})", bits | 1 << 52));
        }
        let certain = compare_all("round", &all);
        assert!(certain > all.len() / 2, "{certain} of {}", all.len());
    }

    /// Numbers of up to 15 digits, many of them next to the middle between two floats.
    #[test]
    fn decimals() {
        let mut r = Rng(0x0123_4567_89ab_cdef);
        let mut all: Vec<_> = (0..23).flat_map(|e| (1..100).map(move |m| format!("{m}e{e}"))).collect();
        all.extend((1..23).flat_map(|e| (1..100).map(move |m| format!("{m}e-{e}"))));
        let usual = all.len();
        assert!(compare_all("usual", &all) > usual * 96 / 100);
        for e in (0..=22).map(|e| format!("1e{e}")).chain((1..=12).map(|e| format!("1e-{e}"))) {
            assert!(crate::value::portable_decimal(&e), "{e}");
        }
        for _ in 0..rounds() * 100 {
            let digits = 1 + r.below(15) as u32;
            let m =
                r.below(10usize.pow(digits.min(9))) as u64 * 1_000_000 % 10u64.pow(digits) + r.below(1_000_000) as u64;
            let (m, e) = (m % 10u64.pow(digits), 1 + r.below(22) as i32);
            // How far this is from the middle, in units of the 64th bit, but not exactly.
            let q = m as f64 / 10f64.powi(e);
            let next = f64::from_bits(q.to_bits() + 1);
            let off = q.mul_add(10f64.powi(e), -(m as f64)).abs() / ((next - q) * 10f64.powi(e)) - 0.5;
            if off.abs() < 0.03 || r.below(500) == 0 {
                let s = m.to_string();
                let at = r.below(s.len() + 1);
                let (a, b) = s.split_at(at);
                all.push(match r.below(3) {
                    0 => format!("{m}e-{e}"),
                    1 => format!("{a}.{b}0e{}", b.len() as i32 - e),
                    _ => format!("CAST('-{m}e-{e}' AS REAL)"),
                });
            }
            if r.below(500) == 0 {
                all.push(format!("{m}e{}", r.below(23)));
            }
        }
        let certain = compare_all("decimals", &all);
        assert!(certain > all.len() / 2 && certain < all.len(), "{certain} of {}", all.len());
    }

    fn document(r: &mut Rng, depth: usize, out: &mut String) {
        let space = |r: &mut Rng, out: &mut String| out.push_str(r.pick(&["", "", "", " ", "\n\t", "\r "]));
        space(r, out);
        match r.below(if depth == 0 { 4 } else { 8 }) {
            0 => {
                out.push_str(r.pick(&["true", "false", "null", "0", "-1", "5", "-0", "00", "+1", "nul", "NaN", "'x'"]))
            }
            1 => out.push_str(r.pick(&[
                "1.5",
                "-2.50",
                "1e3",
                "1E+2",
                "12e-1",
                "1.",
                ".5",
                "-0.0",
                "0.1",
                "9223372036854775807",
                "9223372036854775808",
                "-9223372036854775808",
                "123456789012345678901234567890",
                "1e400",
                "0x1F",
                "3.0",
                "0.30000000000000004",
                "1e10",
                "-5e-9",
            ])),
            2 | 3 => {
                let c = [
                    "a",
                    "bc",
                    " ",
                    "\u{e9}",
                    "\u{1f600}",
                    "\\n",
                    "\\\"",
                    "\\\\",
                    "\\/",
                    "\\t",
                    "\\b",
                    "\\f",
                    "\\r",
                    "\\u00e9",
                    "\\u0041",
                    "\\ud83d\\ude00",
                    "\\ud83d",
                    "\\ude00",
                    "\\u0000",
                    "\\x41",
                    "\\",
                    "{",
                    "[1,",
                    "'",
                    "\u{7f}",
                    "\\u20AC",
                    "\\'",
                    "//",
                    "\t",
                ];
                let n = if r.below(20) == 0 { c.len() } else { 14 };
                out.push('"');
                (0..r.below(4)).for_each(|_| out.push_str(r.pick(&c[..n])));
                out.push('"');
            }
            4 | 5 => {
                out.push('[');
                for i in 0..r.below(4) {
                    out.push_str(if i > 0 { "," } else { "" });
                    document(r, depth - 1, out);
                }
                space(r, out);
                out.push(']');
            }
            _ => {
                out.push('{');
                for i in 0..r.below(4) {
                    out.push_str(if i > 0 { "," } else { "" });
                    space(r, out);
                    out.push_str(r.pick(&[
                        "\"a\"",
                        "\"b\"",
                        "\"c\"",
                        "\"a b\"",
                        "\"\"",
                        "\"\u{e9}\"",
                        "\"0\"",
                        "\"a.b\"",
                    ]));
                    space(r, out);
                    out.push(':');
                    document(r, depth - 1, out);
                }
                space(r, out);
                out.push('}');
            }
        }
        space(r, out);
    }

    /// Random JSON, some of it broken, with random paths.
    #[test]
    fn json_documents() {
        let mut r = Rng(0x0fed_cba9_8765_4321);
        let mut all = vec![];
        for _ in 0..rounds() {
            let mut s = String::new();
            let depth = r.below(4);
            document(&mut r, depth, &mut s);
            if r.below(8) == 0 {
                let at: Vec<usize> = s.char_indices().map(|(i, _)| i).chain([s.len()]).collect();
                let (a, b) =
                    (at[r.below(at.len())], r.pick(&["", ",", "}", "]", "\"", ":", "x", " ", "0", "\\", "/**/"]));
                if r.below(2) == 0 && a < s.len() {
                    let _ = s.remove(a);
                } else {
                    s.insert_str(a, b)
                }
            }
            let mut path = String::from("$");
            for _ in 0..r.below(4) {
                path.push_str(r.pick(&[
                    ".a",
                    ".b",
                    ".c",
                    "[0]",
                    "[1]",
                    "[2]",
                    "[#-1]",
                    "[#-2]",
                    ".\"a\"",
                    ".\"a b\"",
                    ".\u{e9}",
                    ".\"\u{e9}\"",
                    ".0",
                    "[99]",
                    ".a b",
                    ".\"\"",
                    ".\"a.b\"",
                    ".a-b",
                    "[#-9]",
                    ".\"0\"",
                ]));
            }
            if r.below(20) == 0 {
                path = r
                    .pick(&[
                        "", "a", "$.", "$[", "$[]", "$[#]", "$[-1]", "$[+1]", "$x", "$..a", "$.\"a", "$ .a", "$[ 0]",
                    ])
                    .into();
            }
            let s = s.replace('\'', "''");
            let place = r.pick(&[
                "'a'", "'b'", "0", "1", "'c'", "-1", "'a b'", "'0'", "'$.a'", "'$[0]'", "'\u{e9}'", "NULL", "'[0]'",
                "''",
            ]);
            all.push(match r.below(6) {
                0 => format!("json_valid('{s}')"),
                1 => format!("'{s}' ->> {place}"),
                2 => format!("'{s}' -> {place}"),
                3 => format!("'{s}' -> '{path}'"),
                4 => format!("'{s}' ->> '{path}'"),
                _ => format!("json_extract('{s}', '{path}')"),
            });
        }
        let certain = compare_all("json", &all);
        assert!(certain > all.len() / 3, "{certain} of {}", all.len());
    }

    /// These are all certain, not only right.
    #[test]
    fn json_escapes() {
        let texts = [
            r"\u00e9",
            r"\u0041",
            r"\u20AC",
            r"\u20ac.",
            r"\ud83d\ude00",
            r"\uD83D\uDE00!",
            r"a\ud800\udc00b",
            r"\udbff\udfff",
            r"\ud801\udc37\u0041",
            r"\u00e9\n",
            r"\u0041\u00e9",
            r"\ue000",
            r"\ud7ff",
            r"\b\f\n\r\t\/\\",
            "\\\"",
        ];
        let all: Vec<_> = texts
            .iter()
            .flat_map(|t| [format!(r#"'["{t}"]' ->> 0"#), format!(r#"json_extract('{{"a":"{t}"}}', '$.a')"#)])
            .collect();
        assert_eq!(compare_all("escapes", &all), all.len());
        let words = ["true", "false", "null", "[true,false]", " true "];
        let words: Vec<_> = words
            .iter()
            .flat_map(|w| [format!("'[{w}]' ->> 0"), format!("json_extract('{{\"a\":{w}}}', '$.a')")])
            .chain([r#"'{"a":1 , "b":2}' ->> 'b'"#.into(), r#"'{ "a" : 1,"b" :[ 2 ]}' -> 'b'"#.into()])
            .collect();
        assert_eq!(compare_all("words", &words), words.len());
        let numbers = ["1e+5", "1E+5", "1e-5", "-1e5", "1.5e+3"].map(|n| format!("'[{n}]' ->> 0"));
        assert_eq!(compare_all("numbers", &numbers), numbers.len());
        // Whether an escaped key is the wanted one: versions differ.
        let keys = [r#"{"\u0061":1}"#, r#"{"\u0061":1,"a":2}"#, r#"{"a":2,"\u0061":1}"#, r#"{"b\n":1,"a":2}"#];
        let keys: Vec<_> = keys.iter().map(|k| format!("json_extract('{k}', '$.a')")).collect();
        assert_eq!(compare_all("keys", &keys), 0);
        // Half a pair, or what is none: versions differ, or could.
        let halves = [r"\ud83d", r"\ude00", r"\ud83d\u0041", r"\ud83dA", r"\u0041\ude00", r"\u0000"];
        let halves: Vec<_> = halves.iter().map(|t| format!(r#"'["{t}"]' ->> 0"#)).collect();
        assert_eq!(compare_all("halves", &halves), 0);
    }

    /// The order of the bytes is another one in UTF-16, but not for all versions.
    #[test]
    fn order_of_utf16() {
        let (big, small) = ("\u{10000}", "\u{fffd}");
        for f in [Func::Min, Func::Max] {
            for enc in [Encoding::Utf8, Encoding::Utf16le, Encoding::Utf16be] {
                let run = |a: &str, b: &str| {
                    let text = |s: &str| Val::Text(Cow::Owned(enc.encode_result(s).unwrap()));
                    call(f, &[text(a), text(b)], &Coll::Binary, enc).ok().map(|v| show_ours(&v, enc))
                };
                let expected = |s: &str| Some(show(ValueRef::Text(s.as_bytes())));
                let of = |small, big| expected(if f == Func::Min { small } else { big });
                assert_eq!(run(big, small), if enc == Encoding::Utf8 { of(small, big) } else { None });
                assert_eq!(run("a", big), if enc == Encoding::Utf16le { None } else { of("a", big) });
                assert_eq!(run("b", "a"), of("a", "b"));
            }
        }
    }

    #[test]
    fn paths_and_depth() {
        for (p, want) in [
            ("$", Some(vec![])),
            ("$.a", Some(vec![Step::Key("a")])),
            ("$.a.b[0]", Some(vec![Step::Key("a"), Step::Key("b"), Step::Index(0)])),
            ("$.\"x.y\"[#-2]", Some(vec![Step::Key("x.y"), Step::Last(2)])),
            ("$.a\"", None),
            ("$.\"\"", None),
            ("$.\"a\\b\"", None),
            ("$[1", None),
            ("$[1234567890]", None),
            ("a", None),
        ] {
            assert_eq!(json::path(p), want, "{p}");
        }
        for (open, close, levels) in [("[", "]", 1), (r#"{"a":"#, "}", 1), (r#"[{"a":"#, "}]", 2)] {
            let nested = |n: usize| format!("{}1{}", open.repeat(n / levels), close.repeat(n / levels));
            assert!(json::valid(&nested(100)).is_some() && json::valid(&nested(100 + levels)).is_none(), "{open}");
            // This must not exhaust the stack.
            assert!(json::valid(&open.repeat(1_000_000)).is_none(), "{open}");
        }
    }

    #[test]
    fn long_results() {
        let long = Val::Text(Cow::Owned(vec![b'a'; 600_000]));
        let text = |s: &'static str| Val::Text(Cow::Borrowed(s.as_bytes()));
        let is_ok = |f, args: &[Val]| call(f, args, &Coll::Binary, Encoding::Utf8).is_ok();
        assert!(!is_ok(Func::Hex, std::slice::from_ref(&long)) && is_ok(Func::Trim, std::slice::from_ref(&long)));
        assert!(!is_ok(Func::Replace, &[long.clone(), text("a"), text("bb")]));
        assert!(is_ok(Func::Replace, &[long, text("a"), text("")]));
    }
}
