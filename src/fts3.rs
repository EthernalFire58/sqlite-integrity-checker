//! The contents of FTS3 and FTS4 full-text indexes, with the same checks as SQLite's `PRAGMA integrity_check`, and more.
//!
//! The index is a number of segments, listed in `_segdir`. Each has all of its words in order, with the rows and places
//! where they occur, on leaves that are rows of `_segments`, or on its root alone. Above the leaves is a tree that leads to
//! them. A newer segment replaces what older ones have about the same word in the same row. All of this must be what
//! splitting the text into words gives. SQLite's check does not look at the trees, nor at the order of the words, but
//! searches rely on both.

use crate::btree::{Finder, Kind, Visit, Walk};
use crate::check::{Row, Sum};
use crate::expr::integer;
use crate::fts5::{self, Entries, Rows, sizes, text};
use crate::hash::Hash;
use crate::pager::Db;
use crate::report::Report;
use crate::schema::{Table, Virtual};
use crate::value::{Encoding, Val, schema_text};
use crate::words::{Refused, Words};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};

/// The number of levels of segments that each index has.
const LEVELS: i64 = 1024;
const MAX_HEIGHT: usize = 48;
const MAX_POSITION: u64 = 0x7fff_ffff;
const MAX_PREFIX: usize = 10_000_000;
/// How many leaves of the largest segment to check at once.
const PART: usize = 64;
/// How many leaves to read before looking whether one is missing.
const BATCH: i64 = 4096;
/// The row of `_stat` with the total numbers.
const TOTALS: i64 = 0;

/// The tables behind an index, by the ends of their names.
pub const PARTS: [&str; 5] = ["_segments", "_segdir", "_content", "_docsize", "_stat"];
const SEGMENTS: usize = 0;
const SEGDIR: usize = 1;
const CONTENT: usize = 2;
const DOCSIZE: usize = 3;
const STAT: usize = 4;

#[derive(Clone, PartialEq, Debug)]
pub enum Content {
    /// In `_content`.
    Own,
    /// Nowhere.
    None,
    /// In this other table. Unlike with FTS5, SQLite's check compares it with the index.
    Table(String),
}

pub struct Shape {
    /// The names, which are taken from the other table if there are none.
    columns: Vec<String>,
    /// The names of columns that are not in the index.
    not_indexed: Vec<String>,
    /// The lengths in bytes of the prefixes that have an index of their own.
    prefixes: Vec<usize>,
    pub content: Content,
    descending: bool,
    /// The column with the number of the language. In `_content`, its name is another one.
    language: Option<String>,
    /// Whether the numbers of words are in `_docsize`.
    sizes: bool,
    /// Whether the total numbers are in `_stat`.
    totals: bool,
    /// The function that makes text out of what is in `_content`.
    pub uncompress: Option<String>,
    pub words: Result<Words, Refused>,
}

fn is_id(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'$' || c == b'_' || !c.is_ascii()
}

/// The next word or string, with its quotes, and what follows.
fn token(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let start = s.iter().position(|&c| is_id(c) || b"'\"`[".contains(&c))?;
    let s = &s[start..];
    let end = match s[0] {
        b'[' => s.iter().position(|&c| c == b']').map_or(s.len(), |i| i + 1),
        q @ (b'\'' | b'"' | b'`') => {
            let mut i = 1;
            loop {
                match (s.get(i), s.get(i + 1)) {
                    (None, _) => break i,
                    (Some(&a), Some(&b)) if a == q && b == q => i += 2,
                    (Some(&a), _) if a == q => break i + 1,
                    _ => i += 1,
                }
            }
        }
        _ => s.iter().take_while(|c| is_id(**c)).count(),
    };
    Some((&s[..end], &s[end..]))
}

/// Without its quotes, and whatever follows them.
pub fn unquote(s: &[u8]) -> Vec<u8> {
    let close = match s.first() {
        Some(b'[') => b']',
        Some(&q @ (b'\'' | b'"' | b'`')) => q,
        _ => return s.to_vec(),
    };
    let mut out = vec![];
    let mut rest = s[1..].iter().copied().peekable();
    while let Some(c) = rest.next() {
        if c == close && rest.next_if_eq(&close).is_none() {
            break;
        }
        out.push(c);
    }
    out
}

/// The words of what follows `tokenize=`.
fn tokenizer(mut s: &[u8]) -> Vec<Vec<u8>> {
    let mut out = vec![];
    while let Some((t, rest)) = token(s) {
        out.push(unquote(t));
        // SQLite puts the end of the word in the place of the character after it.
        s = rest.get(1..).unwrap_or_default();
    }
    out
}

fn prefixes(s: &[u8]) -> Option<Vec<usize>> {
    let mut out = vec![];
    if s.is_empty() {
        return Some(out);
    }
    let mut at = 0;
    for _ in 0..=s.iter().filter(|c| **c == b',').count() {
        let digits = s.get(at..).unwrap_or_default().iter().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return None;
        }
        let n = std::str::from_utf8(&s[at..at + digits]).ok()?.parse::<usize>().ok();
        // SQLite does not get past a number that does not fit.
        let Some(n) = n.filter(|n| *n <= MAX_POSITION as usize) else { break };
        out.extend(Some(n).filter(|n| (1..=MAX_PREFIX).contains(n)));
        // Whatever separates them.
        at += digits + 1;
    }
    Some(out)
}

pub fn is_fts(v: &Virtual) -> bool {
    matches!(v.module.as_str(), "fts3" | "fts4")
}

/// `None` if SQLite refuses the parameters, or could.
pub fn shape(v: &Virtual) -> Option<Shape> {
    let four = v.module == "fts4";
    let mut s = Shape {
        columns: vec![],
        not_indexed: vec![],
        prefixes: vec![],
        content: Content::Own,
        descending: false,
        language: None,
        sizes: four,
        totals: four,
        uncompress: None,
        words: Ok(Words::old(&[b"simple".to_vec()]).ok()?),
    };
    let (mut tokenized, mut compress, mut prefix) = (false, false, vec![]);
    for arg in &v.args {
        let arg = Encoding::Utf8.encode_schema(arg)?;
        let starts = arg.get(..8).is_some_and(|a| a.eq_ignore_ascii_case(b"tokenize"));
        if !tokenized && starts && arg.get(8).is_some_and(|c| !is_id(*c)) {
            s.words = Words::old(&tokenizer(&arg[9..]));
            tokenized = true;
            continue;
        }
        let Some(eq) = arg.iter().position(|c| *c == b'=').filter(|_| four) else {
            s.columns.push(schema_text(&unquote(token(&arg).map_or(&[][..], |t| t.0))));
            continue;
        };
        let value = unquote(&arg[eq + 1..]);
        let name = || schema_text(&value);
        match &arg[..eq].to_ascii_lowercase()[..] {
            b"matchinfo" if value.eq_ignore_ascii_case(b"fts3") => s.sizes = false,
            b"prefix" => prefix = value,
            b"compress" => compress = true,
            b"uncompress" => s.uncompress = Some(name()),
            b"order" => match &value.to_ascii_lowercase()[..] {
                b"asc" => s.descending = false,
                b"desc" => s.descending = true,
                _ => return None,
            },
            b"content" => s.content = if value.is_empty() { Content::None } else { Content::Table(name()) },
            b"languageid" => s.language = Some(name()),
            b"notindexed" => s.not_indexed.push(name()),
            _ => return None,
        }
    }
    // Only the last one counts.
    s.prefixes = prefixes(&prefix)?;
    if s.content != Content::Own {
        s.uncompress = None;
    } else if compress != s.uncompress.is_some() {
        return None;
    }
    if s.columns.is_empty() {
        match s.content {
            Content::Own => s.columns.push("content".to_string()),
            // SQLite looks for a table without a name.
            Content::None => return None,
            Content::Table(_) => return Some(s),
        }
    }
    s.fits(&v.name).then_some(s)
}

impl Shape {
    /// Takes the columns of the other table, if the definition has none. Returns whether SQLite accepts that.
    pub fn complete(&mut self, name: &str, other: &Table) -> bool {
        if self.columns.is_empty() {
            self.columns = other.cols.iter().map(|c| c.name.clone()).collect();
            if let Some(l) = &self.language
                && let Some(i) = self.columns.iter().position(|c| c.eq_ignore_ascii_case(l))
            {
                self.columns.remove(i);
            }
        }
        !self.columns.is_empty() && self.fits(name)
    }

    pub fn has_columns(&self) -> bool {
        !self.columns.is_empty()
    }

    fn fits(&self, name: &str) -> bool {
        let mut seen = HashSet::new();
        // The table has three hidden columns.
        let hidden = [name, "docid", self.language.as_deref().unwrap_or("__langid")];
        let mut names = self.columns.iter().map(String::as_str).chain(hidden);
        names.all(|n| seen.insert(n.to_ascii_lowercase()))
            && self.not_indexed.iter().all(|n| self.columns.iter().any(|c| c.eq_ignore_ascii_case(n)))
    }

    fn is_indexed(&self, column: usize) -> bool {
        !self.not_indexed.iter().any(|n| self.columns[column].eq_ignore_ascii_case(n))
    }

    /// Whether there should be such a table.
    pub fn needs(&self, part: usize) -> bool {
        match part {
            CONTENT => self.content == Content::Own,
            DOCSIZE => self.sizes,
            STAT => self.totals,
            _ => true,
        }
    }

    /// Whether the table has the columns that belong there.
    pub fn suits(&self, part: usize, t: &Table) -> bool {
        let own = |s: &[&str]| s.iter().map(ToString::to_string).collect();
        let names: Vec<String> = match part {
            SEGMENTS => own(&["blockid", "block"]),
            SEGDIR => own(&["level", "idx", "start_block", "leaves_end_block", "end_block", "root"]),
            DOCSIZE => own(&["docid", "size"]),
            STAT => own(&["id", "value"]),
            _ => {
                let texts = self.columns.iter().enumerate().map(|(i, n)| format!("c{i}{n}"));
                let language = self.language.iter().map(|_| "langid".to_string());
                ["docid".to_string()].into_iter().chain(texts).chain(language).collect()
            }
        };
        let key: &[Option<usize>] = if part == SEGDIR { &[Some(0), Some(1)] } else { &[Some(0)] };
        !t.without_rowid
            && t.rowid_alias == (part != SEGDIR).then_some(0)
            && t.constraints.iter().filter(|c| c.primary).all(|c| c.key.iter().map(|k| k.col()).eq(key.iter().copied()))
            && t.cols.len() == names.len()
            && t.cols.iter().zip(&names).all(|(c, n)| c.name.eq_ignore_ascii_case(n))
            && t.cols.iter().enumerate().all(|(i, c)| c.stored == Some(i))
    }

    /// Which columns of the other table have the text, and which one has the language. `None` stands for the number of the
    /// row. `Err` has the name of a missing one.
    pub fn columns_of(&self, other: &Table) -> Result<Vec<Option<usize>>, String> {
        let find = |n: &String| match other.cols.iter().position(|c| c.name.eq_ignore_ascii_case(n)) {
            None if !["rowid", "oid", "_rowid_"].iter().any(|r| n.eq_ignore_ascii_case(r)) => Err(n.clone()),
            i => Ok(i),
        };
        self.columns.iter().chain(&self.language).map(find).collect()
    }
}

/// Bytes with zeros behind them, as SQLite reads them.
#[derive(Clone, Copy)]
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    /// A number with the lowest bits first, unlike elsewhere in SQLite.
    fn varint(self, at: &mut usize) -> u64 {
        let mut v = 0;
        for i in 0..10 {
            let b = self.0.get(*at).copied().unwrap_or(0);
            *at += 1;
            v |= u64::from(b & 0x7f) << (7 * i);
            if b < 0x80 {
                break;
            }
        }
        v
    }

    /// Longer numbers lose their higher bits.
    fn small(self, at: &mut usize) -> usize {
        let start = *at;
        let v = self.varint(at);
        *at = (*at).min(start + 5);
        (v & MAX_POSITION) as usize
    }
}

/// The words on a leaf, one after the other.
struct Leaf {
    data: Vec<u8>,
    at: usize,
    word: Vec<u8>,
    /// Where the list of rows is.
    list: (usize, usize),
}

impl Leaf {
    fn new(data: Vec<u8>) -> Leaf {
        Leaf { data, at: 0, word: vec![], list: (0, 0) }
    }

    /// Goes to the next word. `None` if the leaf is damaged there, and otherwise whether there is one.
    fn next(&mut self) -> Option<bool> {
        let first = self.at == 0;
        if !first && self.at == self.data.len() {
            return Some(false);
        }
        let p = Bytes(&self.data);
        // At the beginning, this is the height above the leaves. It is 0 there, and so is what the first word has in common
        // with the one before it.
        let keep = p.small(&mut self.at);
        let n = p.small(&mut self.at);
        let end = self.at + n;
        if n == 0 || end > self.data.len() || keep > self.word.len() {
            return None;
        }
        let new = &self.data[self.at..end];
        // The words are in order.
        if !first && new <= &self.word[keep..] {
            return None;
        }
        self.word.truncate(keep);
        self.word.extend_from_slice(new);
        self.at = end;
        let len = p.small(&mut self.at);
        self.list = (self.at, self.at + len);
        self.at += len;
        // The last row in the list ends with a zero.
        (len > 0 && self.at <= self.data.len() && self.data[self.at - 1] == 0).then_some(true)
    }
}

/// The rows in the list of a word.
struct Docs<'a> {
    list: &'a [u8],
    at: usize,
    descending: bool,
    row: Option<i64>,
    /// The places in this row.
    places: &'a [u8],
}

impl<'a> Docs<'a> {
    fn new(leaf: &'a Leaf, descending: bool) -> Docs<'a> {
        Docs { list: &leaf.data[leaf.list.0..leaf.list.1], at: 0, descending, row: None, places: &[] }
    }

    /// Goes to the next row. `None` if the list is damaged, and otherwise whether there is one.
    fn next(&mut self) -> Option<bool> {
        if let Some(before) = self.row {
            // SQLite skips zeros.
            self.at += self.list[self.at..].iter().take_while(|b| **b == 0).count();
            if self.at == self.list.len() {
                self.row = None;
                return Some(false);
            }
            let step = Bytes(self.list).varint(&mut self.at) as i64;
            let row = if self.descending { before.wrapping_sub(step) } else { before.wrapping_add(step) };
            if row == before || (row < before) != self.descending {
                return None;
            }
            self.row = Some(row);
        } else {
            self.row = Some(Bytes(self.list).varint(&mut self.at) as i64);
        }
        let start = self.at;
        let mut more = false;
        loop {
            let b = *self.list.get(self.at)?;
            self.at += 1;
            if b == 0 && !more {
                self.places = &self.list[start..self.at - 1];
                return Some(true);
            }
            more = b >= 0x80;
        }
    }

    /// Calls `f` with each place: the column in the upper 32 bits, the number of the word in the lower ones.
    fn places(&self, columns: usize, mut f: impl FnMut(i64)) -> Option<()> {
        let (p, mut at, mut column, mut pos, mut first) = (Bytes(self.places), 0, 0, 0, true);
        while at < self.places.len() {
            match p.varint(&mut at) {
                // In any other form than the one that ends the list.
                0 => return None,
                1 => {
                    let c = p.small(&mut at);
                    if c <= column || c >= columns || at >= self.places.len() {
                        return None;
                    }
                    (column, pos, first) = (c, 0, true);
                }
                n => {
                    pos += (n - 2).min(MAX_POSITION + 1);
                    if pos > MAX_POSITION || !first && n == 2 {
                        return None;
                    }
                    first = false;
                    f((column as i64) << 32 | pos as i64);
                }
            }
        }
        Some(())
    }
}

/// A row of `_segdir`.
struct Segment {
    level: i64,
    idx: i64,
    /// The leaves, or 0 if there is only the root.
    first: i64,
    last: i64,
    end: i64,
    root: Vec<u8>,
}

impl Segment {
    fn damaged<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("segment {} of level {}: {what}", self.idx, self.level))
    }
}

/// Reads rows of `_segments`.
struct Blocks<'a>(Finder<'a>);

impl Blocks<'_> {
    fn get(&mut self, s: &Segment, no: i64) -> Result<Vec<u8>, String> {
        let row = self.0.row(no, |rec| match rec.get(1) {
            Some(Val::Blob(b) | Val::Text(b)) => Some(b.to_vec()),
            _ => None,
        });
        match row.or_else(|e| s.damaged(&e))? {
            Some(Some(b)) => Ok(b),
            Some(None) => s.damaged(&format!("block {no} has a value of the wrong type")),
            None => s.damaged(&format!("block {no} is missing")),
        }
    }
}

struct Index<'a> {
    db: &'a Db,
    root: u32,
    descending: bool,
    columns: usize,
}

/// A segment and the first word of each of its leaves.
type Leaves<'a> = (&'a Segment, Vec<Vec<u8>>);

impl Index<'_> {
    fn blocks(&self) -> Blocks<'_> {
        Blocks(Finder::new(self.db, self.root))
    }

    /// Checks that all words are in order, and that a search finds each. Returns the first word of each leaf.
    fn segment(&self, s: &Segment) -> Result<Vec<Vec<u8>>, String> {
        // What the leaf has from its first word to its last one.
        let ends = |no: i64, data: Vec<u8>| {
            let mut l = Leaf::new(data);
            let bad = || match no {
                0 => s.damaged("its root is damaged"),
                _ => s.damaged(&format!("leaf {no} is damaged")),
            };
            // No leaf begins with a height.
            if l.data.first().is_none_or(|b| *b != 0) || l.next() != Some(true) {
                return bad();
            }
            let first = l.word.clone();
            loop {
                match l.next() {
                    Some(true) => {}
                    Some(false) => return Ok((first, l.word)),
                    None => return bad(),
                }
            }
        };
        if s.first == 0 {
            if s.last != 0 {
                return s.damaged("its numbers of leaves are wrong");
            }
            if s.root.is_empty() {
                return Ok(vec![]);
            }
            return Ok(vec![ends(0, s.root.clone())?.0]);
        }
        if s.last < s.first || s.end < s.last || s.first < 0 {
            return s.damaged("its numbers of leaves are wrong");
        }
        let mut all: Vec<(Vec<u8>, Vec<u8>)> = vec![];
        let mut from = s.first;
        while from <= s.last {
            let to = s.last.min(from.saturating_add(BATCH - 1));
            let read = |b: &mut Blocks, no| b.get(s, no).and_then(|data| ends(no, data));
            let part: Vec<_> =
                (0..to - from + 1).into_par_iter().map_init(|| self.blocks(), |b, i| read(b, from + i)).collect();
            for leaf in part {
                all.push(leaf?);
            }
            let Some(next) = to.checked_add(1) else { break };
            from = next;
        }
        if let Some(i) = all.windows(2).position(|w| w[1].0 <= w[0].1) {
            return s.damaged(&format!("the words are out of order before leaf {}", s.first + 1 + i as i64));
        }
        let mut tree = Tree { segment: s, blocks: self.blocks(), leaves: &all, next: 0 };
        tree.node(&s.root, None, None, usize::MAX)?;
        if tree.next < all.len() {
            return s.damaged(&format!("a search cannot find leaf {}", s.first + tree.next as i64));
        }
        Ok(all.into_iter().map(|l| l.0).collect())
    }
}

/// What leads a search to the right leaf.
struct Tree<'a> {
    segment: &'a Segment,
    blocks: Blocks<'a>,
    /// The first and the last word of each.
    leaves: &'a [(Vec<u8>, Vec<u8>)],
    /// How many of them have been found.
    next: usize,
}

impl Tree<'_> {
    /// Only words from `from` on, and before `to`, are looked for here.
    fn node(&mut self, data: &[u8], from: Option<&[u8]>, to: Option<&[u8]>, above: usize) -> Result<(), String> {
        let s = self.segment;
        let bad = || s.damaged("the tree above its leaves is damaged");
        let (p, mut at) = (Bytes(data), 0);
        let height = p.small(&mut at);
        let mut child = p.varint(&mut at) as i64;
        if height == 0 || height > MAX_HEIGHT || height >= above || at > data.len() {
            return bad();
        }
        let mut before: Option<Vec<u8>> = None;
        loop {
            // The word from which on the next child has them.
            let mut word = before.clone().unwrap_or_default();
            let more = at < data.len();
            if more {
                let keep = if before.is_some() { p.small(&mut at) } else { 0 };
                let n = p.small(&mut at);
                if keep > word.len() || n == 0 || at + n > data.len() {
                    return bad();
                }
                word.truncate(keep);
                word.extend_from_slice(&data[at..at + n]);
                at += n;
                if before.as_ref().is_some_and(|b| word <= *b) {
                    return bad();
                }
            }
            let low = before.as_deref().max(from);
            let high = if more { Some(to.map_or(&word[..], |t| t.min(&word[..]))) } else { to };
            if height > 1 {
                let below = self.blocks.get(s, child)?;
                self.node(&below, low, high, height)?;
            } else {
                let Some((first, last)) = self.leaves.get(self.next).filter(|_| child == s.first + self.next as i64)
                else {
                    return s.damaged(&format!("the tree above its leaves leads to block {child}"));
                };
                if low.is_some_and(|l| first[..] < *l) || high.is_some_and(|h| last[..] >= *h) {
                    return s.damaged(&format!("a search cannot find all words of leaf {child}"));
                }
                self.next += 1;
            }
            if !more {
                return Ok(());
            }
            before = Some(word);
            child = child.wrapping_add(1);
        }
    }
}

/// Reads all words of a segment whose order has been checked.
struct Reader<'a> {
    blocks: Blocks<'a>,
    segment: &'a Segment,
    no: i64,
    /// `None` at the end.
    leaf: Option<Leaf>,
}

impl<'a> Reader<'a> {
    /// Begins with the first word that is not before `from`.
    fn new(index: &'a Index, (segment, firsts): &'a Leaves<'a>, from: Option<&[u8]>) -> Result<Reader<'a>, String> {
        let skip = from.map_or(0, |w| firsts.partition_point(|f| f[..] <= *w).saturating_sub(1));
        let mut r = Reader { blocks: index.blocks(), segment, no: segment.first + skip as i64, leaf: None };
        r.load()?;
        r.advance()?;
        while from.is_some_and(|f| r.word().is_some_and(|w| w < f)) {
            r.advance()?;
        }
        Ok(r)
    }

    fn load(&mut self) -> Result<(), String> {
        self.leaf = match self.segment.first {
            0 => (self.no == 0 && !self.segment.root.is_empty()).then(|| Leaf::new(self.segment.root.clone())),
            _ if self.no > self.segment.last => None,
            _ => Some(Leaf::new(self.blocks.get(self.segment, self.no)?)),
        };
        Ok(())
    }

    fn advance(&mut self) -> Result<(), String> {
        while let Some(l) = &mut self.leaf {
            match l.next() {
                Some(true) => return Ok(()),
                Some(false) => {}
                None => return self.segment.damaged(&format!("leaf {} is damaged", self.no)),
            }
            self.no += 1;
            self.load()?;
        }
        Ok(())
    }

    fn word(&self) -> Option<&[u8]> {
        self.leaf.as_ref().map(|l| &l.word[..])
    }
}

/// Reads the words from `from` until `to` in all of these segments at once. The first ones win.
fn merge(
    index: &Index,
    segments: &[Leaves],
    start: &Hash,
    from: Option<&[u8]>,
    to: Option<&[u8]>,
    entries: &mut Entries,
) -> Result<(), String> {
    let mut readers = segments.iter().map(|s| Reader::new(index, s, from)).collect::<Result<Vec<_>, String>>()?;
    loop {
        let least = readers.iter().filter_map(Reader::word).min();
        let Some(word) = least.filter(|w| to.is_none_or(|t| *w < t)).map(<[u8]>::to_vec) else {
            return Ok(());
        };
        let mut hash = start.clone();
        hash.bytes(3, &word);
        let same: Vec<usize> = (0..readers.len()).filter(|&i| readers[i].word() == Some(&word)).collect();
        let bad = |i: usize| {
            let what = format!("the list of rows for the word '{}' is damaged", String::from_utf8_lossy(&word));
            segments[i].0.damaged::<()>(&what)
        };
        let mut lists: Vec<(usize, Docs)> = vec![];
        for &i in &same {
            let mut d = Docs::new(readers[i].leaf.as_ref().ok_or("")?, index.descending);
            if d.next() != Some(true) {
                return bad(i);
            }
            lists.push((i, d));
        }
        loop {
            let rows = lists.iter().filter_map(|l| l.1.row);
            let Some(row) = (if index.descending { rows.max() } else { rows.min() }) else { break };
            let mut first = true;
            for (i, d) in lists.iter_mut().filter(|l| l.1.row == Some(row)) {
                // No places at all mean that the row was deleted.
                let places = d.places(index.columns, |pos| {
                    if first {
                        entries.add(row, pos, &hash);
                    }
                });
                first = false;
                if places.is_none() || d.next().is_none() {
                    return bad(*i);
                }
            }
        }
        drop(lists);
        for i in same {
            readers[i].advance()?;
        }
    }
}

/// The part of the hash that depends on the language and the index: 0, or the number of the prefix.
fn index_hash(language: i64, index: i64) -> Hash {
    let mut h = Hash::new();
    h.int(0, language as u64);
    h.int(0, index as u64);
    h
}

/// Where the text of the rows is.
#[derive(Clone, Copy)]
pub enum Source<'a> {
    Own,
    Nowhere,
    /// Another table with this root page, and which of its columns.
    Table(&'a Table, u32, &'a [Option<usize>]),
    /// Not known here.
    Unknown,
}

#[derive(Default)]
struct Texts {
    entries: Entries,
    rows: u64,
    /// The numbers of words in each column.
    totals: Vec<u64>,
    sizes: Sum,
    /// Those of each row, if asked for.
    by_row: HashMap<i64, u64>,
    /// The first row whose text is not the same for each version of SQLite.
    unsure: Option<i64>,
    buf: Vec<u8>,
}

struct TextVisit<'a> {
    shape: &'a Shape,
    words: &'a Words,
    source: Source<'a>,
    enc: Encoding,
    by_row: bool,
}

impl TextVisit<'_> {
    /// `None` if it depends on the version of SQLite.
    fn read(&self, acc: &mut Texts, rowid: i64, rec: &[Val], numbers: &mut [u64]) -> Option<()> {
        let row = match self.source {
            Source::Table(t, _, columns) => Some((Row::new(t, rowid, rec, self.enc), columns)),
            _ => None,
        };
        let value = |i: usize| match &row {
            Some((row, columns)) => columns[i].map_or(Some(Val::Int(rowid)), |c| row.value(c).ok()),
            None => Some(rec.get(i + 1).map_or(Val::Null, Val::borrow)),
        };
        let language = match self.shape.language.as_ref().map(|_| value(numbers.len())) {
            None | Some(Some(Val::Null)) => 0,
            Some(v) => i64::from(integer(v?, self.enc).ok()? as i32),
        };
        let indexes: Vec<Hash> = (0..=self.shape.prefixes.len()).map(|i| index_hash(language, i as i64)).collect();
        for (i, number) in numbers.iter_mut().enumerate().filter(|(i, _)| self.shape.is_indexed(*i)) {
            let v = value(i)?;
            let text = text(&v, self.enc).ok()?;
            // SQLite takes this for the end.
            let text = text.split(|c| *c == 0).next().unwrap_or_default();
            let (entries, buf) = (&mut acc.entries, &mut acc.buf);
            self.words.each(text, buf, |word| {
                let pos = (i as i64) << 32 | *number as i64;
                let mut add = |index: usize, part: &[u8]| {
                    let mut h = indexes[index].clone();
                    h.bytes(3, part);
                    entries.add(rowid, pos, &h);
                };
                add(0, word);
                for (i, &n) in self.shape.prefixes.iter().enumerate().filter(|(_, n)| **n <= word.len()) {
                    add(i + 1, &word[..n]);
                }
                *number += 1;
            });
        }
        Some(())
    }
}

impl Visit for TextVisit<'_> {
    type Acc = Texts;
    fn start(&self) -> Texts {
        Texts { entries: Entries::new(self.by_row), totals: vec![0; self.shape.columns.len()], ..Texts::default() }
    }
    fn row(&self, acc: &mut Texts, rowid: i64, rec: &[Val]) {
        acc.rows += 1;
        let mut numbers = vec![0; self.shape.columns.len()];
        if self.read(acc, rowid, rec, &mut numbers).is_none() {
            acc.unsure = acc.unsure.or(Some(rowid));
        }
        acc.totals.iter_mut().zip(&numbers).for_each(|(a, n)| *a += n);
        let h = sizes(rowid, numbers.into_iter().map(|n| n as usize));
        acc.sizes.add(h);
        if self.by_row {
            acc.by_row.insert(rowid, h);
        }
    }
    fn merge(&self, into: &mut Texts, from: Texts) {
        into.entries.merge(from.entries);
        into.rows += from.rows;
        into.totals.iter_mut().zip(from.totals).for_each(|(a, b)| *a += b);
        into.sizes.merge(from.sizes);
        into.by_row.extend(from.by_row);
        into.unsure = into.unsure.or(from.unsure);
    }
}

/// So many numbers, or zeros if they are damaged, as SQLite reads them.
fn numbers(v: Option<&Val>, n: usize) -> Vec<u64> {
    let list = match v {
        Some(Val::Blob(b) | Val::Text(b)) => &b[..],
        _ => &[],
    };
    let mut at = if list.last().is_none_or(|b| *b >= 0x80) { list.len() } else { 0 };
    (0..n).map(|_| if at < list.len() { Bytes(list).varint(&mut at) & 0xffff_ffff } else { 0 }).collect()
}

/// The rows of `_docsize`.
struct SizeVisit<'a> {
    shape: &'a Shape,
    by_row: bool,
}

impl Visit for SizeVisit<'_> {
    type Acc = (Sum, HashMap<i64, u64>);
    fn start(&self) -> Self::Acc {
        Default::default()
    }
    fn row(&self, acc: &mut Self::Acc, rowid: i64, rec: &[Val]) {
        let n = numbers(rec.get(1), self.shape.columns.len());
        let h = sizes(rowid, n.into_iter().map(|n| n as usize));
        acc.0.add(h);
        if self.by_row {
            acc.1.insert(rowid, h);
        }
    }
    fn merge(&self, into: &mut Self::Acc, from: Self::Acc) {
        into.0.merge(from.0);
        into.1.extend(from.1);
    }
}

struct Check<'a> {
    db: &'a Db,
    report: &'a Report,
    name: &'a str,
    shape: &'a Shape,
    source: Source<'a>,
    roots: [Option<u32>; 5],
}

/// Checks an index whose tables, with these root pages, are sound b-trees.
pub fn check(db: &Db, report: &Report, name: &str, shape: &Shape, source: Source, roots: [Option<u32>; 5]) {
    let c = Check { db, report, name, shape, source, roots };
    if let Err(e) = c.run() {
        c.error(&e);
    }
}

impl Check<'_> {
    fn error(&self, what: &str) {
        self.report.error(|| format!("{}: {what}", self.name));
        let from = match &self.shape.content {
            Content::Own => format!("{}_content", self.name),
            Content::Table(t) => t.clone(),
            Content::None => return,
        };
        fts5::advise(self.report, self.name, &from);
    }

    fn walk<V: Visit>(&self, root: Option<u32>, visit: &V) -> V::Acc {
        let Some(root) = root else { return visit.start() };
        let quiet = Report::default();
        Walk { db: self.db, name: "", kind: Kind::Rowid, report: &quiet, visit, verify: false }.run(root).acc
    }

    fn texts(&self, words: &Words, by_row: bool) -> Texts {
        let root = match self.source {
            Source::Table(_, root, _) => Some(root),
            _ => self.roots[CONTENT],
        };
        let source = self.source;
        self.walk(root, &TextVisit { shape: self.shape, words, source, enc: self.db.encoding, by_row })
    }

    /// Newer segments come first.
    fn segments(&self) -> Result<Vec<Segment>, String> {
        let number = |v: Option<&Val>| match v {
            None | Some(Val::Null) => Some(0),
            Some(v) => integer(v.borrow(), self.db.encoding).ok(),
        };
        let mut out = vec![];
        for rec in self.walk(self.roots[SEGDIR], &Rows) {
            let (Some(&Val::Int(level)), Some(&Val::Int(idx))) = (rec.first(), rec.get(1)) else {
                return Err("the list of its segments is damaged".to_string());
            };
            let mut s = Segment { level, idx, first: 0, last: 0, end: 0, root: vec![] };
            // The last one can have another number behind it.
            let [Some(first), Some(last), Some(end)] = [2, 3, 4].map(|i| number(rec.get(i))) else {
                return s.damaged("its numbers of leaves are wrong");
            };
            (s.first, s.last, s.end) = (first, last, end);
            s.root = match rec.get(5) {
                None | Some(Val::Null) => vec![],
                Some(Val::Blob(b)) => b.to_vec(),
                // SQLite would convert UTF-16.
                Some(Val::Text(b)) if self.db.encoding == Encoding::Utf8 => b.to_vec(),
                Some(_) => return s.damaged("its root has a value of the wrong type"),
            };
            let language = level / LEVELS / (1 + self.shape.prefixes.len() as i64);
            if level < 0 || i32::try_from(language).is_err() {
                return s.damaged("there is no such level");
            }
            out.push(s);
        }
        out.sort_unstable_by_key(|s| (s.level, std::cmp::Reverse(s.idx)));
        Ok(out)
    }

    fn run(&self) -> Result<(), String> {
        let list = self.segments()?;
        let Some(root) = self.roots[SEGMENTS] else { return Ok(()) };
        let (descending, columns) = (self.shape.descending, self.shape.columns.len());
        let index = Index { db: self.db, root, descending, columns };
        let found: Vec<_> = list.par_iter().map(|s| index.segment(s)).collect();
        let mut ok = true;
        for e in found.iter().filter_map(|f| f.as_ref().err()) {
            self.error(e);
            ok = false;
        }
        // When a segment is merged into another one, all blocks from its first to its last one are deleted.
        let mut ranges: Vec<&Segment> = list.iter().filter(|s| s.first != 0).collect();
        ranges.sort_unstable_by_key(|s| s.first);
        for w in ranges.windows(2).filter(|w| w[1].first <= w[0].end) {
            let (a, b) = (w[0], w[1]);
            self.error(&format!(
                "segment {} of level {} and segment {} of level {} both have block {}",
                a.idx, a.level, b.idx, b.level, b.first
            ));
            ok = false;
        }
        if !ok {
            return Ok(());
        }
        let leaves: Vec<Leaves> = list.iter().zip(found.into_iter().flatten()).collect();
        let read = |by_row| self.entries(&index, &leaves, by_row);
        let words = match &self.shape.words {
            Ok(w) if matches!(self.source, Source::Own | Source::Table(..)) => w,
            // The reason has been given.
            _ => return read(false).map(|_| ()),
        };
        let size_root = self.roots[DOCSIZE];
        let size_visit = |by_row| SizeVisit { shape: self.shape, by_row };
        let (texts, (entries, stored)) = rayon::join(
            || self.texts(words, false),
            || rayon::join(|| read(false), || self.walk(size_root, &size_visit(false)).0),
        );
        let entries = entries?;
        if let Some(row) = texts.unsure {
            fts5::unsure(self.report, self.name, row);
            return Ok(());
        }
        let mut fine = true;
        if let Some(root) = self.roots[STAT] {
            let value =
                Finder::new(self.db, root).row(TOTALS, |rec| numbers(rec.get(1), columns + 1)).unwrap_or_default();
            let found = value.unwrap_or_else(|| vec![0; columns + 1]);
            if found[0] != texts.rows & 0xffff_ffff {
                self.error(&format!("it is for {} rows, but there are {} with text", found[0], texts.rows));
                fine = false;
            }
            if found[1..].iter().zip(&texts.totals).any(|(a, b)| *a != b & 0xffff_ffff) {
                self.error("the total numbers of words do not suit the text");
                fine = false;
            }
        }
        if entries.is_same(&texts.entries) && (size_root.is_none() || stored == texts.sizes) {
            return Ok(());
        }
        // Finds out which rows it is.
        let (texts, (entries, stored)) = rayon::join(
            || self.texts(words, true),
            || rayon::join(|| read(true), || self.walk(size_root, &size_visit(true)).1),
        );
        let stored = size_root.map(|_| stored);
        let wrong = fts5::wrong_rows(entries?, texts.entries, &texts.by_row, stored.as_ref());
        fts5::name_rows(&wrong, |e| self.error(e));
        if wrong.is_empty() && fine {
            self.error("the index does not suit the text");
        }
        Ok(())
    }

    /// Reads the whole index.
    fn entries(&self, index: &Index, segments: &[Leaves], by_row: bool) -> Result<Entries, String> {
        let mut groups: BTreeMap<i64, Vec<Leaves>> = BTreeMap::new();
        for (s, l) in segments {
            groups.entry(s.level / LEVELS).or_default().push((s, l.clone()));
        }
        let kinds = 1 + self.shape.prefixes.len() as i64;
        let read_group = |(&group, list): (&i64, &Vec<Leaves>)| {
            let start = index_hash(group / kinds, group % kinds);
            let longest = list.iter().map(|l| &l.1).max_by_key(|l| l.len());
            let mut limits = vec![None];
            limits.extend(longest.into_iter().flatten().skip(PART).step_by(PART).map(|w| Some(&w[..])));
            limits.push(None);
            let read = |w: &[Option<&[u8]>]| {
                let mut e = Entries::new(by_row);
                merge(index, list, &start, w[0], w[1], &mut e).map(|()| e)
            };
            limits.par_windows(2).map(read).collect::<Result<Vec<_>, _>>()
        };
        let mut all = Entries::new(by_row);
        for part in groups.par_iter().map(read_group).collect::<Result<Vec<_>, _>>()?.into_iter().flatten() {
            all.merge(part);
        }
        Ok(all)
    }
}
