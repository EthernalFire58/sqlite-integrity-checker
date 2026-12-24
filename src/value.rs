//! Record format: varints, serial types, values, comparison and hashing.

use crate::hash::Hash;
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Encoding {
    Utf8,
    Utf16le,
    Utf16be,
}

/// Stands for bytes that are not part of valid UTF-8, together with the 127 characters after it. They are
/// for private use, and if they do occur in a definition, each of their bytes gets one of them, too.
const RAW: u32 = 0x10_ff80;

/// Text of the schema. Programs that do not care for UTF-8 write names such as "T\xe4" and "T\xf6",
/// which SQLite can tell apart, so nothing may get lost here.
pub fn schema_text(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    let raw =
        |b: &[u8], out: &mut String| out.extend(b.iter().filter_map(|&b| char::from_u32(RAW - 0x80 + u32::from(b))));
    for part in b.utf8_chunks() {
        for c in part.valid().chars() {
            if u32::from(c) < RAW { out.push(c) } else { raw(c.encode_utf8(&mut [0; 4]).as_bytes(), &mut out) }
        }
        raw(part.invalid(), &mut out);
    }
    out
}

/// The byte that a character of [`schema_text`] stands for.
pub fn raw_byte(c: char) -> Option<u8> {
    u32::from(c).checked_sub(RAW - 0x80).and_then(|b| u8::try_from(b).ok()).filter(|b| *b >= 0x80)
}

impl Encoding {
    /// The value of a string in the schema, unless it depends on the version of SQLite.
    pub fn encode_schema(self, s: &str) -> Option<Vec<u8>> {
        let mut raw = Vec::with_capacity(s.len());
        for c in s.chars() {
            match raw_byte(c) {
                Some(b) => raw.push(b),
                None => raw.extend(c.encode_utf8(&mut [0; 4]).bytes()),
            }
        }
        if self == Encoding::Utf8 {
            return Some(raw);
        }
        // Text that was UTF-16 can only be broken at its very end, which is not inside a string.
        self.encode_result(&String::from_utf8_lossy(&raw))
    }

    /// Converts what SQLite has in UTF-8. Not all of its versions leave these two characters alone.
    pub fn encode_result(self, s: &str) -> Option<Vec<u8>> {
        let same = self == Encoding::Utf8 || !s.contains(['\u{fffe}', '\u{ffff}']);
        same.then(|| self.encode(s))
    }

    /// The text in UTF-8, as SQLite converts it. Half a surrogate pair takes whatever follows as the
    /// other half, and stays invalid at the end of the text.
    pub fn decode<'a>(self, b: &'a [u8]) -> Cow<'a, [u8]> {
        let unit: fn([u8; 2]) -> u16 = match self {
            Encoding::Utf8 => return Cow::Borrowed(b),
            Encoding::Utf16le => u16::from_le_bytes,
            Encoding::Utf16be => u16::from_be_bytes,
        };
        let mut units = b.as_chunks::<2>().0.iter().map(|&c| u32::from(unit(c)));
        let mut out = Vec::with_capacity(b.len());
        while let Some(c) = units.next() {
            let c = match (c, units.len()) {
                (0xd800..0xe000, 1..) => 0x10000 + ((c & 0x3ff) << 10) + (units.next().unwrap_or(0) & 0x3ff),
                _ => c,
            };
            match char::from_u32(c) {
                Some(c) => out.extend(c.encode_utf8(&mut [0; 4]).bytes()),
                None => out.extend([0xe0 | (c >> 12) as u8, 0x80 | (c >> 6 & 0x3f) as u8, 0x80 | (c & 0x3f) as u8]),
            }
        }
        Cow::Owned(out)
    }

    pub fn encode(self, s: &str) -> Vec<u8> {
        match self {
            Encoding::Utf8 => s.as_bytes().to_vec(),
            Encoding::Utf16le => s.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            Encoding::Utf16be => s.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        }
    }
}

#[derive(Clone, Debug)]
pub enum Val<'a> {
    Null,
    Int(i64),
    Real(f64),
    /// Text in the encoding of the database.
    Text(Cow<'a, [u8]>),
    Blob(Cow<'a, [u8]>),
}

impl Val<'_> {
    pub fn into_owned(self) -> Val<'static> {
        match self {
            Val::Null => Val::Null,
            Val::Int(i) => Val::Int(i),
            Val::Real(r) => Val::Real(r),
            Val::Text(t) => Val::Text(Cow::Owned(t.into_owned())),
            Val::Blob(t) => Val::Blob(Cow::Owned(t.into_owned())),
        }
    }

    pub fn borrow(&self) -> Val<'_> {
        match self {
            Val::Null => Val::Null,
            Val::Int(i) => Val::Int(*i),
            Val::Real(r) if r.is_nan() => Val::Null,
            Val::Real(r) => Val::Real(*r),
            Val::Text(t) => Val::Text(Cow::Borrowed(t)),
            Val::Blob(t) => Val::Blob(Cow::Borrowed(t)),
        }
    }

    /// NaN counts as NULL. Only values that come directly from a record can be NaN.
    pub fn is_null(&self) -> bool {
        match self {
            Val::Null => true,
            Val::Real(r) => r.is_nan(),
            _ => false,
        }
    }

    /// Feeds a canonical form to the hasher: numerically equal values hash alike,
    /// because REAL columns may be stored as integers on disk.
    #[inline]
    pub fn hash_into(&self, h: &mut Hash) {
        match self {
            Val::Null => h.int(0, 0),
            Val::Int(i) => h.int(1, *i as u64),
            Val::Real(r) => match real_as_int(*r) {
                Some(i) => h.int(1, i as u64),
                None if r.is_nan() => h.int(0, 0),
                None => h.int(2, r.to_bits()),
            },
            Val::Text(t) => h.bytes(3, t),
            Val::Blob(t) => h.bytes(4, t),
        }
    }

    pub fn display(&self, enc: Encoding) -> String {
        match self {
            Val::Null => "NULL".into(),
            Val::Int(i) => i.to_string(),
            Val::Real(r) if r.is_nan() => "NULL".into(),
            Val::Real(r) => format!("{r:?}"),
            Val::Text(t) => {
                let s = enc.decode(t);
                let s = String::from_utf8_lossy(&s);
                let mut out: String = s.chars().take(40).flat_map(char::escape_debug).collect();
                if s.chars().nth(40).is_some() {
                    out.push('…');
                }
                format!("'{out}'")
            }
            Val::Blob(b) => {
                let hex: String = b.iter().take(16).map(|x| format!("{x:02x}")).collect();
                format!("x'{hex}{}'", if b.len() > 16 { "…" } else { "" })
            }
        }
    }
}

/// The integer equal to `r`, if there is one in the i64 range.
pub fn real_as_int(r: f64) -> Option<i64> {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    ((-LIMIT..LIMIT).contains(&r) && r.trunc() == r).then_some(r as i64)
}

fn cmp_int_real(i: i64, r: f64) -> Ordering {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if r >= LIMIT {
        return Ordering::Less;
    }
    if r < -LIMIT {
        return Ordering::Greater;
    }
    let t = r.trunc();
    i.cmp(&(t as i64)).then_with(|| 0.0f64.partial_cmp(&(r - t)).unwrap_or(Ordering::Equal))
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Coll {
    Binary,
    NoCase,
    Rtrim,
    /// An application-defined collation, or one that could not be determined.
    Unknown(String),
}

impl Coll {
    pub fn from_name(n: &str) -> Coll {
        match n.to_ascii_uppercase().as_str() {
            "BINARY" => Coll::Binary,
            "NOCASE" => Coll::NoCase,
            "RTRIM" => Coll::Rtrim,
            o => Coll::Unknown(o.to_string()),
        }
    }

    /// `None` when the order cannot be known.
    pub fn cmp(&self, a: &[u8], b: &[u8], enc: Encoding) -> Option<Ordering> {
        if a == b {
            return Some(Ordering::Equal);
        }
        Some(match self {
            Coll::Binary => a.cmp(b),
            Coll::NoCase => nocase(&enc.decode(a), &enc.decode(b)),
            Coll::Rtrim => rtrim(&enc.decode(a)).cmp(rtrim(&enc.decode(b))),
            Coll::Unknown(_) => return None,
        })
    }
}

fn rtrim(b: &[u8]) -> &[u8] {
    &b[..b.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1)]
}

/// Same rules as sqlite3StrNICmp followed by a length comparison: ASCII only, stops at NUL.
fn nocase(a: &[u8], b: &[u8]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
        if x != y {
            return x.cmp(&y);
        }
        if x == 0 {
            break;
        }
    }
    a.len().cmp(&b.len())
}

/// Compares in SQLite's order: NULL, numbers, text, blobs.
pub fn compare(a: &Val, b: &Val, coll: &Coll, enc: Encoding) -> Option<Ordering> {
    use Val::*;
    fn class(v: &Val) -> u8 {
        match v {
            _ if v.is_null() => 0,
            Null | Int(_) | Real(_) => 1,
            Text(_) => 2,
            Blob(_) => 3,
        }
    }
    Some(match (a, b) {
        (Int(x), Int(y)) => x.cmp(y),
        (Real(x), Real(y)) if !x.is_nan() && !y.is_nan() => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (Int(x), Real(y)) if !y.is_nan() => cmp_int_real(*x, *y),
        (Real(x), Int(y)) if !x.is_nan() => cmp_int_real(*y, *x).reverse(),
        (Text(x), Text(y)) => return coll.cmp(x, y, enc),
        (Blob(x), Blob(y)) => x.cmp(y),
        _ => class(a).cmp(&class(b)),
    })
}

pub fn be(b: &[u8], at: usize, n: usize) -> Option<u64> {
    Some(b.get(at..at.checked_add(n)?)?.iter().fold(0, |a, &x| a << 8 | u64::from(x)))
}

pub fn be16(b: &[u8], at: usize) -> Option<usize> {
    be(b, at, 2).map(|v| v as usize)
}

pub fn be32(b: &[u8], at: usize) -> Option<u32> {
    be(b, at, 4).map(|v| v as u32)
}

#[inline]
pub fn varint(b: &[u8], at: &mut usize) -> Option<u64> {
    match b.get(*at) {
        Some(&c) if c < 0x80 => {
            *at += 1;
            Some(u64::from(c))
        }
        _ => long_varint(b, at),
    }
}

/// The length of a payload: SQLite takes seven bits of each of up to nine bytes, and keeps 32 bits.
#[inline]
pub fn payload_length(b: &[u8], at: &mut usize) -> Option<u32> {
    let mut r = 0u32;
    for _ in 0..9 {
        let c = *b.get(*at)?;
        *at += 1;
        r = r << 7 | u32::from(c & 0x7f);
        if c < 0x80 {
            break;
        }
    }
    Some(r)
}

fn long_varint(b: &[u8], at: &mut usize) -> Option<u64> {
    let mut r = 0u64;
    for i in 0..9 {
        let c = *b.get(*at)?;
        *at += 1;
        if i == 8 {
            return Some(r << 8 | u64::from(c));
        }
        r = r << 7 | u64::from(c & 0x7f);
        if c < 0x80 {
            break;
        }
    }
    Some(r)
}

/// More than SQLite reads: 3 bytes for each of 32,768 columns, and for the length itself.
const MAX_HEADER: usize = 98_307;
/// Values below this size are never left out.
const BIG: usize = 1000;

/// The places of big values in a record that nobody needs, from its header at the start of `p`.
/// `None` if more of the header must be read first. Empty if anything is wrong with it.
pub fn unneeded(p: &[u8], len: usize, needs: impl Fn(usize) -> bool) -> Option<Vec<(usize, usize)>> {
    let mut at = 0;
    let hdr = usize::try_from(varint(p, &mut at)?).ok().filter(|&h| h <= MAX_HEADER && h <= len);
    let Some(hdr) = hdr else { return Some(vec![]) };
    let head = p.get(..hdr)?;
    let (mut out, mut pos, mut col) = (vec![], hdr, 0);
    while at < hdr {
        let Some(t) = varint(head, &mut at) else { return Some(vec![]) };
        let size = match t {
            0 | 8 | 9 => 0,
            1..=4 => t as usize,
            5 => 6,
            6 | 7 => 8,
            _ => usize::try_from(t / 2).unwrap_or(len).saturating_sub(6),
        };
        let end = pos.saturating_add(size);
        if end > len {
            return Some(vec![]);
        }
        if size >= BIG && !needs(col) {
            out.push((pos, end));
        }
        (pos, col) = (end, col + 1);
    }
    if pos != len {
        out.clear();
    }
    Some(out)
}

/// Splits a record into its values. The outer lifetime is that of the page buffer. Values at the places
/// in `left_out` are missing in `p` and become empty.
/// SQLite cannot find entries of an index if a number in their header is longer than necessary, at least up to
/// that of the last value to compare. There are `sorted` of them.
#[allow(clippy::ptr_arg)] // Borrowed payloads must keep their own lifetime.
pub fn decode_record<'a>(
    p: &Cow<'a, [u8]>,
    left_out: &[(usize, usize)],
    sorted: usize,
    out: &mut Vec<Val<'a>>,
) -> Result<(), &'static str> {
    match p {
        Cow::Borrowed(b) => decode(b, left_out, sorted, out, Cow::Borrowed),
        Cow::Owned(b) => decode(b, left_out, sorted, out, |b| Cow::Owned(b.to_vec())),
    }
}

fn decode<'p, 'a>(
    p: &'p [u8],
    mut left_out: &[(usize, usize)],
    sorted: usize,
    out: &mut Vec<Val<'a>>,
    bytes: impl Fn(&'p [u8]) -> Cow<'a, [u8]>,
) -> Result<(), &'static str> {
    const HDR: &str = "malformed record header";
    const SHORT: &str = "record extends past its payload";
    out.clear();
    let mut at = 0;
    let hdr = usize::try_from(varint(p, &mut at).ok_or(HDR)?).map_err(|_| HDR)?;
    let (head, mut body) = p.split_at_checked(hdr).filter(|_| hdr > at && hdr <= MAX_HEADER).ok_or(HDR)?;
    // Where the values before this one end in the whole record.
    let mut pos = p.len() - body.len();
    if sorted > 0 && head[0] == 0x80 {
        return Err(HDR);
    }
    while at < hdr {
        if out.len() < sorted && head[at] == 0x80 {
            return Err(HDR);
        }
        let t = varint(head, &mut at).ok_or(HDR)?;
        if t >= 12 {
            let len = usize::try_from((t - 12) / 2).map_err(|_| HDR)?;
            let stored = match left_out.split_first() {
                // An empty value may be at the same place.
                Some((&(start, end), rest)) if start == pos && len > 0 => {
                    left_out = rest;
                    pos = end;
                    0
                }
                _ => len,
            };
            let (b, rest) = body.split_at_checked(stored).ok_or(SHORT)?;
            body = rest;
            pos += stored;
            out.push(if t & 1 == 1 { Val::Text(bytes(b)) } else { Val::Blob(bytes(b)) });
            continue;
        }
        let len = match t {
            0 | 8 | 9 => 0,
            1..=4 => t as usize,
            5 => 6,
            10 | 11 => return Err("reserved serial type in record"),
            _ => 8,
        };
        let (b, rest) = body.split_at_checked(len).ok_or(SHORT)?;
        body = rest;
        pos += len;
        out.push(match t {
            0 => Val::Null,
            // 8 is the number 0, which is what no bytes amount to below.
            9 => Val::Int(1),
            _ => {
                if let Some(b) = b.first_chunk() {
                    out.push(match t {
                        6 => Val::Int(i64::from_be_bytes(*b)),
                        _ => Val::Real(f64::from_be_bytes(*b)),
                    });
                    continue;
                }
                let first = b.first().map_or(0, |&b| i64::from(b.cast_signed()));
                Val::Int(b.iter().skip(1).fold(first, |n, &b| n << 8 | i64::from(b)))
            }
        });
    }
    if !body.is_empty() {
        return Err("record size does not match its payload");
    }
    Ok(())
}

/// Whether every version of SQLite converts this decimal number to the same float, which is the nearest one.
///
/// Some versions multiply or divide with 53 bits, others with 64 or more, and round the result to 53 bits. That makes
/// no difference if all steps are exact, or if the number is not close to the middle between two floats. Measured
/// with 13 versions from 3.26 to 3.55, they differ only up to 5 units of the 64th bit from there.
pub fn portable_decimal(s: &str) -> bool {
    const MARGIN: u64 = 8;
    let (mantissa, exp) = s.trim().split_once(['e', 'E']).unwrap_or((s.trim(), "0"));
    let Ok(exp) = exp.parse::<i32>() else { return false };
    let (mut number, mut digits, mut behind, mut point) = (0u64, 0, 0, false);
    for c in mantissa.bytes() {
        match c {
            b'0'..=b'9' if digits == 15 => return false,
            b'0'..=b'9' => {
                number = number * 10 + u64::from(c - b'0');
                digits += 1;
                behind += i32::from(point);
            }
            b'.' => point = true,
            _ => {}
        }
    }
    let mut exp = exp.saturating_sub(behind);
    while number > 0 && number.is_multiple_of(10) {
        number /= 10;
        exp = exp.saturating_add(1);
    }
    // Larger powers of ten are no exact floats.
    if !(-22..=22).contains(&exp) {
        return false;
    }
    let power = 10u128.pow(exp.unsigned_abs());
    if exp >= 0 {
        // As an integer of 64 bits, or exact.
        let value = u128::from(number) * power;
        return value < 1 << 63 || value >> value.trailing_zeros() < 1 << 53;
    }
    if number == 0 {
        return true;
    }
    // The first 64 bits of the quotient, which begins with a one.
    let (mut rest, mut by, mut bits) = (u128::from(number), power, 0u64);
    while rest >= 2 * by {
        by *= 2;
    }
    while rest < by {
        rest *= 2;
    }
    for _ in 0..64 {
        let one = rest >= by;
        bits = bits << 1 | u64::from(one);
        rest = (rest - if one { by } else { 0 }) * 2;
    }
    (bits & 0x7ff).abs_diff(0x400) > MARGIN
}

/// Converts text to a number the way column affinity does, if it looks like one entirely.
pub fn text_to_number(utf8: &[u8]) -> Option<Val<'static>> {
    let s = std::str::from_utf8(utf8).ok()?;
    let s = s.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c']);
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    // Rust also knows inf and nan.
    if !digits.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return None;
    }
    if let Ok(i) = s.parse::<i64>() {
        return Some(Val::Int(i));
    }
    // What is too large becomes infinity, which is a number too.
    let r: f64 = s.parse().ok()?;
    Some(real_as_int(r).map_or(Val::Real(r), Val::Int))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints() {
        let mut at = 0;
        assert_eq!(varint(&[0x81, 0x00], &mut at), Some(128));
        at = 0;
        assert_eq!(varint(&[0xff; 9], &mut at), Some(u64::MAX));
        at = 0;
        assert_eq!(varint(&[0x81], &mut at), None);
    }

    /// The places of big values, after one value of every small type.
    #[test]
    fn places_of_big_values() {
        let sizes = [0, 1, 2, 3, 4, 6, 8, 8, 0, 0];
        for (t, size) in sizes.into_iter().enumerate() {
            // A blob of 1000 bytes has type 2012.
            let head = [5, t as u8, 0x8f, 0x5c, 1];
            let len = head.len() + size + 1000 + 1;
            assert_eq!(unneeded(&head, len, |_| false), Some(vec![(5 + size, 1005 + size)]), "type {t}");
            assert_eq!(unneeded(&head, len, |c| c == 1), Some(vec![]));
            assert_eq!(unneeded(&head, len + 1, |_| false), Some(vec![]));
        }
    }

    /// Leaving out big values changes nothing else, however the record is cut into pieces.
    #[test]
    fn left_out() {
        for sizes in 0..2 * 5usize.pow(4) {
            // Between the big values, there is either a small one or an empty one.
            let small = usize::from(sizes < 5usize.pow(4));
            let size = |i: u32| [0, 999, 1000, 1001, 5000][sizes / 5usize.pow(i) % 5];
            let (mut head, mut body) = (vec![], vec![]);
            for i in 0..4 {
                let t = 2 * size(i) + 12 + (i as usize & 1);
                head.extend([0x81 + (t >> 14) as u8 - 1, 0x80 | (t >> 7 & 127) as u8, (t & 127) as u8, [12, 1][small]]);
                body.extend((0..size(i)).map(|n| (n % 251) as u8));
                body.extend(vec![i as u8; small]);
            }
            head.insert(0, 17);
            let whole = [head, body].concat();
            let needs = |i: usize| i % 2 == 1 || sizes >> (i / 2) & 1 == 1;
            assert_eq!(unneeded(&whole[..16], whole.len(), needs), None);
            for n in [17, 18, 1500, whole.len()].map(|n| n.min(whole.len())) {
                let places = unneeded(&whole[..n], whole.len(), needs).unwrap();
                assert_eq!(places.len(), (0..4).filter(|&i| size(i) >= BIG && !needs(2 * i as usize)).count());
                let mut kept = whole.clone();
                places.iter().rev().for_each(|&(a, b)| drop(kept.drain(a..b)));
                let (mut all, mut some) = (vec![], vec![]);
                decode_record(&Cow::Borrowed(&whole), &[], 0, &mut all).unwrap();
                decode_record(&Cow::Owned(kept), &places, 0, &mut some).unwrap();
                let show = |v: &Val| format!("{v:?}");
                for (i, (a, b)) in all.iter().zip(&some).enumerate() {
                    if i % 2 == 1 || needs(i) || size(i as u32 / 2) < BIG {
                        assert_eq!(show(a), show(b));
                    } else {
                        assert!(["Text([])", "Blob([])"].contains(&show(b).as_str()) && show(a)[..4] == show(b)[..4]);
                    }
                }
                assert_eq!(all.len(), some.len());
            }
            // Anything wrong: nothing is left out.
            assert_eq!(unneeded(&whole, whole.len() + 1, needs), Some(vec![]));
        }
    }

    #[test]
    fn mixed_number_order() {
        let c = |a, b| compare(&a, &b, &Coll::Binary, Encoding::Utf8).unwrap();
        assert_eq!(c(Val::Int(i64::MAX), Val::Real(9.223_372_036_854_776e18)), Ordering::Less);
        assert_eq!(c(Val::Int(1), Val::Real(1.5)), Ordering::Less);
        assert_eq!(c(Val::Int(-1), Val::Real(-1.5)), Ordering::Greater);
        assert_eq!(c(Val::Real(2.0), Val::Int(2)), Ordering::Equal);
    }

    /// All texts of up to four units, many of them invalid.
    #[test]
    fn utf16_equals_sqlite() {
        const UNITS: [u16; 13] =
            [0x27, 0x61, 0x20, 0xe9, 0x7ff, 0x800, 0xd7ff, 0xd800, 0xd839, 0xdbff, 0xdc00, 0xdfff, 0xffff];
        for (enc, name) in [(Encoding::Utf16le, "UTF-16le"), (Encoding::Utf16be, "UTF-16be")] {
            let c = rusqlite::Connection::open_in_memory().unwrap();
            c.execute_batch(&format!("PRAGMA encoding = '{name}'")).unwrap();
            let mut q = c.prepare("SELECT CAST(?1 AS TEXT)").unwrap();
            for n in 0..=4 {
                for mut i in 0..UNITS.len().pow(n) {
                    let mut b = vec![];
                    for _ in 0..n {
                        let u = UNITS[i % UNITS.len()];
                        b.extend(if enc == Encoding::Utf16le { u.to_le_bytes() } else { u.to_be_bytes() });
                        i /= UNITS.len();
                    }
                    let mut rows = q.query([&b]).unwrap();
                    let row = rows.next().unwrap().unwrap();
                    let theirs = match row.get_ref_unwrap(0) {
                        rusqlite::types::ValueRef::Text(t) => t,
                        v => panic!("{v:?}"),
                    };
                    assert_eq!(enc.decode(&b), theirs, "{name} {b:02x?}");
                }
            }
        }
    }

    #[test]
    fn numeric_text_equals_sqlite() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE t(a NUMERIC); INSERT INTO t VALUES (0)").unwrap();
        let mut put = c.prepare("UPDATE t SET a = ? RETURNING a").unwrap();
        let mut texts = vec![String::new()];
        let mut from = 0;
        for _ in 0..5 {
            let to = texts.len();
            for i in from..to {
                for ch in "019.eE+- \tx".chars() {
                    texts.push(format!("{}{ch}", texts[i]));
                }
            }
            from = to;
        }
        for n in [15, 16, 17, 18, 19, 20, 21, 300, 307, 308, 309, 310, 400, 5000] {
            for digit in ["1", "9", "0"] {
                let long = digit.repeat(n);
                texts.extend([long.clone(), format!("-{long}"), format!("{long}.5"), format!("0.{long}")]);
                texts.extend([
                    format!("{long}e-{n}"),
                    format!("1{}", "0".repeat(n)),
                    format!("1e{n}"),
                    format!("-1e-{n}"),
                ]);
            }
        }
        for near in 0..20 {
            texts.extend([format!("{}", (1u64 << 63) - 10 + near), format!("-{}", (1u64 << 63) - 10 + near)]);
            texts.extend([format!("{}.0", (1u64 << 53) - 10 + near), format!("1e{}", 99_999_999_990 + near)]);
        }
        let (mut numbers, mut wrong) = (0, vec![]);
        for t in &texts {
            use rusqlite::types::Value;
            let theirs: Value = put.query_row([t], |r| r.get(0)).unwrap();
            let same = match (&theirs, text_to_number(t.as_bytes())) {
                (Value::Text(_), None) => true,
                (Value::Integer(a), Some(Val::Int(b))) => *a == b,
                // The same number, but another type; see `apply_affinity`.
                (Value::Real(a), Some(Val::Int(b))) => *a == b as f64 && (b == 0 || b == i64::MIN),
                // The last digit is known to differ between versions of SQLite; see `portable_decimal`.
                (Value::Real(a), Some(Val::Real(b))) => *a == b || (a / b - 1.0).abs() < 1e-15,
                _ => false,
            };
            if !same {
                wrong.push(format!("{t:?}: SQLite {theirs:?}, here {:?}", text_to_number(t.as_bytes())));
            }
            numbers += u32::from(!matches!(theirs, Value::Text(_)));
        }
        assert!(
            wrong.is_empty(),
            "{}: {:#?}",
            wrong.len(),
            wrong.iter().step_by(1 + wrong.len() / 40).collect::<Vec<_>>()
        );
        assert!(numbers > 5000 && texts.len() > 150_000, "{numbers} of {}", texts.len());
    }

    /// The rule itself, computed in another way and exactly: newer versions of SQLite are right about all of these
    /// numbers, so that comparing with one of them would not show that the rule is too generous.
    #[test]
    fn distance_from_the_middle() {
        let mut state = 0x0dec_1a15_u64;
        let mut below = |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 8) % n
        };
        let mut refused = [0; 2];
        for i in 0..400_000 {
            let number = 1 + below(10u64.pow(1 + i % 15) - 1);
            let k = below(23) as u32;
            let (n, power) = (u128::from(number), 10u128.pow(k));
            let digits = number.to_string();
            let (a, b) = digits.split_at(below(digits.len() as u64 + 1) as usize);
            let exp = |e: u32| b.len() as i32 + if i % 2 == 0 { e as i32 } else { -(e as i32) };
            let text = [format!("{a}.{b}e{}", exp(k)), format!("{a}.{b}E{:+}", exp(k))][(i / 2 % 2) as usize].clone();
            let expected = if i % 2 == 0 {
                n * power < 1 << 63 || (n * power) as f64 as u128 == n * power
            } else {
                // 53 bits before the point, and the next eleven after it.
                let mut shift = 0;
                while (n << shift) / power < 1 << 52 {
                    shift += 1;
                }
                ((n << shift) % power * 2048 / power).abs_diff(1024) > 8
            };
            assert_eq!(portable_decimal(&text), expected, "{text}");
            refused[(i % 2) as usize] += u32::from(!expected);
        }
        assert!(refused[0] > 10_000 && refused[1] > 1_000, "{refused:?}");
        for (text, expected) in [
            // Without an exponent, all bits of the point count.
            ("0.1", true),
            ("123456789012345e4", true),
            ("123456789012345e5", false),
            ("1e22", true),
            ("1e23", false),
            ("1e-22", true),
            ("1e-23", false),
            // The same as 1e-22.
            ("10e-23", true),
            ("1.00e-20", true),
            ("0e99", false),
            ("0.0", true),
            ("1234567890123456", false),
        ] {
            assert_eq!(portable_decimal(text), expected, "{text}");
        }
    }

    #[test]
    fn numeric_text() {
        assert!(matches!(text_to_number(b" 12 "), Some(Val::Int(12))));
        assert!(matches!(text_to_number(b"1.5e3"), Some(Val::Int(1500))));
        assert!(matches!(text_to_number(b".5"), Some(Val::Real(_))));
        for bad in [&b"0x10"[..], b"", b".", b"1a", b"inf", b"nan", b"1e", b"--1"] {
            assert!(text_to_number(bad).is_none(), "{bad:?}");
        }
    }
}
