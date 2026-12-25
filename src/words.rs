//! Splits text into words exactly as the tokenizers of SQLite's full-text search do, including what they do with invalid
//! UTF-8. Those of FTS3 and FTS4 have the same names as those of FTS5, but differ in many details.

use crate::unicode::{BASE, BLOCKS, CATEGORIES, MARKED, OFFSETS, RANGES, SEPARATORS, UPPER};

/// Longer words are left alone by `porter`.
const MAX_STEM: usize = 64;

enum Base {
    /// Which characters belong to words. All others than ASCII do.
    Ascii([bool; 128]),
    Unicode61(Box<Unicode>),
    Trigram {
        fold: bool,
        marks: Marks,
    },
}

/// What becomes of letters with marks, such as accents.
#[derive(Clone, Copy, PartialEq)]
enum Marks {
    Kept,
    /// Only one of them is removed.
    One,
    All,
}

struct Unicode {
    /// Whether this is the tokenizer of FTS3 and FTS4.
    old: bool,
    ascii: [bool; 128],
    categories: [bool; 32],
    /// Characters that are treated differently than their category.
    exceptions: Vec<u32>,
    marks: Marks,
}

pub struct Words {
    base: Base,
    /// What makes the stem of a word.
    stem: Option<fn(&mut Vec<u8>)>,
}

/// Why there are no [`Words`].
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// SQLite does not have it.
    Unknown(String),
    BadOptions,
}

fn marks(arg: &[u8]) -> Option<Marks> {
    match arg {
        b"0" => Some(Marks::Kept),
        b"1" => Some(Marks::One),
        b"2" => Some(Marks::All),
        _ => None,
    }
}

impl Words {
    /// The parameters of `tokenize`, as FTS5 splits them.
    pub fn new(args: &[Vec<u8>]) -> Result<Words, Refused> {
        let is = |a: &[u8], name: &str| a.eq_ignore_ascii_case(name.as_bytes());
        let stems = args.iter().take_while(|a| is(a, "porter")).count();
        let (name, options) = args[stems..].split_first().map_or((&b"unicode61"[..], &[][..]), |(n, o)| (n, o));
        let known = ["unicode61", "ascii", "trigram"].iter().find(|k| is(name, k));
        let known = *known.ok_or_else(|| Refused::Unknown(String::from_utf8_lossy(name).into_owned()))?;
        let (options, rest) = options.as_chunks::<2>();
        let base = if rest.is_empty() { Self::base(known, options) } else { None };
        Ok(Words { base: base.ok_or(Refused::BadOptions)?, stem: (stems > 0).then_some(stem) })
    }

    /// The parameters of `tokenize` in FTS3 and FTS4, which split them in another way, and take these names literally.
    pub fn old(args: &[Vec<u8>]) -> Result<Words, Refused> {
        let (name, options) = args.split_first().map_or((&b""[..], &[][..]), |(n, o)| (n, o));
        let letters = std::array::from_fn(|i| (i as u8).is_ascii_alphanumeric());
        let mut stem: Option<fn(&mut Vec<u8>)> = None;
        let base = match name {
            b"simple" => {
                // The first parameter means nothing.
                match options.get(1) {
                    None => Some(Base::Ascii(letters)),
                    Some(s) => s.is_ascii().then(|| Base::Ascii(std::array::from_fn(|i| !s.contains(&(i as u8))))),
                }
            }
            b"porter" => {
                let mut chars = letters;
                chars[usize::from(b'_')] = true;
                stem = Some(old_stem);
                Some(Base::Ascii(chars))
            }
            b"unicode61" => Unicode::old(options).map(|u| Base::Unicode61(Box::new(u))),
            n => return Err(Refused::Unknown(String::from_utf8_lossy(n).into_owned())),
        };
        Ok(Words { base: base.ok_or(Refused::BadOptions)?, stem })
    }

    fn base(name: &str, options: &[[Vec<u8>; 2]]) -> Option<Base> {
        let options = options.iter().map(|[k, v]| (k.to_ascii_lowercase(), &v[..]));
        match name {
            "ascii" => {
                let mut ascii = std::array::from_fn(|i| (i as u8).is_ascii_alphanumeric());
                for (k, v) in options {
                    let word = match &k[..] {
                        b"tokenchars" => true,
                        b"separators" => false,
                        _ => return None,
                    };
                    v.iter().filter(|c| c.is_ascii()).for_each(|&c| ascii[usize::from(c)] = word);
                }
                Some(Base::Ascii(ascii))
            }
            "trigram" => {
                let (mut fold, mut removed) = (true, Marks::Kept);
                for (k, v) in options {
                    match (&k[..], v) {
                        (b"case_sensitive", b"0") => fold = true,
                        (b"case_sensitive", b"1") => fold = false,
                        (b"remove_diacritics", v) => {
                            removed = if marks(v)? == Marks::Kept { Marks::Kept } else { Marks::All };
                        }
                        _ => return None,
                    }
                }
                (fold || removed == Marks::Kept).then_some(Base::Trigram { fold, marks: removed })
            }
            _ => Unicode::new(options.collect()).map(|u| Base::Unicode61(Box::new(u))),
        }
    }

    /// Calls `f` with each word of the text. `buf` is only there to be used again.
    pub fn each(&self, text: &[u8], buf: &mut Vec<u8>, mut f: impl FnMut(&[u8])) {
        let mut f = |word: &mut Vec<u8>| {
            if let Some(stem) = self.stem {
                stem(word);
            }
            f(word);
        };
        match &self.base {
            Base::Ascii(chars) => {
                let parts = text.split(|&c| c.is_ascii() && !chars[usize::from(c)]);
                for part in parts.filter(|p| !p.is_empty()) {
                    buf.clear();
                    buf.extend(part.iter().map(u8::to_ascii_lowercase));
                    f(buf);
                }
            }
            Base::Unicode61(u) => u.each(text, buf, f),
            Base::Trigram { fold: folded, marks } => {
                let mut rest = text;
                let mut next = || {
                    while !rest.is_empty() {
                        let c = read(&mut rest);
                        let c = if *folded { fold(c, *marks) } else { c };
                        if c != 0 {
                            return Some(c);
                        }
                    }
                    None
                };
                let (Some(mut a), Some(mut b)) = (next(), next()) else { return };
                while let Some(c) = next() {
                    buf.clear();
                    [a, b, c].iter().for_each(|&c| write(c, buf));
                    f(buf);
                    (a, b) = (b, c);
                }
            }
        }
    }
}

impl Unicode {
    fn new(options: Vec<(Vec<u8>, &[u8])>) -> Option<Unicode> {
        let chosen = options.iter().rev().find(|(k, _)| k == b"categories").map_or(&b"L* N* Co"[..], |(_, v)| v);
        let mut categories = [false; 32];
        for part in chosen.split(|c| b" \t".contains(c)).filter(|p| !p.is_empty()) {
            categories[0] = true;
            category_numbers(part)?.iter().for_each(|&n| categories[n] = true);
        }
        let mut ascii = [false; 128];
        let mut at = 0;
        for c in CATEGORIES {
            let end = (at + usize::from(c >> 5)).min(128);
            ascii[at..end].fill(categories[usize::from(c & 31)]);
            at = end;
        }
        ascii[0] = false;
        let mut u = Unicode { old: false, ascii, categories, exceptions: vec![], marks: Marks::One };
        for (k, mut v) in options {
            let word = match &k[..] {
                b"remove_diacritics" => {
                    u.marks = marks(v)?;
                    continue;
                }
                b"categories" => continue,
                b"tokenchars" => true,
                b"separators" => false,
                _ => return None,
            };
            while !v.is_empty() {
                let c = read(&mut v);
                if c < 128 {
                    u.ascii[c as usize] = word;
                } else if u.categories[category(c)] != word && !is_mark(c) {
                    u.exceptions.push(c);
                }
            }
        }
        u.exceptions.sort_unstable();
        Some(u)
    }

    fn old(options: &[Vec<u8>]) -> Option<Unicode> {
        let mut u =
            Unicode { old: true, ascii: [false; 128], categories: [false; 32], exceptions: vec![], marks: Marks::One };
        for o in options {
            let (word, mut rest) = if let Some(m) = o.strip_prefix(b"remove_diacritics=") {
                u.marks = marks(m)?;
                continue;
            } else if let Some(r) = o.strip_prefix(b"tokenchars=") {
                (true, r)
            } else {
                (false, o.strip_prefix(b"separators=")?)
            };
            while !rest.is_empty() {
                let c = read(&mut rest);
                if is_old_letter(c) != word && !is_mark(c) {
                    u.exceptions.push(c);
                }
            }
        }
        u.exceptions.sort_unstable();
        u.ascii = std::array::from_fn(|i| u.is_word(i as u32));
        Some(u)
    }

    fn is_word(&self, c: u32) -> bool {
        let usual = if self.old { is_old_letter(c) } else { self.categories[category(c)] };
        usual != (!self.exceptions.is_empty() && self.exceptions.binary_search(&c).is_ok())
    }

    fn each(&self, text: &[u8], buf: &mut Vec<u8>, mut f: impl FnMut(&mut Vec<u8>)) {
        let mut rest = text;
        let mut inside = false;
        while let Some(&first) = rest.first() {
            let belongs = if first.is_ascii() {
                rest = &rest[1..];
                let yes = self.ascii[usize::from(first)];
                if yes && !inside {
                    buf.clear();
                }
                if yes {
                    buf.push(first.to_ascii_lowercase());
                }
                yes
            } else {
                let c = read(&mut rest);
                let yes = self.is_word(c) || inside && is_mark(c);
                if yes && !inside {
                    buf.clear();
                }
                match fold(c, self.marks) {
                    // There, these count as negative numbers.
                    c if yes && self.old && c >= 1 << 31 => buf.push(c as u8),
                    c if yes && c != 0 => write(c, buf),
                    _ => {}
                }
                yes
            };
            if inside && !belongs {
                f(buf);
            }
            inside = belongs;
        }
        if inside {
            f(buf);
        }
    }
}

/// The next character, or what SQLite takes for one.
fn read(rest: &mut &[u8]) -> u32 {
    let Some((&first, mut tail)) = rest.split_first() else { return 0 };
    let mut c = u32::from(first);
    if first >= 0xc0 {
        c = match first {
            0xc0..0xe0 => c & 0x1f,
            0xe0..0xf0 => c & 0x0f,
            0xf0..0xf8 => c & 0x07,
            0xf8..=0xfb => c & 0x03,
            0xfd => 1,
            _ => 0,
        };
        while let Some((&b, t)) = tail.split_first().filter(|(b, _)| **b & 0xc0 == 0x80) {
            c = c << 6 | u32::from(b & 0x3f);
            tail = t;
        }
        if c < 0x80 || c & 0xffff_f800 == 0xd800 || c & 0xffff_fffe == 0xfffe {
            c = 0xfffd;
        }
    }
    *rest = tail;
    c
}

fn write(c: u32, out: &mut Vec<u8>) {
    let low = |shift: u32| 0x80 | (c >> shift & 0x3f) as u8;
    match c {
        0..0x80 => out.push(c as u8),
        0x80..0x800 => out.extend([0xc0 | (c >> 6 & 0x1f) as u8, low(0)]),
        0x800..0x10000 => out.extend([0xe0 | (c >> 12 & 0x0f) as u8, low(6), low(0)]),
        _ => out.extend([0xf0 | (c >> 18 & 0x07) as u8, low(12), low(6), low(0)]),
    }
}

/// Marks that are characters of their own, following a letter.
fn is_mark(c: u32) -> bool {
    match c {
        768..800 => 0x0802_9fdf & 1 << (c - 768) != 0,
        800..818 => 0x0003_61f8 & 1 << (c - 800) != 0,
        _ => false,
    }
}

/// The place of the last entry that is not above `key`.
fn last<T>(list: &[T], above: impl Fn(&T) -> bool) -> Option<usize> {
    list.partition_point(|x| !above(x)).checked_sub(1)
}

/// Whether it belongs to words in FTS3 and FTS4.
fn is_old_letter(c: u32) -> bool {
    if c < 128 {
        return (c as u8).is_ascii_alphanumeric();
    }
    let i = last(&SEPARATORS, |&s| s >> 10 > c).unwrap_or(0);
    c >= 1 << 22 || c >= (SEPARATORS[i] >> 10) + (SEPARATORS[i] & 0x3ff)
}

fn category(c: u32) -> usize {
    if c >= 1 << 20 {
        return 0;
    }
    let block = (c >> 16) as usize;
    let (from, end, key) = (usize::from(BLOCKS[block]), usize::from(BLOCKS[block + 1]), c & 0xffff);
    let Some(i) = last(&RANGES[from..end], |&r| u32::from(r) > key).map(|i| i + from) else { return 0 };
    let within = key - u32::from(RANGES[i]);
    match (within < u32::from(CATEGORIES[i] >> 5), CATEGORIES[i] & 31) {
        (false, _) => 0,
        (_, 30) => {
            if within & 1 == 1 {
                5
            } else {
                9
            }
        }
        (_, n) => usize::from(n),
    }
}

/// The numbers of what `categories` has, such as `L*` or `Nd`.
fn category_numbers(name: &[u8]) -> Option<&'static [usize]> {
    const ALL: [(u8, &[u8], &[usize]); 7] = [
        (b'C', b"cfnso", &[1, 2, 3, 4, 31]),
        (b'L', b"lmotuC", &[5, 6, 7, 8, 9, 30]),
        (b'M', b"cen", &[10, 11, 12]),
        (b'N', b"dlo", &[13, 14, 15]),
        (b'P', b"cdefios", &[16, 17, 18, 19, 20, 21, 22]),
        (b'S', b"ckmo", &[23, 24, 25, 26]),
        (b'Z', b"lps", &[27, 28, 29]),
    ];
    let (_, kinds, numbers) = ALL.iter().find(|a| Some(&a.0) == name.first())?;
    match name.get(1)? {
        b'*' => Some(numbers),
        k => kinds.iter().position(|x| x == k).map(|i| &numbers[i..=i]),
    }
}

/// The lower-case letter, or 0 for a mark that is removed.
fn fold(c: u32, marks: Marks) -> u32 {
    match c {
        0..128 => u32::from((c as u8).to_ascii_lowercase()),
        128..0x10000 => {
            let rules = UPPER.as_chunks::<3>().0;
            let lower =
                last(rules, |r| u32::from(r[0]) > c).map(|i| rules[i].map(u32::from)).and_then(|[from, how, n]| {
                    let applies = c < from + n && how & 1 & (from ^ c) == 0;
                    applies.then(|| (c + u32::from(OFFSETS[(how >> 1) as usize])) & 0xffff)
                });
            let c = lower.unwrap_or(c);
            if marks == Marks::Kept { c } else { without_marks(c, marks == Marks::All) }
        }
        66560..66600 => c + 40,
        _ => c,
    }
}

fn without_marks(c: u32, all: bool) -> u32 {
    let i = last(&MARKED, |&m| u32::from(m) > c << 3 | 7).unwrap_or(0);
    let (from, base) = (u32::from(MARKED[i]), BASE[i]);
    if !all && base & 0x80 != 0 || c > (from >> 3) + (from & 7) { c } else { u32::from(base & 0x7f) }
}

fn is_vowel(c: u8, y: bool) -> bool {
    matches!(c, b'a' | b'e' | b'i' | b'o' | b'u') || y && c == b'y'
}

/// Where the first consonant after a vowel ends, or 0.
fn vowel_consonant(stem: &[u8], after_consonant: bool) -> usize {
    let (mut consonant, mut vowel) = (after_consonant, false);
    for (i, &c) in stem.iter().enumerate() {
        consonant = !is_vowel(c, consonant);
        if vowel && consonant {
            return i + 1;
        }
        vowel |= !consonant;
    }
    0
}

/// How often consonants follow vowels in there, up to 2.
fn measure(stem: &[u8]) -> usize {
    match vowel_consonant(stem, false) {
        0 => 0,
        n => 1 + usize::from(vowel_consonant(&stem[n..], true) > 0),
    }
}

fn has_vowel(stem: &[u8]) -> bool {
    stem.iter().enumerate().any(|(i, &c)| is_vowel(c, i > 0))
}

/// Consonant, vowel, consonant at the end, but not one of three.
fn short_end(stem: &[u8]) -> bool {
    if stem.last().is_none_or(|c| b"wxy".contains(c)) {
        return false;
    }
    let (mut consonant, mut mask) = (false, 0);
    for &c in stem {
        consonant = !is_vowel(c, consonant);
        mask = (mask << 1 | u8::from(consonant)) & 7;
    }
    mask == 5
}

type Rule = (&'static [u8], &'static [u8]);

const STEP_2: &[Rule] = &[
    (b"ational", b"ate"),
    (b"tional", b"tion"),
    (b"enci", b"ence"),
    (b"anci", b"ance"),
    (b"izer", b"ize"),
    (b"logi", b"log"),
    (b"bli", b"ble"),
    (b"alli", b"al"),
    (b"entli", b"ent"),
    (b"eli", b"e"),
    (b"ousli", b"ous"),
    (b"ization", b"ize"),
    (b"ation", b"ate"),
    (b"ator", b"ate"),
    (b"alism", b"al"),
    (b"iveness", b"ive"),
    (b"fulness", b"ful"),
    (b"ousness", b"ous"),
    (b"aliti", b"al"),
    (b"iviti", b"ive"),
    (b"biliti", b"ble"),
];
const STEP_3: &[Rule] = &[
    (b"ical", b"ic"),
    (b"ness", b""),
    (b"icate", b"ic"),
    (b"iciti", b"ic"),
    (b"ful", b""),
    (b"ative", b""),
    (b"alize", b"al"),
];
/// Without the end, but only after more than one consonant that follows a vowel.
const STEP_4: &[&[u8]] = &[
    b"al", b"ance", b"ence", b"er", b"ic", b"able", b"ible", b"ant", b"ement", b"ment", b"ent", b"ion", b"ou", b"ism",
    b"ate", b"iti", b"ous", b"ive", b"ize",
];

/// Whether something comes before this end.
fn ends(word: &[u8], end: &[u8]) -> bool {
    word.len() > end.len() && word.ends_with(end)
}

/// The stem of an English word, by the rules of M. F. Porter.
fn stem(word: &mut Vec<u8>) {
    if !(3..=MAX_STEM).contains(&word.len()) {
        return;
    }
    let cut = |word: &mut Vec<u8>, n: usize| word.truncate(word.len() - n);
    let n = word.len();
    if word[n - 1] == b's' {
        if word[n - 2] == b'e' {
            let two = n > 4 && word[n - 4..].starts_with(b"ss") || n > 3 && word[n - 3] == b'i';
            cut(word, if two { 2 } else { 1 });
        } else if word[n - 2] != b's' {
            cut(word, 1);
        }
    }
    let mut shorter = false;
    if ends(word, b"eed") {
        if measure(&word[..word.len() - 3]) > 0 {
            cut(word, 1);
        }
    } else if let Some(end) = [&b"ed"[..], b"ing"].iter().find(|e| ends(word, e))
        && has_vowel(&word[..word.len() - end.len()])
    {
        cut(word, end.len());
        shorter = true;
    }
    if shorter {
        let last = word[word.len() - 1];
        if [&b"at"[..], b"bl", b"iz"].iter().any(|e| ends(word, e)) {
            word.push(b'e');
        } else if !is_vowel(last, false) && !b"lsz".contains(&last) && word.len() > 1 && word[word.len() - 2] == last {
            cut(word, 1);
        } else if measure(word) == 1 && short_end(word) {
            word.push(b'e');
        }
    }
    if let Some((b'y', stem)) = word.split_last()
        && has_vowel(stem)
    {
        cut(word, 1);
        word.push(b'i');
    }
    for rules in [STEP_2, STEP_3] {
        if let Some((end, other)) = rules.iter().find(|r| ends(word, r.0))
            && measure(&word[..word.len() - end.len()]) > 0
        {
            cut(word, end.len());
            word.extend_from_slice(other);
        }
    }
    if let Some(end) = STEP_4.iter().find(|e| ends(word, e)) {
        let stem = &word[..word.len() - end.len()];
        if measure(stem) > 1 && (*end != b"ion" || stem.last().is_some_and(|c| b"st".contains(c))) {
            cut(word, end.len());
        }
    }
    if let Some((b'e', stem)) = word.split_last()
        && (measure(stem) > 1 || measure(stem) == 1 && !short_end(stem))
    {
        cut(word, 1);
    }
    if word.ends_with(b"ll") && measure(&word[..word.len() - 1]) > 1 {
        cut(word, 1);
    }
}

/// The same for FTS3 and FTS4, which stick to the rules more closely. They also shorten words that they have none for.
fn old_stem(word: &mut Vec<u8>) {
    let n = word.len();
    if !(3..=20).contains(&n) || !word.iter().all(u8::is_ascii_lowercase) {
        let keep = if word.iter().any(u8::is_ascii_digit) { 3 } else { 10 };
        if n > 2 * keep {
            word.drain(keep..n - keep);
        }
        return;
    }
    let cut = |word: &mut Vec<u8>, n: usize| word.truncate(word.len() - n);
    // For each letter, whether it is a consonant.
    let consonants = |stem: &[u8]| -> Vec<bool> {
        let next = |last: &mut bool, &c: &u8| {
            *last = !is_vowel(c, *last);
            Some(*last)
        };
        stem.iter().scan(false, next).collect()
    };
    let has_vowel = |stem: &[u8]| consonants(stem).contains(&false);
    if word.ends_with(b"sses") || word.ends_with(b"ies") {
        cut(word, 2);
    } else if word.ends_with(b"s") && !word.ends_with(b"ss") {
        cut(word, 1);
    }
    let mut shorter = false;
    if word.ends_with(b"eed") {
        if measure(&word[..word.len() - 3]) > 0 {
            cut(word, 1);
        }
    } else if let Some(end) = [&b"ing"[..], b"ed"].iter().find(|e| word.ends_with(e))
        && has_vowel(&word[..word.len() - end.len()])
    {
        cut(word, end.len());
        shorter = true;
    }
    if shorter {
        let last = word[word.len() - 1];
        if [&b"at"[..], b"bl", b"iz"].iter().any(|e| word.ends_with(e)) {
            word.push(b'e');
        } else if word.len() > 1
            && word[word.len() - 2] == last
            && consonants(word).ends_with(&[true])
            && !b"lsz".contains(&last)
        {
            cut(word, 1);
        } else if measure(word) == 1 && short_end(word) {
            word.push(b'e');
        }
    }
    if let Some((b'y', stem)) = word.split_last()
        && has_vowel(stem)
    {
        cut(word, 1);
        word.push(b'i');
    }
    for rules in [STEP_2, STEP_3] {
        if let Some((end, other)) = rules.iter().find(|r| word.ends_with(r.0))
            && measure(&word[..word.len() - end.len()]) > 0
        {
            cut(word, end.len());
            word.extend_from_slice(other);
        }
    }
    if let Some(end) = STEP_4.iter().find(|e| word.ends_with(e)) {
        let stem = &word[..word.len() - end.len()];
        if measure(stem) > 1 && (*end != b"ion" || stem.last().is_some_and(|c| b"st".contains(c))) {
            cut(word, end.len());
        }
    }
    if let Some((b'e', stem)) = word.split_last()
        && (measure(stem) > 1 || measure(stem) == 1 && !short_end(stem))
    {
        cut(word, 1);
    }
    if word.ends_with(b"ll") && measure(word) > 1 {
        cut(word, 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn arg(s: &[u8]) -> String {
        format!("'{}'", String::from_utf8_lossy(s).replace('\'', "''"))
    }

    /// The words that SQLite has found in each text, or `None` if it refuses the tokenizer.
    fn theirs(args: &[Vec<u8>], texts: &[Vec<u8>]) -> Option<Vec<Vec<Vec<u8>>>> {
        let c = Connection::open_in_memory().unwrap();
        let list: Vec<_> = args.iter().map(|a| arg(a)).collect();
        let sql =
            format!("CREATE VIRTUAL TABLE t USING fts5(x, content='', tokenize={})", arg(list.join(" ").as_bytes()));
        c.execute_batch(&sql).ok()?;
        c.execute_batch("CREATE VIRTUAL TABLE v USING fts5vocab(t, instance); BEGIN").unwrap();
        for (i, t) in texts.iter().enumerate() {
            c.execute("INSERT INTO t(rowid, x) VALUES (?, CAST(? AS TEXT))", (i as i64, t)).unwrap();
        }
        let mut out = vec![vec![]; texts.len()];
        let mut q = c.prepare("SELECT doc, offset, CAST(term AS BLOB) FROM v").unwrap();
        let mut rows = q.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            // An empty word is NULL here.
            let (doc, at, word): (u32, u32, Vec<u8>) =
                (r.get(0).unwrap(), r.get(1).unwrap(), r.get::<_, Option<_>>(2).unwrap().unwrap_or_default());
            out[doc as usize].push((at as usize, word));
        }
        for list in &mut out {
            list.sort_unstable();
            assert!(list.iter().enumerate().all(|(i, x)| i == x.0));
        }
        Some(out.into_iter().map(|l| l.into_iter().map(|x| x.1).collect()).collect())
    }

    fn compare(args: &[&[u8]], texts: &[Vec<u8>]) -> usize {
        let args: Vec<_> = args.iter().map(|a| a.to_vec()).collect();
        let show = || args.iter().map(|a| arg(a)).collect::<Vec<_>>().join(" ");
        let (ours, theirs) = (Words::new(&args), theirs(&args, texts));
        assert_eq!(ours.is_ok(), theirs.is_some(), "{}", show());
        let (Ok(ours), Some(theirs)) = (ours, theirs) else { return 0 };
        let (mut buf, mut n) = (vec![], 0);
        for (t, expected) in texts.iter().zip(theirs) {
            let mut found = vec![];
            ours.each(t, &mut buf, |w| found.push(w.to_vec()));
            assert_eq!(found, expected, "{}: {t:x?}", show());
            n += found.len();
        }
        n
    }

    const TOKENIZERS: &[&[&[u8]]] = &[
        &[],
        &[b"unicode61"],
        &[b"Unicode61", b"Remove_Diacritics", b"0"],
        &[b"unicode61", b"remove_diacritics", b"2"],
        &[b"unicode61", b"tokenchars", b"-_\xe2\x98\x85\xcc\x81", b"separators", b"xX7\xc3\xa9\xc3\x9f"],
        &[b"unicode61", b"separators", b"\xe2\x98\x85\xc3\xa9", b"tokenchars", b"\xe2\x98\x85\xc3\xa9"],
        &[b"unicode61", b"categories", b"L* M* S* Nd"],
        &[b"unicode61", b"categories", b"\tLu Pc  Zs Co", b"tokenchars", b"abcdef\xc3\xa9"],
        &[b"unicode61", b"categories", b"L*", b"categories", b"N* P*"],
        &[b"unicode61", b"categories", b""],
        &[b"ascii"],
        &[b"ASCII", b"tokenchars", b"-. \xc3\xa9", b"Separators", b"aeiou"],
        &[b"trigram"],
        &[b"trigram", b"case_sensitive", b"1"],
        &[b"trigram", b"remove_diacritics", b"1"],
        &[b"trigram", b"case_sensitive", b"0", b"remove_diacritics", b"0"],
        &[b"porter"],
        &[b"porter", b"ascii"],
        &[b"Porter", b"PORTER", b"unicode61", b"remove_diacritics", b"2"],
        &[b"porter", b"trigram"],
        // Refused.
        &[b"nothing"],
        &[b"porter", b"nothing"],
        &[b"unicode61", b"remove_diacritics"],
        &[b"unicode61", b"remove_diacritics", b"3"],
        &[b"unicode61", b"remove_diacritics", b"01"],
        &[b"unicode61", b"nothing", b"1"],
        &[b"unicode61", b"categories", b"L"],
        &[b"unicode61", b"categories", b"L* Nx"],
        &[b"unicode61", b"porter"],
        &[b"ascii", b"remove_diacritics", b"1"],
        &[b"trigram", b"tokenchars", b"a"],
        &[b"trigram", b"case_sensitive", b"1", b"remove_diacritics", b"1"],
        &[b"trigram", b"case_sensitive", b"2"],
    ];

    fn bits(seed: &mut u64) -> usize {
        *seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
        ((*seed ^ *seed >> 29).wrapping_mul(0xbf58_476d_1ce4_e5b9) >> 33) as usize
    }

    #[test]
    fn equal_to_sqlite() {
        let pieces: &[&[u8]] = &[
            b"a",
            b"B",
            b"x",
            b"Z",
            b"7",
            b"0",
            b" ",
            b" ",
            b"-",
            b"_",
            b".",
            b"'",
            b"\0",
            b"\x1a",
            b"ing",
            b"ational",
            b"\xc3\xa9",
            b"\xc3\x89",
            b"\xc3\x9f",
            b"\xe1\xba\x9e",
            b"\xcc\x81",
            b"\xcc\x88",
            b"\xcd\x9f",
            b"\xe2\x98\x85",
            b"\xe1\xbb\x86",
            b"\xc7\x96",
            b"\xf0\x90\x90\x80",
            b"\xf0\x9f\x98\x80",
            b"\xef\xbc\xa1",
            b"\xee\x80\x80",
            b"\xf4\x8f\xbf\xbf",
            b"\xf3\xb0\x80\x80",
            b"\xe4\xb8\xad",
            b"\xc7\x85",
            b"\xe2\x80\x83",
            // Not UTF-8.
            b"\x80",
            b"\xbf\xbf",
            b"\xc3",
            b"\xe2\x98",
            b"\xc0\x80",
            b"\xc1\x81",
            b"\xed\xa0\x80",
            b"\xef\xbf\xbf",
            b"\xf5\x80\x80\x80",
            b"\xff",
            b"\xfe\x81",
            b"\xfd\xbf\xbf\xbf\xbf\xbf",
            b"\xe3\x81\x82\x82\x82\x82\x82",
            b"\xc3\xa9\xa9",
        ];
        let mut seed = 7;
        let texts: Vec<Vec<u8>> = (0..3000)
            .map(|i| {
                (0..bits(&mut seed) % (i / 50 + 3))
                    .flat_map(|_| pieces[bits(&mut seed) % pieces.len()])
                    .copied()
                    .collect()
            })
            .collect();
        use rayon::prelude::*;
        // Text with a NUL ends there, before a tokenizer sees it.
        let whole: Vec<_> = texts.iter().filter(|t| !t.contains(&0)).cloned().collect();
        let words: Vec<_> = OLD_TOKENIZERS.par_iter().map(|t| compare_old(t, &whole)).collect();
        assert!(words.iter().enumerate().all(|(i, n)| if i < 12 { *n > 2000 } else { *n == 0 }), "{words:?}");
        let words: Vec<_> = TOKENIZERS.par_iter().map(|t| compare(t, &texts)).collect();
        // Nothing is a letter if there are no categories.
        let some = |i| i < 20 && i != 9;
        assert!(words.iter().enumerate().all(|(i, n)| if some(i) { *n > 5000 } else { *n == 0 }), "{words:?}");
    }

    #[test]
    fn every_character() {
        let texts: Vec<Vec<u8>> = (1..0x110)
            .flat_map(|block| {
                (0..16u32).map(move |part| {
                    let all = (0..0x100u32).filter_map(move |i| char::from_u32(block * 0x1000 + part * 0x100 + i));
                    all.filter(|c| u32::from(*c) >= 128).flat_map(|c| format!("{c} A{c}b ").into_bytes()).collect()
                })
            })
            .chain([(128..0x1000)
                .filter_map(char::from_u32)
                .flat_map(|c| format!("{c} A{c}b ").into_bytes())
                .collect()])
            .collect();
        use rayon::prelude::*;
        let words: Vec<_> = [&TOKENIZERS[2], &TOKENIZERS[1], &TOKENIZERS[3], &TOKENIZERS[6], &TOKENIZERS[14]]
            .into_par_iter()
            .map(|t| compare(t, &texts))
            .collect();
        assert!(words.iter().all(|n| *n > 1_100_000), "{words:?}");
        let words: Vec<_> = OLD_TOKENIZERS[4..9].par_iter().map(|t| compare_old(t, &texts)).collect();
        assert!(words.iter().all(|n| *n > 1_100_000), "{words:?}");
    }

    /// The words that the tokenizer of FTS3 finds.
    fn theirs_old(args: &[&[u8]], texts: &[Vec<u8>]) -> Option<Vec<Vec<Vec<u8>>>> {
        let c = Connection::open_in_memory().unwrap();
        let list: Vec<_> = args.iter().map(|a| arg(a)).collect();
        c.execute_batch(&format!("CREATE VIRTUAL TABLE t USING fts3tokenize({})", list.join(", "))).ok()?;
        let mut q = c.prepare("SELECT CAST(token AS BLOB), position FROM t WHERE input = CAST(? AS TEXT)").unwrap();
        let read = |t: &Vec<u8>| {
            let words = q.query_map([t], |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, u32>(1)? as usize))).unwrap();
            let check = |(i, w): (usize, rusqlite::Result<(Vec<u8>, usize)>)| {
                let (word, at) = w.unwrap();
                assert_eq!(i, at);
                word
            };
            words.enumerate().map(check).collect()
        };
        Some(texts.iter().map(read).collect())
    }

    fn compare_old(args: &[&[u8]], texts: &[Vec<u8>]) -> usize {
        let show = || args.iter().map(|a| arg(a)).collect::<Vec<_>>().join(" ");
        let (ours, theirs) =
            (Words::old(&args.iter().map(|a| a.to_vec()).collect::<Vec<_>>()), theirs_old(args, texts));
        assert_eq!(ours.is_ok(), theirs.is_some(), "{}", show());
        let (Ok(ours), Some(theirs)) = (ours, theirs) else { return 0 };
        let (mut buf, mut n) = (vec![], 0);
        for (t, expected) in texts.iter().zip(theirs) {
            let mut found = vec![];
            ours.each(t, &mut buf, |w| found.push(w.to_vec()));
            assert_eq!(found, expected, "{}: {:?}", show(), String::from_utf8_lossy(t));
            n += found.len();
        }
        n
    }

    const OLD_TOKENIZERS: &[&[&[u8]]] = &[
        &[b"simple"],
        &[b"simple", b"meaningless"],
        &[b"simple", b"", b"xyz .7"],
        &[b"simple", b"a", b"", b"b"],
        &[b"porter"],
        &[b"porter", b"meaningless"],
        &[b"unicode61"],
        &[b"unicode61", b"remove_diacritics=0"],
        &[b"unicode61", b"remove_diacritics=2"],
        &[b"unicode61", b"remove_diacritics=2", b"remove_diacritics=1"],
        &[b"unicode61", b"tokenchars=-_\xe2\x98\x85\xcc\x81", b"separators=xX7\xc3\xa9\xc3\x9f"],
        &[b"unicode61", b"separators=\xe2\x98\x85\xc3\xa9-a", b"tokenchars=\xe2\x98\x85\xc3\xa9-a--"],
        // Refused.
        &[b"Simple"],
        &[b"nothing"],
        &[b"simple", b"a", b"b\xc3\xa9"],
        &[b"unicode61", b"remove_diacritics=3"],
        &[b"unicode61", b"remove_diacritics=01"],
        &[b"unicode61", b"remove_diacritics"],
        &[b"unicode61", b"Tokenchars=a"],
        &[b"unicode61", b"categories=L*"],
        &[b"unicode61", b""],
    ];

    #[test]
    fn stems() {
        let ends: Vec<&[u8]> =
            STEP_2.iter().chain(STEP_3).flat_map(|r| [r.0, r.1]).chain(STEP_4.iter().copied()).collect();
        let more: &[&[u8]] = &[
            b"s", b"es", b"sses", b"ies", b"ss", b"ed", b"eed", b"ing", b"at", b"bl", b"iz", b"y", b"e", b"ll", b"tt",
            b"zz",
        ];
        let mut seed = 3;
        let mut texts = vec![];
        for _ in 0..400 {
            let mut t = vec![];
            for _ in 0..100 {
                let letters = [&b"bcdlstwxyz"[..], b"aeiouy"];
                let start = bits(&mut seed);
                t.extend((0..start % 6).map(|i| {
                    letters[(i + start / 8) % 2][bits(&mut seed) % 6 + (i + start / 8 + 1) % 2 * (bits(&mut seed) % 5)]
                }));
                for _ in 0..bits(&mut seed) % 3 {
                    let i = bits(&mut seed) % (ends.len() + 2 * more.len());
                    t.extend_from_slice(ends.get(i).unwrap_or_else(|| &more[(i - ends.len()) % more.len()]));
                }
                t.push(b' ');
            }
            texts.push(t);
        }
        // Longer words are left alone.
        texts.extend((55..70).map(|n| [&vec![b'a'; n][..], b"tional"].concat()));
        assert!(compare(&[b"porter", b"ascii"], &texts) > 30_000);
        texts.push((b'a'..=b'z').flat_map(|a| (b'a'..=b'z').flat_map(move |b| [a, b, b, b' ', b, a, b' '])).collect());
        texts.push((10..30).flat_map(|n| [&vec![b'a'; n][..], b"b ", &vec![b'c'; n], b"7 "].concat()).collect());
        assert!(compare_old(&[b"porter"], &texts) > 30_000);
    }
}
