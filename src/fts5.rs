//! The contents of FTS5 full-text indexes, with the same checks as SQLite's `PRAGMA integrity_check`.
//!
//! The index is a list of segments, each of them sorted by word and row. Their pages are the rows of `_data`, and
//! `_idx` has the first word of each page. A newer segment replaces what older ones have about the same word in the
//! same row. All of this must be what splitting the text in `_content` into words gives.

use crate::btree::{Finder, Kind, Order, Visit, Walk};
use crate::check::Sum;
use crate::expr::integer;
use crate::hash::Hash;
use crate::pager::Db;
use crate::report::Report;
use crate::schema::{Table, Virtual};
use crate::value::{Encoding, Val};
use crate::words::{Refused, Words};
use rayon::prelude::*;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet, hash_map};

const MAX_SEGMENTS: i64 = 2000;
const MAX_PAGE_NO: i64 = 0x7fff_ff00;
const MAX_PREFIXES: usize = 31;
const MAX_WORD: usize = 32768;
/// Levels of the list of pages that one word with very many rows has.
const MAX_LEVELS: i64 = 32;
/// The rows of `_data` that are not pages.
const AVERAGES: i64 = 1;
const STRUCTURE: i64 = 10;
/// How many pages of the largest segment to check at once.
const PART: usize = 64;
const WORDS: &str = "has first words";
/// Rows named in the errors.
const NAMED: usize = 100;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Content {
    /// In `_content`.
    Own,
    /// In another table, or nowhere. SQLite's check then does not compare it with the index.
    Elsewhere,
}

/// What the index has about each word.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Detail {
    Full,
    Columns,
    None,
}

pub struct Shape {
    /// Whether each column is in the index.
    indexed: Vec<bool>,
    /// The lengths of the prefixes that have an index of their own.
    prefixes: Vec<usize>,
    content: Content,
    detail: Detail,
    /// Whether the numbers of words are in `_docsize`.
    sizes: bool,
    /// Whether deleted rows are kept in lists of their own.
    lists: bool,
    locale: bool,
    /// The column of `_content` that the definition names for the rowid, if it is another.
    other_rowid: Option<Vec<u8>>,
    /// Whether only the columns that are not in the index are in `_content`.
    keeps: bool,
    /// Whether SQLite needs the tokenizer even to open the table.
    early: bool,
    words: Result<Words, Refused>,
}

/// The tables behind an index, by the ends of their names.
pub const PARTS: [&str; 5] = ["_data", "_idx", "_config", "_docsize", "_content"];

fn is_bareword(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == 0x1a || !c.is_ascii()
}

/// Splits off a bare word, or a quoted one without its quotes.
fn gobble(s: &[u8]) -> Option<(Vec<u8>, bool, &[u8])> {
    let close = match s.first() {
        Some(b'[') => b']',
        Some(&q @ (b'"' | b'\'' | b'`')) => q,
        _ => {
            let n = s.iter().take_while(|c| is_bareword(**c)).count();
            return (n > 0).then(|| (s[..n].to_vec(), false, &s[n..]));
        }
    };
    let mut out = vec![];
    let mut i = 1;
    while let Some(&c) = s.get(i) {
        i += 1;
        if c == close {
            if s.get(i) != Some(&close) {
                break;
            }
            i += 1;
        }
        out.push(c);
    }
    Some((out, true, &s[i..]))
}

fn skip_spaces(s: &[u8]) -> &[u8] {
    &s[s.iter().take_while(|c| **c == b' ').count()..]
}

fn prefixes(mut s: &[u8], into: &mut Vec<usize>) -> Option<()> {
    let mut first = true;
    loop {
        s = skip_spaces(s);
        if !first && s.first() == Some(&b',') {
            s = skip_spaces(&s[1..]);
        } else if s.is_empty() {
            return Some(());
        }
        let mut n = 0;
        let mut digits = 0;
        while let Some(c) = s.first().filter(|c| c.is_ascii_digit() && n < 1000) {
            n = n * 10 + usize::from(c - b'0');
            digits += 1;
            s = &s[1..];
        }
        if digits == 0 || into.len() == MAX_PREFIXES || !(1..1000).contains(&n) {
            return None;
        }
        into.push(n);
        first = false;
    }
}

/// The words of `tokenize = '...'`.
fn tokenizer(mut s: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut out = vec![];
    while !s.is_empty() {
        s = skip_spaces(s);
        if s.first() == Some(&b'\'') {
            // The end of the string must be there.
            let mut end = 1;
            loop {
                match (s.get(end)?, s.get(end + 1)) {
                    (b'\'', Some(b'\'')) => end += 2,
                    (b'\'', _) => break,
                    _ => end += 1,
                }
            }
        } else if !s.first().is_some_and(|c| is_bareword(*c)) {
            return None;
        }
        let (word, _, rest) = gobble(s)?;
        out.push(word);
        s = skip_spaces(rest);
    }
    Some(out)
}

/// `None` if SQLite refuses the parameters, or could.
pub fn shape(v: &Virtual) -> Option<Shape> {
    let bytes = |s: &str| Encoding::Utf8.encode_schema(s);
    let lower = |b: &[u8]| b.to_ascii_lowercase();
    let mut names = HashSet::from([b"rank".to_vec()]);
    // The table has a hidden column with its own name.
    if !names.insert(lower(&bytes(&v.name)?)) {
        return None;
    }
    let mut s = Shape {
        indexed: vec![],
        prefixes: vec![],
        content: Content::Own,
        detail: Detail::Full,
        sizes: true,
        lists: false,
        locale: false,
        other_rowid: None,
        keeps: false,
        early: false,
        words: Err(Refused::BadOptions),
    };
    let flag = |v: &[u8]| match v {
        b"0" => Some(false),
        b"1" => Some(true),
        _ => None,
    };
    let (mut tokenize, mut contentless, mut keeps, mut rowid) = (None, false, false, None);
    for arg in &v.args {
        let arg = bytes(arg)?;
        let (first, quoted, rest) = gobble(&arg)?;
        let rest = skip_spaces(rest);
        let option = rest.first() == Some(&b'=');
        if option && quoted {
            return None;
        }
        let rest = skip_spaces(&rest[usize::from(option)..]);
        let second = match rest {
            [] => None,
            r => Some(gobble(r).filter(|g| g.2.is_empty())?.0),
        };
        let name = lower(&first);
        if !option {
            if name == b"rowid" || !names.insert(name) {
                return None;
            }
            if second.as_ref().is_some_and(|s| !s.eq_ignore_ascii_case(b"unindexed")) {
                return None;
            }
            s.indexed.push(second.is_none());
            continue;
        }
        let value = second.unwrap_or_default();
        let known: [&[u8]; 10] = [
            b"prefix",
            b"tokenize",
            b"content",
            b"contentless_delete",
            b"contentless_unindexed",
            b"content_rowid",
            b"columnsize",
            b"locale",
            b"detail",
            b"tokendata",
        ];
        match known.iter().position(|k| k.starts_with(&name))? {
            0 => prefixes(&value, &mut s.prefixes)?,
            1 if tokenize.is_some() => return None,
            1 => tokenize = Some(tokenizer(&value)?),
            2 if s.content != Content::Own => return None,
            2 => {
                s.content = Content::Elsewhere;
                contentless = value.is_empty();
            }
            3 => s.lists = flag(&value)?,
            4 => keeps = flag(&value)?,
            5 if rowid.is_some() => return None,
            5 => rowid = Some(lower(&value)),
            6 => s.sizes = flag(&value)?,
            7 => s.locale = flag(&value)?,
            8 => {
                let of = |k: &[u8]| k.starts_with(&lower(&value));
                s.detail = match (of(b"none"), of(b"full"), of(b"columns")) {
                    (true, false, false) => Detail::None,
                    (false, true, false) => Detail::Full,
                    (false, false, true) => Detail::Columns,
                    _ => return None,
                }
            }
            _ => _ = flag(&value)?,
        }
    }
    let fits = !s.indexed.is_empty() && (contentless || !s.lists && !keeps) && (s.sizes || !s.lists);
    s.other_rowid =
        rowid.filter(|r| s.content == Content::Own && !matches!(&r[..], b"rowid" | b"_rowid_" | b"oid" | b"id"));
    s.keeps = keeps && !s.indexed.iter().all(|i| *i);
    let tokenize = tokenize.unwrap_or_default();
    s.early = tokenize.first().is_some_and(|t| t.eq_ignore_ascii_case(b"trigram"));
    s.words = Words::new(&tokenize);
    fits.then_some(s)
}

impl Shape {
    /// Whether there should be such a table.
    pub fn needs(&self, part: usize) -> bool {
        match part {
            3 => self.sizes,
            4 => self.content == Content::Own || self.keeps,
            _ => true,
        }
    }

    /// Whether the table has the columns that belong there.
    pub fn suits(&self, part: usize, t: &Table) -> bool {
        let own = |s: &str| s.to_string();
        let names: Vec<String> = match part {
            0 => vec![own("id"), own("block")],
            1 => vec![own("segid"), own("term"), own("pgno")],
            2 => vec![own("k"), own("v")],
            3 => ["id", "sz"].into_iter().chain(self.lists.then_some("origin")).map(own).collect(),
            _ => {
                let texts =
                    (0..self.indexed.len()).filter(|&i| !self.keeps || !self.indexed[i]).map(|i| format!("c{i}"));
                let locales = (0..self.indexed.len()).filter(|&i| self.locale && !self.keeps && self.indexed[i]);
                [own("id")].into_iter().chain(texts).chain(locales.map(|i| format!("l{i}"))).collect()
            }
        };
        let without_rowid = matches!(part, 1 | 2);
        let key: &[Option<usize>] = if part == 1 { &[Some(0), Some(1)] } else { &[Some(0)] };
        t.without_rowid == without_rowid
            && (without_rowid || t.rowid_alias == Some(0))
            && t.constraints.iter().filter(|c| c.primary).all(|c| c.key.iter().map(|k| k.col()).eq(key.iter().copied()))
            && t.cols.len() == names.len()
            && t.cols.iter().zip(&names).all(|(c, n)| c.name.eq_ignore_ascii_case(n))
            && t.cols.iter().enumerate().all(|(i, c)| c.stored == Some(i))
    }
}

/// Bytes with zeros behind them, as SQLite reads them.
#[derive(Clone, Copy)]
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn at(self, i: usize) -> u8 {
        self.0.get(i).copied().unwrap_or(0)
    }

    fn u16(self, i: usize) -> usize {
        usize::from(u16::from_be_bytes([self.at(i), self.at(i + 1)]))
    }

    fn varint(self, at: &mut usize) -> u64 {
        let mut v = 0;
        for i in 0..9 {
            let b = self.at(*at);
            *at += 1;
            if i == 8 {
                return v << 8 | u64::from(b);
            }
            v = v << 7 | u64::from(b & 0x7f);
            if b < 0x80 {
                break;
            }
        }
        v
    }

    /// Longer numbers lose their higher bits.
    fn small(self, at: &mut usize) -> usize {
        match self.at(*at) {
            b @ 0..0x80 => {
                *at += 1;
                usize::from(b)
            }
            _ => (self.varint(at) & 0x7fff_ffff) as usize,
        }
    }
}

struct Segment {
    id: i64,
    first: i64,
    last: i64,
    /// Pages with rows that have been deleted.
    deleted: i64,
}

/// Newer segments come first.
fn segments(record: &[u8]) -> Result<Vec<Segment>, String> {
    let bad = |what: &str| Err(format!("the list of its segments is damaged: {what}"));
    let (p, mut at) = (Bytes(record), 4);
    let new = record.get(4..8) == Some(&[0xff, 0, 0, 1]);
    if new {
        at = 8;
    }
    let (levels, mut left) = (p.small(&mut at) as i64, p.small(&mut at) as i64);
    if levels > MAX_SEGMENTS || left > MAX_SEGMENTS {
        return bad("too many");
    }
    p.varint(&mut at);
    let mut all = vec![];
    let mut merged = 0;
    for level in 0..levels {
        if at >= record.len() {
            return bad("too short");
        }
        let before = merged;
        merged = p.small(&mut at);
        let n = p.small(&mut at);
        left -= n as i64;
        if n < merged || before > 0 && n == 0 || level == levels - 1 && merged > 0 {
            return bad("wrong numbers");
        }
        let start = all.len();
        for _ in 0..n {
            if at >= record.len() {
                return bad("too short");
            }
            let [id, first, last] = [0; 3].map(|_| p.small(&mut at) as i64);
            let mut deleted = 0;
            if new {
                p.varint(&mut at);
                p.varint(&mut at);
                deleted = p.small(&mut at) as i64;
                p.varint(&mut at);
                p.varint(&mut at);
            }
            if last < first || last > MAX_PAGE_NO {
                return bad("wrong page numbers");
            }
            all.push(Segment { id, first, last, deleted });
        }
        all[start..].reverse();
    }
    if left != 0 {
        return bad("wrong numbers");
    }
    Ok(all)
}

struct Leaf {
    data: Vec<u8>,
    /// Where the list of words begins, behind the content.
    end: usize,
}

impl Leaf {
    fn p(&self) -> Bytes<'_> {
        Bytes(&self.data)
    }
    fn has_words(&self) -> bool {
        self.end < self.data.len()
    }
    /// Where the first rowid is that does not follow a word, or 0.
    fn rowid(&self) -> usize {
        self.p().u16(0)
    }
    fn word(&self) -> usize {
        self.p().small(&mut { self.end })
    }
}

/// Reads rows of `_data`.
struct Pages<'a>(Finder<'a>);

impl Pages<'_> {
    fn get(&mut self, id: i64) -> Result<Vec<u8>, String> {
        let row = self.0.row(id, |rec| match rec.get(1) {
            Some(Val::Blob(b) | Val::Text(b)) => Some(b.to_vec()),
            _ => None,
        });
        match row? {
            Some(Some(b)) => Ok(b),
            Some(None) => Err(format!("row {id} of its table _data has a value of the wrong type")),
            None => Err(format!("row {id} is missing from its table _data")),
        }
    }

    fn leaf(&mut self, s: &Segment, no: i64) -> Result<Leaf, String> {
        let data = self.get((s.id << 37) + no)?;
        let end = if data.len() >= 4 { Bytes(&data).u16(2) } else { 0 };
        if end < 4 || end > data.len() { Err(damaged(s, no)) } else { Ok(Leaf { data, end }) }
    }
}

fn damaged(s: &Segment, no: i64) -> String {
    format!("page {no} of segment {} is damaged", s.id)
}

/// A row of `_idx`.
struct Entry {
    /// Not above the first word of the page, but above every word before it.
    key: Vec<u8>,
    page: i64,
    /// Whether the word on this page goes on for so many pages that there is a list of them.
    list: bool,
}

/// What a page of the index looks like from outside.
struct Ends {
    first: Vec<u8>,
    last: Vec<u8>,
    /// After the pages in the list of rowids.
    listed: Option<i64>,
}

struct Index<'a> {
    db: &'a Db,
    root: u32,
    /// Whether rows have been deleted by removing them from the pages.
    secure: bool,
    detail: Detail,
}

impl Index<'_> {
    fn pages(&self) -> Pages<'_> {
        Pages(Finder::new(self.db, self.root))
    }

    /// Pages in the middle of a word: none of them begins one, and from `bare` on there are no rowids either.
    fn between(&self, s: &Segment, from: i64, bare: i64, to: i64) -> Result<(), String> {
        let mut pages = self.pages();
        for no in from..=to {
            let l = pages.leaf(s, no)?;
            if l.has_words() {
                return Err(format!("page {no} of segment {} {WORDS}", s.id));
            }
            if no >= bare && l.rowid() != 0 {
                return Err(damaged(s, no));
            }
        }
        Ok(())
    }

    /// Compares an entry of `_idx` with its page.
    fn entry(&self, s: &Segment, e: &Entry) -> Result<Ends, String> {
        let bad = || damaged(s, e.page);
        let mut pages = self.pages();
        let l = pages.leaf(s, e.page)?;
        let p = l.p();
        let mut ends = Ends { first: vec![], last: vec![], listed: None };
        if l.has_words() {
            let (mut at, mut start) = (l.end, 0);
            let mut word: Vec<u8> = vec![];
            while at < l.data.len() {
                let first = start == 0;
                let step = p.small(&mut at);
                start += step;
                if start >= l.end {
                    return Err(bad());
                }
                let mut from = start;
                // SQLite takes every word at the same place as the first one for the first one.
                let keep = if start == step { 0 } else { p.small(&mut from) };
                let n = p.small(&mut from);
                if from + n > l.end || keep > word.len() {
                    return Err(bad());
                }
                let mut next = word[..keep].to_vec();
                next.extend_from_slice(&l.data[from..from + n]);
                if start != step && next <= word {
                    return Err(bad());
                }
                word = next;
                if first {
                    ends.first.clone_from(&word);
                    if l.rowid() >= start || word < e.key {
                        return Err(bad());
                    }
                }
            }
            ends.last = word;
        } else if !(self.secure && e.key.is_empty() && l.data.len() == 4) {
            // The first page stays when all of its words are removed.
            return Err(bad());
        }
        if e.list {
            ends.listed = Some(self.list(s, e.page, &mut pages)?);
        }
        Ok(ends)
    }

    /// Checks the list of the pages with the rowids of one word.
    fn list(&self, s: &Segment, page: i64, pages: &mut Pages) -> Result<i64, String> {
        struct Level {
            data: Vec<u8>,
            at: usize,
            page: i64,
            rowid: i64,
            end: bool,
        }
        impl Level {
            fn new(data: Vec<u8>) -> Level {
                let mut at = 1;
                let p = Bytes(&data);
                let (page, rowid) = (p.small(&mut at) as i64, p.varint(&mut at) as i64);
                Level { data, at, page, rowid, end: false }
            }
            fn next(&mut self) {
                match self.data.iter().skip(self.at).position(|&b| b != 0) {
                    None => self.end = true,
                    Some(zeros) => {
                        self.at += zeros;
                        self.page += zeros as i64 + 1;
                        self.rowid = self.rowid.wrapping_add(Bytes(&self.data).varint(&mut self.at) as i64);
                    }
                }
            }
        }
        fn advance(
            levels: &mut [Level],
            id: &impl Fn(usize, i64) -> i64,
            no: usize,
            pages: &mut Pages,
        ) -> Result<(), String> {
            levels[no].next();
            if levels[no].end && no + 1 < levels.len() {
                advance(levels, id, no + 1, pages)?;
                if !levels[no + 1].end {
                    levels[no] = Level::new(pages.get(id(no, levels[no + 1].page))?);
                }
            }
            Ok(())
        }
        let id = |level: usize, page: i64| (s.id << 37) + (1 << 36) + ((level as i64) << 31) + page;
        let mut levels: Vec<Level> = vec![];
        while levels.last().is_none_or(|l| Bytes(&l.data).at(0) & 1 == 1) {
            if levels.len() as i64 == MAX_LEVELS {
                return Err(damaged(s, page));
            }
            levels.push(Level::new(pages.get(id(levels.len(), page))?));
        }
        let (mut last, mut end) = (page, 0);
        while !levels[0].end {
            let (no, rowid) = (levels[0].page, levels[0].rowid);
            end = last + 1;
            while end < no {
                if pages.leaf(s, end)?.rowid() != 0 {
                    return Err(damaged(s, end));
                }
                end += 1;
            }
            last = no;
            let l = pages.leaf(s, no)?;
            let at = l.rowid();
            if at >= l.end {
                return Err(damaged(s, no));
            }
            if !self.secure || at > 0 {
                let found = l.p().varint(&mut { at }) as i64;
                if found < rowid || !self.secure && found != rowid {
                    return Err(damaged(s, no));
                }
            }
            advance(&mut levels, &id, 0, pages)?;
        }
        Ok(end)
    }

    /// Compares `_idx` with the pages of a segment.
    fn segment(&self, s: &Segment, entries: &[Entry]) -> Result<(), String> {
        if s.first == 0 {
            return Ok(());
        }
        if let Some(e) = entries.iter().find(|e| e.page > s.last) {
            return Err(format!("page {} of segment {} is behind its last one", e.page, s.id));
        }
        let ends = entries.par_iter().map(|e| self.entry(s, e)).collect::<Result<Vec<_>, _>>()?;
        (0..=entries.len()).into_par_iter().try_for_each(|i| {
            let before = i.checked_sub(1).map(|i| (&entries[i], &ends[i]));
            let from = before.map_or(s.first, |b| b.0.page + 1);
            let bare = before.and_then(|b| b.1.listed).map_or(i64::MAX, |l| l + 1);
            let Some(e) = entries.get(i) else {
                // Without any entry, SQLite looks on the first page.
                let from = if entries.is_empty() { from + 1 } else { from };
                // SQLite's check does not look at these. If there were words, it could not find them.
                return match self.between(s, from, i64::MAX, s.last) {
                    Err(e) if e.contains(WORDS) => Err(format!("{e}, but no entry in its table _idx")),
                    r => r,
                };
            };
            self.between(s, from, bare, e.page - 1)?;
            // SQLite's check overlooks this too, but then it looks for the last words on the wrong page.
            if before.is_some_and(|b| b.1.last >= e.key && !(b.1.last.is_empty() && e.key.is_empty())) {
                return Err(format!("the words of segment {} are out of order before page {}", s.id, e.page));
            }
            Ok(())
        })
    }
}

/// Reads all entries of a segment in order, as SQLite does.
struct Reader<'a> {
    pages: Pages<'a>,
    segment: &'a Segment,
    detail: Detail,
    leaf: Option<Leaf>,
    /// The page after that, if it has been read already.
    next: Option<Leaf>,
    no: i64,
    at: usize,
    /// How long the list of positions is.
    len: usize,
    rowid: i64,
    word: Vec<u8>,
    /// Where on the page the next word is, and the position in the list of these.
    end: usize,
    listed: usize,
}

/// All that decides what a reader does next.
type Place = (i64, usize, usize, usize, usize, i64, Vec<u8>);

impl<'a> Reader<'a> {
    fn place(&self) -> Option<Place> {
        let r = self;
        r.leaf.as_ref().map(|_| (r.no, r.at, r.len, r.end, r.listed, r.rowid, r.word.clone()))
    }

    /// Begins with the first word of a page, or of the segment.
    fn new(index: &'a Index, segment: &'a Segment, page: Option<i64>) -> Result<Reader<'a>, String> {
        let mut r = Reader {
            pages: index.pages(),
            segment,
            detail: index.detail,
            leaf: None,
            next: None,
            no: page.unwrap_or(segment.first) - 1,
            at: 0,
            len: 0,
            rowid: 0,
            word: vec![],
            end: 0,
            listed: 0,
        };
        if segment.first == 0 {
            return Ok(r);
        }
        loop {
            r.turn()?;
            match &r.leaf {
                Some(l) if page.is_some() && !l.has_words() || l.data.len() == 4 => {}
                // Nothing can be before the first word of a segment. SQLite would read the page from there anyway.
                Some(l) if page.is_none() && l.word() != 4 => return r.bad(),
                Some(l) => {
                    r.at = l.word();
                    r.load(0)?;
                    r.length();
                    return Ok(r);
                }
                None => return Ok(r),
            }
        }
    }

    fn bad<T>(&self) -> Result<T, String> {
        Err(damaged(self.segment, self.no))
    }

    /// Goes to the next page.
    fn turn(&mut self) -> Result<(), String> {
        self.no += 1;
        self.leaf = match self.next.take() {
            None if self.no <= self.segment.last => Some(self.pages.leaf(self.segment, self.no)?),
            l => l,
        };
        if let Some(l) = &self.leaf {
            self.listed = l.end;
            self.end = if l.has_words() { l.p().small(&mut self.listed) } else { l.data.len() + 1 };
        }
        Ok(())
    }

    /// Reads a word that has the first `keep` bytes of the one before it, and its first rowid.
    fn load(&mut self, keep: usize) -> Result<(), String> {
        let Some(l) = &self.leaf else { return Ok(()) };
        let n = l.p().small(&mut self.at);
        if self.at + n > l.end || keep > self.word.len() || n == 0 {
            return self.bad();
        }
        self.word.truncate(keep);
        self.word.extend_from_slice(&l.data[self.at..self.at + n]);
        self.at += n;
        if self.listed >= l.data.len() {
            self.end = l.data.len() + 1;
        } else {
            self.end += l.p().small(&mut self.listed);
        }
        while self.leaf.as_ref().is_some_and(|l| self.at >= l.end) {
            self.turn()?;
            self.at = 4;
        }
        match &self.leaf {
            Some(l) => self.rowid = l.p().varint(&mut self.at) as i64,
            None => return self.bad(),
        }
        Ok(())
    }

    fn length(&mut self) {
        let Some(l) = &self.leaf else { return };
        if self.detail != Detail::None {
            self.len = l.p().small(&mut self.at) / 2;
            return;
        }
        // A zero stands for a deleted row, and another one for a row that came after that.
        let end = self.end.min(l.end);
        let zero = |at| at < end && l.p().at(at) == 0;
        self.len = 1;
        if zero(self.at) {
            self.at += 1;
            if zero(self.at) {
                self.at += 1;
            } else {
                self.len = 0;
            }
        }
    }

    /// Goes to the next entry. Returns whether it has another word.
    fn advance(&mut self) -> Result<bool, String> {
        let mut another = false;
        let mut keep = 0;
        if self.detail == Detail::None {
            while self.leaf.as_ref().is_some_and(|l| self.at >= l.end) {
                self.turn()?;
                self.rowid = 0;
                self.at = 4;
            }
        } else {
            self.at += self.len;
        }
        let Some(l) = &self.leaf else { return Ok(false) };
        if self.at < l.end {
            if self.at < self.end {
                self.rowid = self.rowid.wrapping_add(l.p().varint(&mut self.at) as i64);
            } else {
                another = true;
                if self.at != l.word() {
                    keep = l.p().small(&mut self.at);
                }
            }
        } else {
            loop {
                self.turn()?;
                let Some(l) = &self.leaf else { return Ok(false) };
                let at = l.rowid();
                if at > 0 && at < l.end {
                    self.at = at;
                    self.rowid = l.p().varint(&mut self.at) as i64;
                    break;
                }
                if l.has_words() {
                    self.at = l.word();
                    self.end = self.at;
                    another = true;
                    if self.at >= l.end {
                        return self.bad();
                    }
                    if self.at > 0 {
                        break;
                    }
                } else if at > 0 {
                    return self.bad();
                }
            }
        }
        if another {
            self.load(keep)?;
        }
        self.length();
        Ok(another)
    }

    /// Calls `f` with each position: the column in the upper 32 bits, the number of the word in the lower ones.
    fn positions(&mut self, buf: &mut Vec<u8>, f: impl FnMut(i64)) -> Result<(), String> {
        let Some(l) = &self.leaf else { return Ok(()) };
        if self.at > l.end {
            return self.bad();
        }
        if self.at + self.len <= l.end {
            positions(&l.data[self.at..self.at + self.len], f);
            return Ok(());
        }
        buf.clear();
        buf.extend_from_slice(&l.data[self.at..l.end]);
        let mut no = self.no;
        while buf.len() < self.len {
            no += 1;
            let l = self.pages.leaf(self.segment, no)?;
            buf.extend_from_slice(&l.data[4..l.end.min(4 + self.len - buf.len())]);
            if no == self.no + 1 {
                self.next = Some(l);
            }
        }
        positions(buf, f);
        Ok(())
    }
}

fn positions(list: &[u8], mut f: impl FnMut(i64)) {
    const LOW: i64 = 0x7fff_ffff;
    let (p, mut at, mut pos) = (Bytes(list), 0, 0);
    // SQLite puts four zeros at the end, which make no difference unless the list is damaged.
    while at < list.len() + 4 && at != list.len() {
        match p.small(&mut at) as i64 {
            0 => {}
            1 => {
                let column = p.small(&mut at) as i64;
                let n = p.small(&mut at) as i64;
                if n < 2 {
                    return;
                }
                pos = (column << 32) + ((n - 2) & LOW);
            }
            n => pos = (pos & LOW << 32) + ((pos + n - 2) & LOW),
        }
        f(pos);
    }
}

/// Entries of the index. SQLite's own checksum for them is weak: it overlooks some differences, and others on ARM than on
/// a PC, as it depends on whether the compiler takes bytes for signed numbers.
#[derive(Default)]
pub struct Entries {
    all: Sum,
    /// For each row, if asked for.
    rows: Option<HashMap<i64, Sum>>,
}

impl Entries {
    pub fn new(by_row: bool) -> Entries {
        Entries { all: Sum::default(), rows: by_row.then(HashMap::new) }
    }

    pub fn add(&mut self, rowid: i64, pos: i64, word: &Hash) {
        let mut h = word.clone();
        h.int(1, rowid as u64);
        h.int(2, pos as u64);
        let h = h.finish();
        self.all.add(h);
        if let Some(rows) = &mut self.rows {
            rows.entry(rowid).or_default().add(h);
        }
    }

    pub fn is_same(&self, o: &Entries) -> bool {
        self.all == o.all
    }

    pub fn merge(&mut self, o: Entries) {
        self.all.merge(o.all);
        if let (Some(a), Some(b)) = (&mut self.rows, o.rows) {
            b.into_iter().for_each(|(k, h)| a.entry(k).or_default().merge(h));
        }
    }
}

/// The part of the hash that depends on the word. The index has a digit before each word: 0, or the number of the prefix.
fn word_hash(digit: u8, word: &[u8]) -> Hash {
    let mut h = Hash::new();
    h.int(0, u64::from(digit));
    h.bytes(3, word);
    h
}

/// Where the readers were at first, and at the end.
type Seams = [Vec<Option<Place>>; 2];

/// Reads the words from `from` until `to` in all of these segments at once. The first ones win.
fn merge(
    index: &Index,
    segments: &[(&Segment, &[Entry])],
    from: Option<&[u8]>,
    to: Option<&[u8]>,
    entries: &mut Entries,
) -> Result<Seams, String> {
    let mut readers = segments
        .iter()
        .map(|(s, e)| {
            // The last page that may have such words.
            let page = from.and_then(|w| e.partition_point(|e| e.key[..] <= *w).checked_sub(1)).filter(|&i| i > 0);
            let mut r = Reader::new(index, s, page.map(|i| e[i].page))?;
            while r.leaf.is_some() && from.is_some_and(|w| r.word[..] < *w) {
                r.advance()?;
            }
            Ok(r)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let places = |readers: &[Reader]| readers.iter().map(Reader::place).collect::<Vec<_>>();
    let start = places(&readers);
    let mut deleted: Vec<HashMap<i64, Vec<u8>>> = readers.iter().map(|_| HashMap::new()).collect();
    let mut buf = vec![];
    let mut same: Vec<usize> = vec![];
    loop {
        let left = readers.iter().filter(|r| r.leaf.is_some()).map(|r| &r.word);
        let Some(word) = left.min().filter(|w| to.is_none_or(|t| w[..] < *t)).cloned() else {
            return Ok([start, places(&readers)]);
        };
        same.clear();
        same.extend((0..readers.len()).filter(|&i| readers[i].leaf.is_some() && readers[i].word == word));
        let hash = word_hash(word[0], &word[1..]);
        while let Some(&first) = same.iter().min_by_key(|&&i| (readers[i].rowid, i)) {
            let r = &mut readers[first];
            let rowid = r.rowid;
            if !is_deleted(r, &mut deleted[first])? {
                if index.detail != Detail::None {
                    r.positions(&mut buf, |pos| entries.add(rowid, pos, &hash))?;
                } else if r.len > 0 {
                    entries.add(rowid, 0, &hash);
                }
            }
            let mut failed = None;
            same.retain(|&i| {
                let r = &mut readers[i];
                r.rowid != rowid
                    || match r.advance() {
                        Ok(another) => !another && r.leaf.is_some(),
                        Err(e) => {
                            failed.get_or_insert(e);
                            false
                        }
                    }
            });
            if let Some(e) = failed {
                return Err(e);
            }
        }
    }
}

/// Whether the row is in the list of deleted ones of this segment, which is a hash table.
fn is_deleted(r: &mut Reader, pages: &mut HashMap<i64, Vec<u8>>) -> Result<bool, String> {
    let s = r.segment;
    if s.deleted == 0 {
        return Ok(false);
    }
    let (rowid, n) = (r.rowid as u64, s.deleted as u64);
    let no = (rowid % n) as i64;
    let list = match pages.entry(no) {
        hash_map::Entry::Occupied(e) => e.into_mut(),
        hash_map::Entry::Vacant(e) => e.insert(r.pages.get(((s.id + (1 << 16)) << 37) + no)?),
    };
    let p = Bytes(list);
    if rowid == 0 {
        return Ok(p.at(1) != 0);
    }
    let size = if p.at(0) == 4 { 4 } else { 8 };
    let slots = if p.0.len() > 16 { (p.0.len() - 8) / size } else { 1 };
    let mut slot = (rowid / n % slots as u64) as usize;
    for _ in 0..=slots {
        let key = (0..size).fold(0, |k, i| k << 8 | u64::from(p.at(8 + slot * size + i)));
        if key == 0 || key == rowid {
            return Ok(key != 0);
        }
        slot = (slot + 1) % slots;
    }
    Ok(false)
}

fn bytes<'a>(v: &'a Val) -> Cow<'a, [u8]> {
    match v {
        Val::Null => Cow::Borrowed(&[]),
        Val::Int(i) => Cow::Owned(i.to_string().into()),
        Val::Real(r) => Cow::Owned(format!("{r:?}").into()),
        Val::Text(b) | Val::Blob(b) => Cow::Borrowed(b),
    }
}

/// The text of a value, in UTF-8. `Err` if that depends on the version of SQLite.
pub fn text<'a>(v: &'a Val, enc: Encoding) -> Result<Cow<'a, [u8]>, ()> {
    match v {
        Val::Real(r) => {
            let digits = format!("{r:e}").split('e').next().map_or(0, |m| m.bytes().filter(u8::is_ascii_digit).count());
            let same = digits <= 15 && (1e-4..1e15).contains(&r.abs()) || r.to_bits() == 0;
            if same { Ok(bytes(v)) } else { Err(()) }
        }
        Val::Text(b) | Val::Blob(b) if enc != Encoding::Utf8 && b.len() % 2 == 1 => Err(()),
        Val::Text(b) | Val::Blob(b) => Ok(enc.decode(b)),
        v => Ok(bytes(v)),
    }
}

#[derive(Default)]
struct Texts {
    entries: Entries,
    rows: u64,
    /// The numbers of words in each column.
    totals: Vec<i64>,
    sizes: Sum,
    /// Those of each row, if asked for.
    by_row: HashMap<i64, u64>,
    /// The first row whose text is not the same for each version of SQLite.
    unsure: Option<i64>,
    /// Whether there is any text.
    some: bool,
    buf: Vec<u8>,
}

struct TextVisit<'a> {
    shape: &'a Shape,
    words: Option<&'a Words>,
    enc: Encoding,
    by_row: bool,
}

pub fn sizes(rowid: i64, numbers: impl Iterator<Item = usize>) -> u64 {
    let mut h = Hash::new();
    h.int(1, rowid as u64);
    numbers.for_each(|n| h.int(2, n as u64));
    h.finish()
}

impl TextVisit<'_> {
    fn words(
        &self,
        rowid: i64,
        column: usize,
        text: &[u8],
        acc: &mut Texts,
        seen: &mut HashSet<(usize, Vec<u8>)>,
    ) -> usize {
        let (mut n, detail) = (0, self.shape.detail);
        let Some(words) = self.words else { return 0 };
        let entries = &mut acc.entries;
        words.each(text, &mut acc.buf, |word| {
            let word = &word[..word.len().min(MAX_WORD)];
            let pos = match detail {
                Detail::Full => ((column as i64) << 32) + n as i64,
                Detail::Columns => column as i64,
                Detail::None => 0,
            };
            n += 1;
            let mut add = |index: usize, part: &[u8]| {
                if detail == Detail::Full || seen.insert((index, part.to_vec())) {
                    entries.add(rowid, pos, &word_hash(b'0' + index as u8, part));
                }
            };
            add(0, word);
            for (i, &chars) in self.shape.prefixes.iter().enumerate() {
                let len = prefix(word, chars);
                if len > 0 {
                    add(i + 1, &word[..len]);
                }
            }
        });
        n
    }
}

/// How many bytes that many characters have, or 0 if there are not as many.
fn prefix(word: &[u8], chars: usize) -> usize {
    let mut n = 0;
    for i in 0..chars {
        let Some(&c) = word.get(n) else { return 0 };
        n += 1;
        if c >= 0xc0 {
            if n >= word.len() {
                return 0;
            }
            n += word[n..].iter().take_while(|&&c| c & 0xc0 == 0x80).count();
            if n >= word.len() && i + 1 < chars {
                return 0;
            }
        }
    }
    n
}

impl Visit for TextVisit<'_> {
    type Acc = Texts;
    fn start(&self) -> Texts {
        Texts { entries: Entries::new(self.by_row), totals: vec![0; self.shape.indexed.len()], ..Texts::default() }
    }
    fn row(&self, acc: &mut Texts, rowid: i64, rec: &[Val]) {
        acc.rows += 1;
        let mut numbers = vec![0; self.shape.indexed.len()];
        let mut seen = HashSet::new();
        for (i, number) in numbers.iter_mut().enumerate().filter(|(i, _)| self.shape.indexed[*i]) {
            let Some(v) = rec.get(i + 1).filter(|v| !v.is_null()) else { continue };
            acc.some = true;
            let Ok(text) = text(v, self.enc) else {
                acc.unsure = acc.unsure.or(Some(rowid));
                continue;
            };
            if self.shape.detail == Detail::Columns {
                seen.clear();
            }
            *number = self.words(rowid, i, &text, acc, &mut seen);
            acc.totals[i] += *number as i64;
        }
        let of_indexed = numbers.iter().zip(&self.shape.indexed).filter(|(_, x)| **x).map(|(n, _)| *n);
        let h = sizes(rowid, of_indexed);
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
        into.some |= from.some;
    }
    fn needs(&self, value: usize) -> bool {
        value.checked_sub(1).is_some_and(|i| self.shape.indexed.get(i) == Some(&true))
    }
}

/// The rows of `_docsize`.
struct SizeVisit<'a> {
    shape: &'a Shape,
    by_row: bool,
}

#[derive(Default)]
struct Sizes {
    sizes: Sum,
    by_row: HashMap<i64, u64>,
    odd: Option<i64>,
}

impl Visit for SizeVisit<'_> {
    type Acc = Sizes;
    fn start(&self) -> Sizes {
        Sizes::default()
    }
    fn row(&self, acc: &mut Sizes, rowid: i64, rec: &[Val]) {
        let list = rec.get(1).map(bytes).unwrap_or_default();
        let (p, mut at) = (Bytes(&list), 0);
        let mut numbers = vec![];
        for &indexed in &self.shape.indexed {
            if at >= list.len() {
                acc.odd = Some(rowid);
            }
            let n = p.small(&mut at);
            numbers.extend(indexed.then_some(n));
        }
        if at != list.len() {
            acc.odd = Some(rowid);
        }
        let h = sizes(rowid, numbers.into_iter());
        acc.sizes.add(h);
        if self.by_row {
            acc.by_row.insert(rowid, h);
        }
    }
    fn merge(&self, into: &mut Sizes, from: Sizes) {
        into.sizes.merge(from.sizes);
        into.by_row.extend(from.by_row);
        into.odd = into.odd.or(from.odd);
    }
}

/// All rows of a small table.
pub struct Rows;

impl Visit for Rows {
    type Acc = Vec<Vec<Val<'static>>>;
    fn start(&self) -> Self::Acc {
        vec![]
    }
    fn row(&self, acc: &mut Self::Acc, _: i64, rec: &[Val]) {
        acc.push(rec.iter().map(|v| v.borrow().into_owned()).collect());
    }
    fn merge(&self, into: &mut Self::Acc, mut from: Self::Acc) {
        into.append(&mut from);
    }
}

/// How to repair an index.
pub fn advise(report: &Report, name: &str, text: &str) {
    let n = name.replace('"', "\"\"");
    report.note(format!(
        "{name}: if the text in {text} is right, SQLite can build the index again: \
         INSERT INTO \"{n}\"(\"{n}\") VALUES('rebuild')"
    ));
}

pub fn unsure(report: &Report, name: &str, row: i64) {
    report.unverified(format!(
        "{name}: the text was not compared with the index, as row {row} has a value whose text depends on the \
         version of SQLite"
    ));
}

/// Finds out for which rows the entries, or the numbers of words, are not those of the text.
pub fn wrong_rows(
    of_index: Entries,
    of_text: Entries,
    by_row: &HashMap<i64, u64>,
    stored: Option<&HashMap<i64, u64>>,
) -> BTreeMap<i64, &'static str> {
    let (of_index, of_text) = (of_index.rows.unwrap_or_default(), of_text.rows.unwrap_or_default());
    let mut wrong = BTreeMap::new();
    for (row, h) in &of_text {
        if of_index.get(row) != Some(h) {
            wrong.insert(*row, "the index does not suit the text of row");
        }
    }
    for row in of_index.keys().filter(|r| !of_text.contains_key(r)) {
        let there = by_row.contains_key(row);
        let missing = "the index still has words of the missing row";
        wrong.insert(*row, if there { "the index does not suit the text of row" } else { missing });
    }
    if let Some(stored) = stored {
        for (row, h) in by_row {
            match stored.get(row) {
                Some(x) if x == h => {}
                Some(_) => _ = wrong.entry(*row).or_insert("the numbers of words do not suit the text of row"),
                None => _ = wrong.entry(*row).or_insert("there are no numbers of words for row"),
            }
        }
        for row in stored.keys().filter(|r| !by_row.contains_key(r)) {
            wrong.entry(*row).or_insert("there are numbers of words for the missing row");
        }
    }
    wrong
}

pub fn name_rows(wrong: &BTreeMap<i64, &str>, error: impl Fn(&str)) {
    for (row, what) in wrong.iter().take(NAMED) {
        error(&format!("{what} {row}"));
    }
    if wrong.len() > NAMED {
        error(&format!("the same goes for {} other rows", wrong.len() - NAMED));
    }
}

struct Check<'a> {
    db: &'a Db,
    report: &'a Report,
    name: &'a str,
    shape: &'a Shape,
    roots: [Option<u32>; 5],
}

/// Checks an index whose tables, with these root pages, are sound b-trees.
pub fn check(db: &Db, report: &Report, name: &str, shape: &Shape, roots: [Option<u32>; 5]) {
    let c = Check { db, report, name, shape, roots };
    if let Err(e) = c.run() {
        c.error(&e);
    }
}

impl Check<'_> {
    fn error(&self, what: &str) {
        self.report.error(|| format!("{}: {what}", self.name));
        if self.shape.content == Content::Own {
            advise(self.report, self.name, &format!("{}_content", self.name));
        }
    }

    fn walk<V: Visit>(&self, part: usize, visit: &V) -> V::Acc {
        let Some(root) = self.roots[part] else { return visit.start() };
        let order = Order::default();
        let kind = if matches!(part, 1 | 2) { Kind::Index(&order) } else { Kind::Rowid };
        let quiet = Report::default();
        Walk { db: self.db, name: "", kind, report: &quiet, visit, verify: false }.run(root).acc
    }

    /// The version of the format.
    fn version(&self) -> Option<i64> {
        let enc = self.db.encoding;
        let mut found = vec![];
        for row in self.walk(2, &Rows) {
            let [k, v] = &row[..] else { continue };
            let (Ok(key), blob) = (text(k, enc), matches!(k, Val::Blob(_))) else { continue };
            let key = key.split(|c| *c == 0).next().unwrap_or_default();
            if !k.is_null() && key.eq_ignore_ascii_case(b"version") {
                found.push(((blob, key.to_vec()), integer(v.borrow(), enc).ok()?));
            }
        }
        // SQLite reads all of them in order.
        found.into_iter().max().map_or(Some(0), |(_, v)| Some(i64::from(v as i32)))
    }

    /// The rows of `_idx` for each segment.
    fn idx(&self, segments: &[Segment]) -> Option<BTreeMap<i64, Vec<Entry>>> {
        let ids: HashSet<i64> = segments.iter().map(|s| s.id).collect();
        let mut out: BTreeMap<i64, Vec<(_, Entry)>> = BTreeMap::new();
        for row in self.walk(1, &Rows) {
            let [id, term, page] = &row[..] else { return None };
            let id = match id {
                Val::Int(i) => *i,
                Val::Real(r) if *r == r.trunc() => *r as i64,
                _ => continue,
            };
            if !ids.contains(&id) {
                continue;
            }
            let page = integer(page.borrow(), self.db.encoding).ok()?;
            let kind = match term {
                Val::Null => (0, 0),
                Val::Int(i) => (1, *i),
                Val::Real(r) => (1, *r as i64),
                Val::Text(_) => (2, 0),
                Val::Blob(_) => (3, 0),
            };
            let key = bytes(term).into_owned();
            let e = Entry { key: key.clone(), page: i64::from((page >> 1) as i32), list: page & 1 == 1 };
            out.entry(id).or_default().push(((kind, key), e));
        }
        Some(
            out.into_iter()
                .map(|(id, mut list)| {
                    list.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
                    (id, list.into_iter().map(|e| e.1).collect())
                })
                .collect(),
        )
    }

    fn run(&self) -> Result<(), String> {
        if matches!(self.shape.words, Err(Refused::BadOptions)) {
            // Nobody can use this table, but SQLite's check may not mind if there is no text to split.
            let msg = "this index was not checked completely, as SQLite refuses the options of its tokenizer";
            self.report.suspicious(format!("{}: {msg}", self.name));
            if self.shape.early {
                return Ok(());
            }
        }
        let version = self.version();
        let Some(version) = version else {
            self.report.not_understood(self.name);
            return Ok(());
        };
        if !matches!(version, 4 | 5) {
            return Err(format!("its version is {version}, but SQLite only knows 4 and 5"));
        }
        let Some(root) = self.roots[0] else { return Ok(()) };
        let index = Index { db: self.db, root, secure: version == 5, detail: self.shape.detail };
        let list = segments(&index.pages().get(STRUCTURE)?)?;
        let Some(mut idx) = self.idx(&list) else {
            self.report.not_understood(self.name);
            return Ok(());
        };
        for s in &list {
            // SQLite leaves pages out that a merge has finished with.
            idx.entry(s.id).or_default().retain(|e| e.page >= s.first);
        }
        let pairs: Vec<(&Segment, &[Entry])> = list.iter().map(|s| (s, &idx[&s.id][..])).collect();
        let found: Vec<String> = pairs.par_iter().filter_map(|(s, e)| index.segment(s, e).err()).collect();
        for e in &found {
            self.error(e);
        }
        if !found.is_empty() {
            return Ok(());
        }
        let own = self.shape.content == Content::Own;
        if let Some(name) = &self.shape.other_rowid {
            if matches!(name[..], [b'c' | b'l', b'0'..=b'9', ..]) {
                // This would be a column of the text, which makes no sense, but SQLite takes it.
                self.report.not_understood(self.name);
            } else {
                self.report.error(|| {
                    format!(
                        "{}: SQLite cannot read it, as its definition has content_rowid={}, which is not a column of \
                         {}_content",
                        self.name,
                        String::from_utf8_lossy(name),
                        self.name
                    )
                });
            }
            return Ok(());
        }
        let words = self.shape.words.as_ref().ok();
        let read = |by_row| self.entries(&index, &pairs, own, by_row);
        if !own {
            // SQLite reads this only when something changes, and then fails without it.
            index.pages().get(AVERAGES)?;
            // Lists of deleted rows that are missing are noticed only when they are needed.
            for s in list.iter().filter(|s| s.deleted > 0) {
                let mut pages = index.pages();
                (0..s.deleted).try_for_each(|no| pages.get(((s.id + (1 << 16)) << 37) + no).map(|_| ()))?;
            }
            return read(false).map(|_| ());
        }
        let visit = |by_row| TextVisit { shape: self.shape, words, enc: self.db.encoding, by_row };
        let (texts, (entries, sizes)) = rayon::join(
            || self.walk(4, &visit(false)),
            || rayon::join(|| read(false), || self.walk(3, &SizeVisit { shape: self.shape, by_row: false })),
        );
        let entries = entries?;
        if let Some(row) = sizes.odd {
            return Err(format!("the numbers of words of row {row} are damaged"));
        }
        let record = index.pages().get(AVERAGES)?;
        let (p, mut at) = (Bytes(&record), 0);
        let rows = if record.is_empty() { 0 } else { p.varint(&mut at) };
        let totals = self.shape.indexed.iter().map(|_| if at < record.len() { p.varint(&mut at) as i64 } else { 0 });
        let totals: Vec<i64> = totals.collect();
        let mut fine = rows == texts.rows && (!self.shape.sizes || rows == sizes.sizes.n);
        if !fine {
            self.error(&format!("it is for {rows} rows, but there are {} with text", texts.rows));
        }
        if texts.some
            && let Err(e) = &self.shape.words
        {
            if let Refused::Unknown(n) = e {
                let why = format!("SQLite does not have its tokenizer {n}");
                self.report.unverified(format!("{}: the text was not compared with the index, as {why}", self.name));
            }
            return Ok(());
        }
        if let Some(row) = texts.unsure {
            unsure(self.report, self.name, row);
            return Ok(());
        }
        if totals != texts.totals {
            self.error("the total numbers of words do not suit the text");
            fine = false;
        }
        let same_sizes = !self.shape.sizes || sizes.sizes == texts.sizes;
        if entries.is_same(&texts.entries) && same_sizes {
            return Ok(());
        }
        // Finds out which rows it is.
        let (texts, (entries, sizes)) = rayon::join(
            || self.walk(4, &visit(true)),
            || rayon::join(|| read(true), || self.walk(3, &SizeVisit { shape: self.shape, by_row: true })),
        );
        let stored = self.shape.sizes.then_some(&sizes.by_row);
        let wrong = wrong_rows(entries?, texts.entries, &texts.by_row, stored);
        name_rows(&wrong, |e| self.error(e));
        if wrong.is_empty() && fine {
            self.error("the index does not suit the text");
        }
        Ok(())
    }

    /// Reads the whole index.
    fn entries(
        &self,
        index: &Index,
        segments: &[(&Segment, &[Entry])],
        together: bool,
        by_row: bool,
    ) -> Result<Entries, String> {
        let groups: Vec<&[(&Segment, &[Entry])]> = if together { vec![segments] } else { segments.chunks(1).collect() };
        let read = |group: &[(&Segment, &[Entry])], from: Option<&[u8]>, to: Option<&[u8]>| {
            let mut e = Entries::new(by_row);
            merge(index, group, from, to, &mut e).map(|seams| (e, seams))
        };
        let read_group = |group: &&[(&Segment, &[Entry])]| {
            let longest = group.iter().map(|g| g.1).max_by_key(|e| e.len()).unwrap_or_default();
            let mut limits = vec![None];
            limits.extend(longest.iter().skip(PART).step_by(PART).map(|e| Some(&e.key[..])));
            limits.push(None);
            let parts: Vec<_> = limits.par_windows(2).map(|w| read(group, w[0], w[1])).collect();
            // SQLite reads everything in one go, and damage can lead it elsewhere. Each part has to end where the next begins.
            let ok = |p: &Result<_, String>| p.is_ok();
            let fits = parts.iter().all(ok) && {
                let seams: Vec<&Seams> = parts.iter().flatten().map(|p| &p.1).collect();
                seams.windows(2).all(|w| w[0][1] == w[1][0])
            };
            if !fits && parts.len() > 1 {
                return read(group, None, None).map(|r| r.0);
            }
            let mut all = Entries::new(by_row);
            for p in parts {
                all.merge(p?.0);
            }
            Ok(all)
        };
        groups.par_iter().map(read_group).try_reduce(
            || Entries::new(by_row),
            |mut a, b| {
                a.merge(b);
                Ok(a)
            },
        )
    }
}
