//! SQLite's functions for dates and times, as far as their results do not depend on its version or on the time zone.

use crate::expr::{Func, Unsure, is_inf};
use crate::func::{LONGEST, plain};
use crate::value::{Encoding, Val, portable_decimal, text_to_number};
use std::fmt::Write;

const DAY: i64 = 86_400_000;
/// The start of 1970 as a Julian day, in milliseconds.
const UNIX: i64 = 210_866_760_000_000;
/// Those of the years 0 to 9999, the only ones that all versions print in the same way.
const RANGE: std::ops::Range<i64> = 148_699_540_800_000..464_269_060_800_000;

struct Date {
    year: i64,
    month: i64,
    day: i64,
}

fn days_of_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// The days since the start of 1970. The day may be too large for its month.
fn number(d: &Date) -> i64 {
    // Years that start in March, so that a leap day is their last one.
    let (y, m) = if d.month > 2 { (d.year, d.month - 3) } else { (d.year - 1, d.month + 9) };
    y * 365 + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + (153 * m + 2) / 5 + d.day - 719_469
}

fn date(days: i64) -> Date {
    let n = days + 719_468;
    let era = n.div_euclid(146_097);
    let n = n.rem_euclid(146_097);
    let y = (n - n / 1460 + n / 36_524 - n / 146_096) / 365;
    let n = n - (365 * y + y / 4 - y / 100);
    let m = (5 * n + 2) / 153;
    let (month, day) = (if m < 10 { m + 3 } else { m - 9 }, n - (153 * m + 2) / 5 + 1);
    Date { year: era * 400 + y + i64::from(month <= 2), month, day }
}

/// Exactly so many digits at the start.
fn digits(s: &str, n: usize) -> Option<(i64, &str)> {
    let (a, b) = s.split_at_checked(n)?;
    a.bytes().all(|c| c.is_ascii_digit()).then(|| Some((a.parse().ok()?, b)))?
}

const SPACES: [char; 6] = [' ', '\t', '\n', '\r', '\x0b', '\x0c'];

/// Whether all versions get the right milliseconds from the seconds. Those before 3.51 do not round them.
fn survives(seconds: f64, ms: i64) -> bool {
    (seconds * 1000.0) as i64 == ms
}

/// `HH:MM`, `HH:MM:SS` or `HH:MM:SS.SSS`, in milliseconds, and what follows. `None` if it is not a time.
fn clock(s: &str) -> Result<Option<(i64, &str)>, Unsure> {
    let two = |s, max| digits(s, 2).filter(|(n, _)| *n <= max);
    let Some((h, rest)) = two(s, 24) else { return Ok(None) };
    let Some((m, rest)) = rest.strip_prefix(':').and_then(|s| two(s, 59)) else { return Ok(None) };
    if h == 24 {
        // Some versions take it for the start of the next day.
        return Err(Unsure);
    }
    let minutes = (h * 60 + m) * 60_000;
    let Some(rest) = rest.strip_prefix(':') else { return Ok(Some((minutes, rest))) };
    let Some((s, rest)) = two(rest, 59) else { return Ok(None) };
    let (mut ms, mut after) = (0, rest);
    if let Some(r) = rest.strip_prefix('.').filter(|r| r.starts_with(|c: char| c.is_ascii_digit())) {
        let n = r.bytes().take_while(u8::is_ascii_digit).count();
        if n > 3 {
            // Rounded or cut off.
            return Err(Unsure);
        }
        let (value, rest) = digits(r, n).ok_or(Unsure)?;
        let scale = 10i64.pow(n as u32);
        (ms, after) = (value * 1000 / scale, rest);
        if !survives(s as f64 + value as f64 / scale as f64, s * 1000 + ms) {
            return Err(Unsure);
        }
    }
    Ok(Some((minutes + s * 1000 + ms, after)))
}

/// `Z` or `+HH:MM` or nothing, in milliseconds. `None` if it is something else.
fn zone(s: &str) -> Option<i64> {
    let s = s.trim_start_matches(SPACES);
    let (offset, rest) = match s.chars().next() {
        None => return Some(0),
        Some('Z' | 'z') => (0, &s[1..]),
        Some(c @ ('+' | '-')) => {
            let (h, rest) = digits(&s[1..], 2).filter(|(h, _)| *h <= 14)?;
            let (m, rest) = digits(rest.strip_prefix(':')?, 2).filter(|(m, _)| *m <= 59)?;
            ((h * 60 + m) * if c == '-' { -60_000 } else { 60_000 }, rest)
        }
        _ => return None,
    };
    rest.trim_start_matches(SPACES).is_empty().then_some(offset)
}

/// A point in time, or a number that could mean different things.
enum Start {
    Time(i64),
    Number(f64),
}

/// `YYYY-MM-DD` with or without a time, or a time alone. `None` if it is something else.
fn written(s: &str) -> Result<Option<i64>, Unsure> {
    let date = |s| {
        let (year, s) = digits(s, 4)?;
        let (month, s) = digits(s.strip_prefix('-')?, 2).filter(|(m, _)| (1..=12).contains(m))?;
        let (day, s) = digits(s.strip_prefix('-')?, 2).filter(|(d, _)| (1..=31).contains(d))?;
        Some((Date { year, month, day }, s))
    };
    if let Some(rest) = s.strip_prefix('-') {
        // A year before 0, or a number.
        return if rest.contains(['-', ':']) { Err(Unsure) } else { Ok(None) };
    }
    let date = date(s);
    let dated = date.is_some();
    let (day, rest) = match date {
        Some((d, rest)) => {
            if d.day > days_of_month(d.year, d.month) {
                // Some versions correct this, others only if there is more to do.
                return Err(Unsure);
            }
            (number(&d), rest.trim_start_matches(|c| c == 'T' || SPACES.contains(&c)))
        }
        None => (number(&Date { year: 2000, month: 1, day: 1 }), s),
    };
    if rest.is_empty() && !s.is_empty() {
        return Ok(Some(UNIX + day * DAY));
    }
    let Some((time, rest)) = clock(rest)? else { return Ok(None) };
    let Some(zone) = zone(rest) else { return Ok(None) };
    // Without a date, some changes forget the time zone.
    if zone != 0 && !dated {
        return Err(Unsure);
    }
    Ok(Some(UNIX + day * DAY + time - zone))
}

fn start(v: &Val, enc: Encoding) -> Result<Option<Start>, Unsure> {
    let r = match v {
        Val::Null => return Ok(None),
        Val::Int(i) => *i as f64,
        Val::Real(r) => *r,
        v => {
            let s = plain(v, enc)?;
            if let Some(t) = written(&s)? {
                return Ok(Some(Start::Time(t)));
            }
            if ["now", "subsec", "subsecond"].iter().any(|w| s.eq_ignore_ascii_case(w)) || is_inf(s.as_bytes()) {
                return Err(Unsure);
            }
            match text_to_number(s.as_bytes()) {
                None => return Ok(None),
                Some(_) if !portable_decimal(&s) => return Err(Unsure),
                Some(Val::Int(i)) => i as f64,
                Some(Val::Real(r)) => r,
                Some(_) => return Err(Unsure),
            }
        }
    };
    if r.is_nan() { Ok(None) } else { Ok(Some(Start::Number(r))) }
}

/// Adds months or years. The day stays, even if the new month is too short for it.
fn months(t: i64, n: i64) -> i64 {
    let (days, time) = ((t - UNIX).div_euclid(DAY), (t - UNIX).rem_euclid(DAY));
    let d = date(days);
    let m = d.year * 12 + d.month - 1 + n;
    UNIX + number(&Date { year: m.div_euclid(12), month: m.rem_euclid(12) + 1, day: d.day }) * DAY + time
}

/// What follows the first argument. `None` if SQLite does not know it.
fn modify(t: i64, m: &str) -> Result<Option<i64>, Unsure> {
    let lower = m.to_ascii_lowercase();
    let (days, time) = ((t - UNIX).div_euclid(DAY), (t - UNIX).rem_euclid(DAY));
    // Here, SQLite takes the time apart and puts it together again.
    let ms = time % 60_000;
    let of_day = time as f64 / 1000.0;
    let old = of_day.fract() + (ms / 1000) as f64;
    let whole = survives(ms as f64 / 1000.0, ms) && survives(old, ms);
    if let Some(what) = lower.strip_prefix("start of ") {
        let d = date(days);
        let d = match what {
            "day" => d,
            "month" => Date { day: 1, ..d },
            "year" => Date { day: 1, month: 1, ..d },
            _ => return Err(Unsure),
        };
        return Ok(Some(UNIX + number(&d) * DAY));
    }
    if let Some(day) = lower.strip_prefix("weekday ") {
        let Some((day, "")) = digits(day, 1).filter(|(d, _)| *d < 7) else { return Err(Unsure) };
        if !whole {
            return Err(Unsure);
        }
        // The first day of 1970 was a Thursday.
        let today = (days + 4).rem_euclid(7);
        return Ok(Some(UNIX + (days + (day - today).rem_euclid(7)) * DAY + time));
    }
    let Some(sign) = m.chars().next().filter(|c| c.is_ascii_digit() || "+-".contains(*c)) else {
        // A word that is not known to all versions, or is about the time zone.
        return Err(Unsure);
    };
    if m.contains(':') {
        let Some((time, "")) = clock(m.strip_prefix(['+', '-']).unwrap_or(m))? else { return Err(Unsure) };
        return Ok(Some(if sign == '-' { t - time } else { t + time }));
    }
    let end = m.find(SPACES).unwrap_or(m.len());
    if m[1..end].contains('-') {
        // A date to add, for some versions.
        return Err(Unsure);
    }
    let Some(n) = text_to_number(&m.as_bytes()[..end]) else { return Ok(None) };
    if !portable_decimal(&m[..end]) {
        return Err(Unsure);
    }
    let unit = lower[end..].trim_start_matches(SPACES);
    let ms = match unit.strip_suffix('s').unwrap_or(unit) {
        "second" => 1000,
        "minute" => 60_000,
        "hour" => 3_600_000,
        "day" => DAY,
        long @ ("month" | "year") => {
            let Val::Int(n) = n else { return Err(Unsure) };
            // Which is more than 9999 years.
            if n.abs() > 120_000 || !whole {
                return Err(Unsure);
            }
            return Ok(Some(months(t, if long == "year" { 12 * n } else { n })));
        }
        _ => return Ok(None),
    };
    match n {
        Val::Int(n) => Ok(Some(n.checked_mul(ms).and_then(|n| t.checked_add(n)).ok_or(Unsure)?)),
        Val::Real(r) => {
            let x = r * ms as f64;
            // The order of the multiplications has changed.
            let certain = x.abs() < 1e15 && ((x.abs().fract()) - 0.5).abs() > 1e-3;
            if certain { Ok(Some(t + (x + 0.5f64.copysign(x)) as i64)) } else { Err(Unsure) }
        }
        _ => Err(Unsure),
    }
}

/// The time in milliseconds, or `None` for NULL.
fn time(args: &[Val], enc: Encoding) -> Result<Option<i64>, Unsure> {
    // Without arguments, it is the current time.
    let (first, mut rest) = args.split_first().ok_or(Unsure)?;
    let mut t = match start(first, enc)? {
        None => return Ok(None),
        Some(Start::Time(t)) => t,
        Some(Start::Number(r)) => {
            let unix = match rest.first() {
                None => false,
                Some(Val::Null) => return Ok(None),
                Some(m) => plain(m, enc)?.eq_ignore_ascii_case("unixepoch"),
            };
            if unix {
                rest = &rest[1..];
                let ms = r * 1000.0;
                // Only newer versions round it.
                if ms.fract() != 0.0 || ms.abs() > 1e15 {
                    return Err(Unsure);
                }
                UNIX + ms as i64
            } else if (0.0..5_373_484.5).contains(&r) {
                (r * DAY as f64 + 0.5) as i64
            } else if rest.is_empty() {
                return Ok(None);
            } else {
                return Err(Unsure);
            }
        }
    };
    for m in rest {
        // Years beyond this range may become valid again, but not in all versions.
        if !RANGE.contains(&t) {
            return Err(Unsure);
        }
        if m.is_null() {
            return Ok(None);
        }
        match modify(t, &plain(m, enc)?)? {
            None => return Ok(None),
            Some(new) => t = new,
        }
    }
    if RANGE.contains(&t) { Ok(Some(t)) } else { Err(Unsure) }
}

fn format(format: &str, t: i64) -> Result<String, Unsure> {
    let (days, ms) = ((t - UNIX).div_euclid(DAY), (t - UNIX).rem_euclid(DAY));
    let d = date(days);
    let (h, m, s) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60);
    let of_year = days - number(&Date { year: d.year, month: 1, day: 1 });
    // From Sunday.
    let weekday = (days + 4).rem_euclid(7);
    let mut out = String::new();
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let done = match chars.next() {
            Some('d') => write!(out, "{:02}", d.day),
            Some('f') => write!(out, "{s:02}.{:03}", ms % 1000),
            Some('H') => write!(out, "{h:02}"),
            Some('j') => write!(out, "{:03}", of_year + 1),
            Some('m') => write!(out, "{:02}", d.month),
            Some('M') => write!(out, "{m:02}"),
            Some('s') => write!(out, "{}", (t - UNIX).div_euclid(1000)),
            Some('S') => write!(out, "{s:02}"),
            Some('w') => write!(out, "{weekday}"),
            Some('W') => write!(out, "{:02}", (of_year + 7 - (weekday + 6) % 7) / 7),
            Some('Y') => write!(out, "{:04}", d.year),
            Some('%') => write!(out, "%"),
            // Old versions do not know the others.
            _ => return Err(Unsure),
        };
        done.map_err(|_| Unsure)?;
        if out.len() > LONGEST {
            return Err(Unsure);
        }
    }
    Ok(out)
}

/// One of these functions. NULL among the arguments does not always mean that there is no error.
pub fn call(f: Func, args: &[Val], enc: Encoding) -> Result<Val<'static>, Unsure> {
    let text = |s: String| Ok(Val::Text(enc.encode_result(&s).ok_or(Unsure)?.into()));
    if f == Func::StrFTime {
        let (how, args) = args.split_first().ok_or(Unsure)?;
        if how.is_null() {
            return Ok(Val::Null);
        }
        let how = plain(how, enc)?;
        return time(args, enc)?.map_or(Ok(Val::Null), |t| text(format(&how, t)?));
    }
    let Some(t) = time(args, enc)? else { return Ok(Val::Null) };
    match f {
        Func::Date => text(format("%Y-%m-%d", t)?),
        Func::Time => text(format("%H:%M:%S", t)?),
        Func::DateTime => text(format("%Y-%m-%d %H:%M:%S", t)?),
        Func::JulianDay => Ok(Val::Real(t as f64 / DAY as f64)),
        Func::UnixEpoch => Ok(Val::Int((t - UNIX).div_euclid(1000))),
        _ => Err(Unsure),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar() {
        let first = number(&Date { year: 0, month: 1, day: 1 });
        let (mut n, mut day_of_1970) = (first, None);
        for year in 0..10_000 {
            for month in 1..=12 {
                for day in 1..=days_of_month(year, month) {
                    let d = date(n);
                    assert_eq!((d.year, d.month, d.day), (year, month, day));
                    assert_eq!(number(&d), n);
                    if (year, month, day) == (1970, 1, 1) {
                        day_of_1970 = Some(n);
                    }
                    n += 1;
                }
            }
        }
        assert_eq!(day_of_1970, Some(0));
        assert_eq!(UNIX + first * DAY..UNIX + n * DAY, RANGE);
    }
}
