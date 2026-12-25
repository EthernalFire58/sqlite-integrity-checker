//! Functions of SQLite, as far as their results do not depend on its version.

use crate::date;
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
    match (f, args) {
        (Func::Date | Func::Time | Func::DateTime | Func::JulianDay | Func::UnixEpoch | Func::StrFTime, _) => {
            return date::call(f, args, enc);
        }
        (Func::Quote, [v]) => return text(&quote(v, enc)?),
        (Func::Format, _) => return format(args, enc)?.map_or(Ok(Val::Null), |s| text(&s)),
        (Func::Concat, _) => return text(&join("", args, enc)?),
        (Func::ConcatWs, [by, rest @ ..]) => {
            return if by.is_null() { Ok(Val::Null) } else { text(&join(&plain(by, enc)?, rest, enc)?) };
        }
        (Func::Pi, _) => return Ok(Val::Real(std::f64::consts::PI)),
        _ => {}
    }
    if args.iter().any(Val::is_null) {
        let unsure = match f {
            // Broken JSON is an error even so.
            Func::JsonExtract | Func::JsonValue | Func::JsonPart | Func::JsonType | Func::JsonArrayLength => {
                !args[0].is_null()
            }
            // This stands for a number.
            Func::Char | Func::ZeroBlob => true,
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
        (Func::Json, [Val::Text(_)]) => text(&json::minified(json::valid(&plain(&args[0], enc)?).ok_or(Unsure)?)),
        (Func::JsonType | Func::JsonArrayLength, [Val::Text(_), rest @ ..]) => {
            let s = plain(&args[0], enc)?;
            let all = json::valid(&s).ok_or(Unsure)?;
            let path = match rest.first() {
                None => "$".into(),
                Some(p @ Val::Text(_)) => plain(p, enc)?,
                Some(_) => return Err(Unsure),
            };
            match json::find(all, &json::path(&path).ok_or(Unsure)?).ok_or(Unsure)? {
                None => Ok(Val::Null),
                Some(v) if f == Func::JsonType => text(json::kind(v)),
                Some(v) => Ok(Val::Int(json::elements(v) as i64)),
            }
        }
        (Func::Unicode, [v]) => Ok(plain(v, enc)?.chars().next().map_or(Val::Null, |c| Val::Int(u32::from(c).into()))),
        (Func::Char, _) => {
            let char = |v: &Val| match v {
                Val::Int(n @ 1..) => {
                    char::from_u32(u32::try_from(*n).ok()?).filter(|c| !['\u{fffe}', '\u{ffff}'].contains(c))
                }
                _ => None,
            };
            text(&args.iter().map(char).collect::<Option<String>>().ok_or(Unsure)?)
        }
        (Func::OctetLength, [v]) => match v {
            Val::Text(t) if enc != Encoding::Utf8 && t.len() % 2 == 1 => Err(Unsure),
            Val::Text(t) | Val::Blob(t) => Ok(Val::Int(t.len() as i64)),
            v => Ok(Val::Int(plain(v, enc)?.len() as i64 * if enc == Encoding::Utf8 { 1 } else { 2 })),
        },
        (Func::Unhex, [v]) => {
            let s = plain(v, enc)?;
            let digit = |c: u8| char::from(c).to_digit(16).map(|d| d as u8);
            let (pairs, rest) = s.as_bytes().as_chunks::<2>();
            let bytes: Option<Vec<u8>> = pairs.iter().map(|[a, b]| Some(digit(*a)? << 4 | digit(*b)?)).collect();
            Ok(bytes.filter(|_| rest.is_empty()).map_or(Val::Null, |b| Val::Blob(b.into())))
        }
        (Func::ZeroBlob, [Val::Int(n @ 0..=0xffff)]) => Ok(Val::Blob(vec![0; *n as usize].into())),
        (Func::Ceil | Func::Floor | Func::Trunc | Func::Sqrt | Func::Mod, [v, rest @ ..]) => {
            // Text counts only if all of it is a number.
            let number = |v: &Val<'a>| match v {
                Val::Text(t) if is_inf(&enc.decode(t)) => Err(Unsure),
                v => apply_affinity(v.clone(), Affinity::Numeric, enc),
            };
            let of = |v: &Val| match v {
                Val::Int(i) => Some(*i as f64),
                Val::Real(r) => Some(*r),
                _ => None,
            };
            let (a, b) = (number(v)?, rest.first().map(number).transpose()?);
            let whole = matches!(v, Val::Real(_)) || matches!(&a, Val::Real(_));
            // A text such as '1.0' is a floating-point number, but not in all places here.
            if matches!((v, &a), (Val::Text(t), Val::Int(_)) if enc.decode(t).iter().any(|c| b".eE".contains(c))) {
                return Err(Unsure);
            }
            let Some(x) = of(&a) else { return Ok(Val::Null) };
            let r = match (f, &b) {
                (Func::Sqrt, _) => x.sqrt(),
                (Func::Mod, Some(b)) => match of(b) {
                    Some(y) => x % y,
                    None => return Ok(Val::Null),
                },
                _ if !whole => return Ok(a),
                (Func::Ceil, _) => x.ceil(),
                (Func::Floor, _) => x.floor(),
                _ => x.trunc(),
            };
            Ok(if r.is_nan() { Val::Null } else { Val::Real(r) })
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

/// As a literal.
fn quote(v: &Val, enc: Encoding) -> Result<String, Unsure> {
    let s = match v {
        v if v.is_null() => "NULL".into(),
        Val::Blob(_) => format!("X'{}'", hex(v, enc)?),
        Val::Text(_) => format!("'{}'", plain(v, enc)?.replace('\'', "''")),
        // Integers stayed integers before.
        _ => return Err(Unsure),
    };
    if s.len() > LONGEST { Err(Unsure) } else { Ok(s) }
}

/// All that are not NULL.
fn join(by: &str, args: &[Val], enc: Encoding) -> Result<String, Unsure> {
    let parts: Result<Vec<_>, _> = args.iter().filter(|v| !v.is_null()).map(|v| plain(v, enc)).collect();
    let parts = parts?;
    // Old versions leave out what is between empty texts.
    if !by.is_empty() && parts.iter().any(String::is_empty) {
        return Err(Unsure);
    }
    let s = parts.join(by);
    if s.len() > LONGEST { Err(Unsure) } else { Ok(s) }
}

/// `printf()` with the simplest formats: `%d`, also with a width as in `%5d` and `%05d`, `%s` and `%%`.
fn format(args: &[Val], enc: Encoding) -> Result<Option<String>, Unsure> {
    let (how, args) = args.split_first().ok_or(Unsure)?;
    if how.is_null() {
        return Ok(None);
    }
    let how = plain(how, enc)?;
    let (mut out, mut rest, mut args) = (String::new(), how.as_str(), args.iter());
    while let Some((before, after)) = rest.split_once('%') {
        out.push_str(before);
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        let (width, after) = after.split_at(digits);
        let kind = after.chars().next().filter(char::is_ascii).ok_or(Unsure)?;
        rest = &after[1..];
        match (kind, width) {
            ('%', "") => out.push('%'),
            ('s', "") => out.push_str(&plain(args.next().filter(|v| !v.is_null()).ok_or(Unsure)?, enc)?),
            ('d', _) if width.len() < 4 => {
                let Some(Val::Int(n)) = args.next() else { return Err(Unsure) };
                let zeros = width.starts_with('0');
                let width = if width.is_empty() { 0 } else { width.parse().map_err(|_| Unsure)? };
                out.push_str(&if zeros { format!("{n:0width$}") } else { format!("{n:width$}") });
            }
            _ => return Err(Unsure),
        }
        if out.len() > LONGEST {
            return Err(Unsure);
        }
    }
    // An empty result is NULL for some versions.
    out.push_str(rest);
    if out.is_empty() || out.len() > LONGEST { Err(Unsure) } else { Ok(Some(out)) }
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

    const TIMES: &str = "'2024-02-29'|'2024-01-31 12:34:56'|'1999-12-31T23:59:59.999'|'0000-01-01'|'9999-12-31 23:59'|\
        '2023-02-29'|'2023-04-31'|'2024-13-01'|'2024-00-10'|'2024-01-00'|'2024-1-1'|'12:34'|'12:34:56.7'|'24:00'|'23:60'|\
        '2024-06-15 08:09:10.12+02:00'|'2024-06-15 08:09Z'|'2024-06-15 08:09 -11:30 '|'08:09+01:00'|'2024-06-15 '|\
        '2024-06-15T'|' 2024-06-15'|'2024-06-15x'|'2024-06-15 08'|'2024-06-15 08:09:10.12345'|'-0044-03-15'|'now'|'NOW'|\
        'subsec'|'2460000.5'|'2460000.25x'|2460000.5|2460000|0|1|-1|5373484.4|5373484.5|1700000000|1700000000.5|-62167219200|\
        1700000000.1234|253402300799|253402300800|'1700000000'|NULL|''|'abc'|x'323032342d30312d3031'|1e300|'2024'|\
        '2024-06-15 08:09:10+15:00'|'2024-06-15 08:09:10 z'|'2024-06-15  08:09'|'2024-06-15 08:09:'|0.5|1.23456789";
    const CHANGES: &str = "'unixepoch'|'UnixEpoch'|'+1 day'|'-1 days'|'1 DAY'|'+0.5 day'|'+1 month'|'-1 months'|'+13 months'|\
        '-14 month'|'+1 year'|'-100 years'|'+9000 years'|'-3000 years'|'+1.5 months'|'+90 minutes'|'-1 hour'|'+1.25 seconds'|\
        '+0.0005 seconds'|'+1.0015 seconds'|'-0.0015 seconds'|'start of day'|'start of month'|'start of year'|'Start Of Month'|'start of week'|\
        'weekday 0'|'weekday 3'|'weekday 6'|'weekday 7'|'weekday x'|'+01:30'|'-01:30:15'|'01:30:15.250'|'+25:00'|\
        '+0001-02-03'|'localtime'|'utc'|'auto'|'julianday'|'subsec'|'floor'|'ceiling'|'end of month'|NULL|''|'foo'|\
        ' +1 day'|'+1 day '|'+1  day'|'+ 1 day'|'+1day'|'day'|'+x days'|'.5 days'|'+1e2 days'|1|'+1 da'|'+1 dayss'|\
        '+1'|'+123456789012 seconds'|'-123456 days'|'+0.1 days'|'+1 fortnight'|'0 days'|'-0 days'";

    #[test]
    fn dates() {
        let mut all = vec![];
        let functions = ["date", "time", "datetime", "julianday", "unixepoch"];
        let calls = |args: &str| {
            let formats = ["%d %f %H %j %m %M %s %S %w %W %Y %%", "x", "", "%", "%J", "%e", "\u{e9}%Y\u{1f600}"];
            let mut out: Vec<_> = functions.iter().map(|f| format!("{f}({args})")).collect();
            out.extend(formats.iter().map(|f| format!("strftime('{f}', {args})")));
            out
        };
        for t in TIMES.split('|') {
            all.extend(calls(t));
            for a in CHANGES.split('|') {
                all.extend(calls(&format!("{t}, {a}")));
                all.extend(CHANGES.split('|').map(|b| format!("datetime({t}, {a}, {b})")));
            }
        }
        all.push("strftime(NULL, 'now')".into());
        let certain = compare_all("dates", &all);
        assert!(certain > all.len() / 3, "{certain} of {}", all.len());

        // Every day of some years, and what is around the days that calendars get wrong.
        let mut all = vec![];
        for year in
            ["0000", "0001", "0004", "0100", "0400", "1582", "1900", "1970", "1999", "2000", "2023", "2024", "9999"]
        {
            for month in 1..=12 {
                for day in 1..=31 {
                    let t = format!("'{year}-{month:02}-{day:02}'");
                    all.push(format!("strftime('%Y-%m-%d %j %w %W %s', {t})"));
                    all.push(format!("date({t}, '+1 month')"));
                    all.push(format!("date({t}, '-1 year', 'weekday 2')"));
                    all.push(format!("julianday({t}, '-1 day')"));
                }
            }
        }
        let certain = compare_all("days", &all);
        assert!(certain > all.len() * 9 / 10, "{certain} of {}", all.len());

        let mut r = Rng(0x5eed_da7e_0123_4567);
        let mut all = vec![];
        let changes: Vec<_> = CHANGES.split('|').collect();
        for _ in 0..rounds() {
            let t = match r.below(5) {
                0 => format!("{}", r.below(5_373_485)),
                1 => format!("{}.{}", r.below(5_373_485), r.below(100_000)),
                2 => format!("{}, 'unixepoch'", 4 * r.below(1 << 30) as i64 - 8 * r.below(1 << 30) as i64),
                3 => format!("{}.{}, 'unixepoch'", r.below(1 << 31), r.below(1000)),
                _ => {
                    let day = format!("{:04}-{:02}-{:02}", r.below(10_000), r.below(13), r.below(32));
                    let time = format!("{:02}:{:02}:{:02}.{:03}", r.below(24), r.below(60), r.below(60), r.below(1000));
                    let length = [0, 5, 8, 10, 11, 12][r.below(6)];
                    format!("'{day}{}{}'", r.pick(&[" ", "T"]), &time[..length])
                }
            };
            let mut args = t;
            for _ in 0..r.below(4) {
                let n = r.below(1000);
                let unit = r.pick(&["day", "hours", "minute", "seconds", "months", "year"]);
                args += &match r.below(5) {
                    0 | 1 => format!(", '{}{n} {unit}'", r.pick(&["", "+", "-"])),
                    2 => format!(", '{}{n}.{} {unit}'", r.pick(&["", "+", "-"]), r.below(1000)),
                    _ => format!(", {}", r.pick(&changes)),
                };
            }
            all.push(match r.below(4) {
                0 => format!("strftime('%Y-%m-%d %H:%M:%f %j %w %W %s', {args})"),
                1 => format!("strftime('%s.%f', {args})"),
                _ => format!("{}({args})", r.pick(&functions)),
            });
        }
        let certain = compare_all("times", &all);
        assert!(certain > all.len() / 3, "{certain} of {}", all.len());
    }

    /// All others, with all values.
    #[test]
    fn more_functions() {
        let v = values();
        let mut all = vec!["pi()".to_string(), "char()".into(), "printf('%%')".into()];
        let one = "unicode char quote octet_length unhex zeroblob ceil ceiling floor trunc sqrt json json_type json_array_length \
            concat printf format";
        for f in one.split_whitespace() {
            all.extend(v.iter().map(|a| format!("{f}({a})")));
        }
        for f in ["mod", "concat", "concat_ws", "char", "json_type"] {
            all.extend(v.iter().flat_map(|a| v.iter().map(move |b| format!("{f}({a}, {b})"))));
        }
        for f in ["concat", "concat_ws"] {
            all.extend(v.iter().flat_map(|a| v.iter().map(move |b| format!("{f}(', ', {a}, {b})"))));
        }
        for f in [
            "%d", "%5d", "%05d", "%2d", "%-5d", "%+d", "%s", "%10s", "%s|", "%.2f", "%x", "%i", "%1d%%", "%", "%%%d",
            "x%dx%%",
        ] {
            all.extend(v.iter().map(|a| format!("printf('{f}', {a})")));
            all.push(format!("printf('{f}')"));
        }
        all.push("printf('%04d-%02d-%s', 24, 7, 'x')".into());
        for n in [
            1, 127, 128, 255, 0x7ff, 0x800, 0xd7ff, 0xd800, 0xdfff, 0xe000, 0xfffd, 0xfffe, 0xffff, 0x10000, 0x10ffff,
            0x110000,
        ] {
            all.push(format!("char({n})"));
            all.push(format!("unicode(char(65, {n}, 66))"));
            all.push(format!("unicode(char({n}))"));
            all.push(format!("quote(char({n}))"));
        }
        assert_eq!(compare_all("more", &all), MORE);
        let paths = ["$", "$.a", "$.b", "$[1]", "$.a[#-1]", "a", "$.c.d"];
        let documents = [
            "{\"a\":[1,2.5,\"x\"],\"b\":null}",
            "[1,[2, 3],{}]",
            "[]",
            "{}",
            " [ 1 , 2 ] ",
            "\"x\"",
            "1",
            "-1.5e3",
            "true",
            "false",
            "null",
            "{\"c\":{\"d\":[[],[[]]]}}",
            "[1,]",
            "{a:1}",
            "1 2",
            "[\"\\u00e9\", \"\u{e9}\"]",
            "{\"a\" : 1 , \"b\" : [ ] }",
            "1E5",
            "[-0]",
            "\"1.5\"",
        ];
        let calls = |d: &&str| {
            let one = ["json", "json_type", "json_array_length"].map(|f| format!("{f}('{d}')"));
            let two =
                paths.iter().flat_map(|p| ["json_type", "json_array_length"].map(|f| format!("{f}('{d}', '{p}')")));
            one.into_iter().chain(two).collect::<Vec<_>>()
        };
        let all: Vec<_> = documents.iter().flat_map(calls).collect();
        assert!(compare_all("documents", &all) > all.len() / 2);
    }

    const MORE: usize = 22_723;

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
