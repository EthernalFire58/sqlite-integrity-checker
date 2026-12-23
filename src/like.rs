//! Pattern matching as done by LIKE and GLOB.

enum Part {
    /// Any number of characters.
    Many,
    One,
    Char(char),
    /// `[^a-z]`
    Set(bool, Vec<(char, char)>),
    /// The pattern is malformed here: SQLite treats that as no match.
    Never,
}

impl Part {
    fn matches(&self, c: char) -> bool {
        match self {
            Part::Many | Part::One => true,
            Part::Char(p) => *p == c,
            Part::Set(invert, ranges) => ranges.iter().any(|(a, b)| (*a..=*b).contains(&c)) != *invert,
            Part::Never => false,
        }
    }
}

/// Ignores the case of ASCII letters.
pub fn like(pattern: &str, text: &str, escape: Option<char>) -> bool {
    let mut parts = vec![];
    let mut it = pattern.chars().map(|c| c.to_ascii_lowercase());
    let mut raw = pattern.chars();
    while let (Some(p), Some(c)) = (it.next(), raw.next()) {
        parts.push(if Some(c) == escape {
            raw.next();
            it.next().map_or(Part::Never, Part::Char)
        } else {
            match p {
                '%' => Part::Many,
                '_' => Part::One,
                p => Part::Char(p),
            }
        });
    }
    run(&parts, &text.chars().map(|c| c.to_ascii_lowercase()).collect::<Vec<_>>())
}

pub fn glob(pattern: &str, text: &str) -> bool {
    let mut parts = vec![];
    let mut it = pattern.chars().peekable();
    while let Some(c) = it.next() {
        parts.push(match c {
            '*' => Part::Many,
            '?' => Part::One,
            '[' => {
                let mut ranges = vec![];
                let invert = it.next_if_eq(&'^').is_some();
                if it.next_if_eq(&']').is_some() {
                    ranges.push((']', ']'));
                }
                let mut before = None;
                loop {
                    match (it.next(), before) {
                        (None, _) => break Part::Never,
                        (Some(']'), _) => break Part::Set(invert, ranges),
                        (Some('-'), Some(from)) if it.peek().is_some_and(|&c| c != ']') => {
                            ranges.extend(it.next().map(|to| (from, to)));
                            before = None;
                        }
                        (Some(c), _) => {
                            ranges.push((c, c));
                            before = Some(c);
                        }
                    }
                }
            }
            c => Part::Char(c),
        });
    }
    run(&parts, &text.chars().collect::<Vec<_>>())
}

fn run(parts: &[Part], text: &[char]) -> bool {
    let (mut p, mut t) = (0, 0);
    // Where to go on if the current attempt fails: after the last `%`, one character later.
    let mut retry = None;
    loop {
        match parts.get(p) {
            Some(Part::Many) => {
                retry = Some((p + 1, t));
                p += 1;
                continue;
            }
            Some(part) if t < text.len() && part.matches(text[t]) => {
                p += 1;
                t += 1;
                continue;
            }
            None if t == text.len() => return true,
            _ => {}
        }
        match retry {
            Some((rp, rt)) if rt < text.len() => {
                retry = Some((rp, rt + 1));
                (p, t) = (rp, rt + 1);
            }
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    /// Every short pattern over a small alphabet, compared with SQLite.
    fn words(alphabet: &[&str], len: usize) -> Vec<String> {
        let mut all = vec![String::new()];
        let mut last = all.clone();
        for _ in 0..len {
            last = last.iter().flat_map(|w| alphabet.iter().map(move |a| format!("{w}{a}"))).collect();
            all.extend(last.iter().cloned());
        }
        all
    }

    fn compare(sql: &str, patterns: &[String], texts: &[String], ours: impl Fn(&str, &str) -> bool) {
        let c = Connection::open_in_memory().unwrap();
        let mut q = c.prepare(sql).unwrap();
        let (mut hits, mut n) = (0, 0);
        for p in patterns {
            for t in texts {
                let theirs: bool = q.query_row([p, t], |r| r.get(0)).unwrap();
                assert_eq!(ours(p, t), theirs, "pattern {p:?}, text {t:?}");
                hits += u32::from(theirs);
                n += 1;
            }
        }
        assert!(hits > 100 && hits < n / 2, "{hits} of {n}");
    }

    #[test]
    fn like_equals_sqlite() {
        let (p, t) = (words(&["a", "B", "%", "_", "é"], 5), words(&["A", "b", "é"], 3));
        compare("SELECT ?2 LIKE ?1", &p, &t, |p, t| super::like(p, t, None));
        for e in ['%', '_', 'a', '!'] {
            let (p, t) = (words(&["a", "%", "_", "!"], 4), words(&["a", "%", "_", "A", "!"], 2));
            compare(&format!("SELECT ?2 LIKE ?1 ESCAPE '{e}'"), &p, &t, |p, t| super::like(p, t, Some(e)));
        }
    }

    #[test]
    fn glob_equals_sqlite() {
        let (p, t) = (words(&["a", "c", "*", "?", "[", "]", "^", "-"], 5), words(&["a", "b", "-", "]", "^", "C"], 1));
        compare("SELECT ?2 GLOB ?1", &p, &t, super::glob);
        let (p, t) = (words(&["a", "*", "?", "[^a-b]", "[]c-]"], 4), words(&["a", "c", "]", "é"], 3));
        compare("SELECT ?2 GLOB ?1", &p, &t, super::glob);
    }
}
