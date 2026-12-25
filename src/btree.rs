//! Parallel b-tree traversal with structural checks.

use crate::pager::{Db, PtrKind};
use crate::report::Report;
use crate::value::{Coll, Encoding, Val, be16, be32, compare, decode_record, payload_length, unneeded, varint};
use rayon::prelude::*;
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;

/// Same limit as SQLite.
const MAX_DEPTH: u32 = 20;
/// Bytes to read at once, and how many unwanted pages may be read along to save a request.
const BATCH: usize = 256 << 10;
const MAX_GAP: u32 = 4;

/// How the entries of an index b-tree are laid out and sorted.
#[derive(Debug, Default)]
pub struct Order {
    /// Collation and descending flag of each sorted field. Empty: order unknown.
    pub parts: Vec<(Coll, bool)>,
    /// The first `n` fields must be unique, unless one of them is NULL.
    pub unique: Option<usize>,
    /// Number of values each entry must have.
    pub fields: Option<usize>,
    /// Whether they may have more.
    pub more: bool,
    /// For tables: how many they may have, if all of them are sorted. With more, SQLite cannot copy an entry, so that
    /// `VACUUM` can fail. Its own check does not notice this.
    pub most: Option<usize>,
    /// For tables: from where SQLite takes the parts of the previous key before it compares them, and
    /// whether it turns them into floating-point numbers. If a column is in the key twice, that is its
    /// first copy.
    pub before: Vec<(usize, bool)>,
}

#[derive(Clone, Copy)]
pub enum Kind<'a> {
    Rowid,
    Index(&'a Order),
}

/// Receives every row or index entry. Accumulators are merged across threads in any order.
pub trait Visit: Sync {
    type Acc: Send;
    fn start(&self) -> Self::Acc;
    fn row(&self, acc: &mut Self::Acc, rowid: i64, rec: &[Val]);
    fn merge(&self, into: &mut Self::Acc, from: Self::Acc);
    /// Whether the content of this value matters. If not, big ones may be passed as empty.
    fn needs(&self, _value: usize) -> bool {
        true
    }
}

pub struct Walk<'a, V> {
    pub db: &'a Db,
    pub name: &'a str,
    pub kind: Kind<'a>,
    pub report: &'a Report,
    pub visit: &'a V,
    /// False for a second pass over a tree already found to be sound.
    pub verify: bool,
}

/// A payload, apart from the big values at the given places, which nobody needs.
type Payload<'p> = (Cow<'p, [u8]>, Vec<(usize, usize)>);

/// Collects a payload that comes in pieces.
struct Pieces {
    len: usize,
    /// How much has been read.
    pos: usize,
    kept: Vec<u8>,
    /// Known once the header of the record is complete.
    left_out: Option<Vec<(usize, usize)>>,
}

impl Pieces {
    fn add(&mut self, piece: &[u8], needs: impl Fn(usize) -> bool) {
        if self.left_out.is_none() {
            self.kept.extend_from_slice(piece);
            self.pos += piece.len();
            self.left_out = unneeded(&self.kept, self.len, needs);
            if self.left_out.as_ref().is_some_and(|l| !l.is_empty()) {
                let all = std::mem::take(&mut self.kept);
                self.pos = 0;
                self.keep(&all);
            } else if self.left_out.is_some() {
                self.kept.reserve_exact(self.len - self.pos);
            }
        } else {
            self.keep(piece);
        }
    }

    fn keep(&mut self, piece: &[u8]) {
        let end = self.pos + piece.len();
        let mut at = self.pos;
        for &(a, b) in self.left_out.iter().flatten() {
            let (a, b) = (a.clamp(at, end), b.clamp(at, end));
            self.kept.extend_from_slice(&piece[at - self.pos..a - self.pos]);
            at = b;
        }
        self.kept.extend_from_slice(&piece[at - self.pos..]);
        self.pos = end;
    }
}

enum Key {
    Rowid(i64),
    Rec(Vec<Val<'static>>),
}

pub struct Tree<A> {
    pub rows: u64,
    /// False if structural errors prevented a complete traversal.
    pub ok: bool,
    pub acc: A,
    depth: u32,
    first: Option<Key>,
    last: Option<Key>,
}

thread_local! {
    static SPARE: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

fn with_buf<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    let mut b = SPARE.with(|s| s.borrow_mut().pop()).unwrap_or_default();
    let r = f(&mut b);
    SPARE.with(|s| s.borrow_mut().push(b));
    r
}

enum Seq {
    Good,
    Disorder,
    Duplicate,
}

impl Order {
    fn check(&self, a: &[Val], b: &[Val], enc: Encoding) -> Seq {
        for (i, ((coll, desc), (x, y))) in self.parts.iter().zip(a.iter().zip(b)).enumerate() {
            let x = match self.before.get(i).map(|&(from, real)| (a.get(from).unwrap_or(x), real)) {
                Some((Val::Int(n), true)) => &Val::Real(*n as f64),
                Some((x, _)) => x,
                None => x,
            };
            match compare(x, y, coll, enc).map(|o| if *desc { o.reverse() } else { o }) {
                None => return Seq::Good,
                Some(Ordering::Greater) => return Seq::Disorder,
                Some(Ordering::Equal) => {}
                Some(Ordering::Less) => {
                    let dup = self.unique.is_some_and(|n| i >= n && !a[..n].iter().any(Val::is_null));
                    return if dup { Seq::Duplicate } else { Seq::Good };
                }
            }
        }
        if self.parts.is_empty() { Seq::Good } else { Seq::Disorder }
    }
}

struct Page<'p> {
    data: &'p [u8],
    leaf: bool,
    /// Offset of the page header: 100 on page 1.
    hdr: usize,
    cells: usize,
    content: usize,
}

impl Page<'_> {
    fn cell(&self, i: usize, usable: usize) -> Result<usize, String> {
        let at = self.hdr + if self.leaf { 8 } else { 12 } + 2 * i;
        let pc = be16(self.data, at).unwrap_or(0);
        if pc < self.content || pc > usable - 4 {
            return Err(format!("cell {i}: offset {pc} out of range {}..{}", self.content, usable - 4));
        }
        Ok(pc)
    }

    /// Notices early that cells overlap, as thousands of them at one place would take very long to read.
    fn room(left: &mut usize, start: usize, end: usize) -> Result<(), String> {
        *left = left.checked_sub(end - start).ok_or("cells overlap")?;
        Ok(())
    }

    /// Cells, free blocks and fragments must cover the content area exactly once.
    fn coverage(&self, mut used: Vec<(usize, usize)>, usable: usize) -> Result<(), String> {
        let mut at = be16(self.data, self.hdr + 1).unwrap_or(0);
        while at != 0 {
            let bad = || format!("bad free block at offset {at}");
            if at < self.content || at > usable - 4 {
                return Err(bad());
            }
            let next = be16(self.data, at).unwrap_or(0);
            let end = at + be16(self.data, at + 2).unwrap_or(0);
            if end > usable || (next != 0 && next <= end + 3) || end < at + 4 {
                return Err(bad());
            }
            used.push((at, end));
            at = next;
        }
        used.sort_unstable();
        let (mut pos, mut gaps) = (self.content, 0);
        for (a, b) in used {
            if a < pos {
                return Err(format!("multiple uses for byte {a}"));
            }
            gaps += a - pos;
            pos = b;
        }
        gaps += usable - pos;
        let stated = usize::from(self.data[self.hdr + 7]);
        if gaps != stated {
            return Err(format!("fragmentation of {gaps} bytes reported as {stated}"));
        }
        Ok(())
    }
}

impl<V: Visit> Walk<'_, V> {
    pub fn run(&self, root: u32) -> Tree<V::Acc> {
        if self.verify && root > 1 {
            self.db.expect_ptr(root, PtrKind::Root, 0);
        }
        self.page(root, 1, None)
    }

    fn error(&self, page: u32, msg: &str) {
        self.report.error(|| format!("{}: page {page}: {msg}", self.name));
    }

    /// Walks the subtree at `no`, whose page has been read already if `data` is given.
    fn page(&self, no: u32, depth: u32, data: Option<&[u8]>) -> Tree<V::Acc> {
        let mut t = Tree { rows: 0, ok: true, acc: self.visit.start(), depth: 1, first: None, last: None };
        let r = (|| {
            if self.verify {
                self.db.claim(no)?;
            }
            if depth > MAX_DEPTH {
                return Err(format!("b-tree depth exceeds {MAX_DEPTH}"));
            }
            match data {
                Some(d) => self.parse(no, depth, d, &mut t),
                None => with_buf(|buf| {
                    self.db.read(no, buf)?;
                    self.parse(no, depth, buf, &mut t)
                }),
            }
        })();
        if let Err(e) = r {
            t.ok = false;
            self.error(no, &e);
        }
        t
    }

    /// Walks all children in parallel. Neighbouring pages are read together.
    fn children(&self, kids: &[u32], depth: u32) -> Vec<Tree<V::Acc>> {
        let mut order: Vec<(u32, usize)> = kids.iter().enumerate().map(|(i, &k)| (k, i)).collect();
        order.sort_unstable();
        let span = if self.db.can_batch() { (BATCH / self.db.page_size) as u32 } else { 0 };
        let mut runs: Vec<&[(u32, usize)]> = vec![];
        let mut rest = &order[..];
        while let Some(&(first, _)) = rest.first() {
            let mut n = 1;
            while n < rest.len() && rest[n].0 - rest[n - 1].0 <= MAX_GAP && rest[n].0 - first < span {
                n += 1;
            }
            let (run, tail) = rest.split_at(n);
            runs.push(run);
            rest = tail;
        }
        let one = |run: &[(u32, usize)]| -> Vec<(usize, Tree<V::Acc>)> {
            let (first, last) = (run[0].0, run[run.len() - 1].0);
            with_buf(|buf| {
                let size = self.db.page_size;
                let batch = run.len() > 1 && self.db.read_run(first, last - first + 1, buf).is_ok();
                run.iter()
                    .map(|&(k, i)| {
                        let at = (k - first) as usize * size;
                        (i, self.page(k, depth, batch.then(|| &buf[at..at + size])))
                    })
                    .collect()
            })
        };
        let mut out: Vec<Option<Tree<V::Acc>>> = kids.iter().map(|_| None).collect();
        for (i, t) in runs.par_iter().map(|r| one(r)).collect::<Vec<_>>().into_iter().flatten() {
            out[i] = Some(t);
        }
        out.into_iter().flatten().collect()
    }

    fn parse(&self, no: u32, depth: u32, data: &[u8], t: &mut Tree<V::Acc>) -> Result<(), String> {
        let u = self.db.usable;
        let hdr = if no == 1 { 100 } else { 0 };
        let (leaf_type, inner_type) = match self.kind {
            Kind::Rowid => (13, 5),
            Kind::Index(_) => (10, 2),
        };
        let ty = data[hdr];
        if ty != leaf_type && ty != inner_type {
            return Err(format!("invalid page type {ty}"));
        }
        let leaf = ty == leaf_type;
        let cells = be16(data, hdr + 3).unwrap_or(0);
        let content = match be16(data, hdr + 5) {
            Some(0) => 65536,
            n => n.unwrap_or(0),
        };
        let array_end = hdr + if leaf { 8 } else { 12 } + 2 * cells;
        if array_end > content || content > u {
            return Err(format!("invalid header: {cells} cells, content starts at {content}"));
        }
        // Only the root of an empty tree has no cells, and that of the schema when it is full.
        if cells == 0 && (depth > 1 || !leaf && no != 1) {
            return Err("page without cells".into());
        }
        let page = Page { data, leaf, hdr, cells, content };
        if leaf { self.leaf(no, &page, t) } else { self.inner(no, depth, &page, t) }
    }

    fn payload<'p>(&self, no: u32, data: &'p [u8], at: &mut usize, len: u32) -> Result<Payload<'p>, String> {
        let u = self.db.usable;
        let min = (u - 12) * 32 / 255 - 23;
        let max = if matches!(self.kind, Kind::Rowid) { u - 35 } else { (u - 12) * 64 / 255 - 23 };
        if u64::from(len) > u64::from(self.db.pages) * u as u64 {
            return Err("payload is larger than the database".into());
        }
        let len = len as usize;
        let local = if len <= max {
            len
        } else {
            let k = min + (len - min) % (u - 4);
            if k <= max { k } else { min }
        };
        let end = *at + local + if len > local { 4 } else { 0 };
        if end > u {
            return Err("cell extends off the end of the page".into());
        }
        let head = &data[*at..*at + local];
        *at = end;
        if len == local {
            return Ok((Cow::Borrowed(head), vec![]));
        }
        let sorted = if let Kind::Index(o) = &self.kind { o.parts.len() } else { 0 };
        let needs = |i| i < sorted || self.visit.needs(i);
        let mut out = Pieces { len, pos: 0, kept: vec![], left_out: None };
        out.add(head, needs);
        let mut next = be32(data, end - 4).unwrap_or(0);
        let mut from = (PtrKind::OverflowFirst, no);
        with_buf(|buf| {
            // Chains usually occupy consecutive pages: read ahead, more after each success.
            let (mut first, mut have, mut want) = (0, 0, 1);
            while out.pos < len {
                if next == 0 {
                    return Err("overflow chain is too short".into());
                }
                if self.verify {
                    self.db.claim(next)?;
                    self.db.expect_ptr(next, from.0, from.1);
                }
                if next < first || next - first >= have {
                    want = if have > 0 && next == first + have { want * 4 } else { 1 };
                    let left = (len - out.pos).div_ceil(u - 4).min(BATCH / self.db.page_size) as u32;
                    have = if self.db.can_batch() && next <= self.db.pages {
                        want.min(left).min(self.db.pages - next + 1).max(1)
                    } else {
                        1
                    };
                    first = next;
                    self.db.read_run(first, have, buf)?;
                }
                let page = &buf[(next - first) as usize * self.db.page_size..];
                from = (PtrKind::OverflowNext, next);
                let take = (len - out.pos).min(u - 4);
                out.add(&page[4..4 + take], needs);
                next = be32(page, 0).unwrap_or(0);
            }
            if next != 0 {
                return Err("overflow chain is too long".into());
            }
            Ok((Cow::Owned(out.kept), out.left_out.unwrap_or_default()))
        })
    }

    /// Decodes the cell at `at`; returns the rowid and the end of the cell.
    fn cell<'p>(
        &self,
        no: u32,
        data: &'p [u8],
        start: usize,
        leaf: bool,
        rec: &mut Vec<Val<'p>>,
    ) -> Result<(i64, usize), String> {
        let short = "cell extends off the end of the page";
        let data = &data[..self.db.usable];
        let mut at = start + if leaf { 0 } else { 4 };
        let len = payload_length(data, &mut at).ok_or(short)?;
        let rowid = match self.kind {
            Kind::Rowid => varint(data, &mut at).ok_or(short)? as i64,
            Kind::Index(_) => 0,
        };
        // SQLite reads the byte after an empty payload as the length of its header.
        if len == 0 && matches!(self.kind, Kind::Rowid) && data.get(at) == Some(&0) {
            rec.clear();
            return Ok((rowid, at.max(start + 4)));
        }
        let (p, left_out) = self.payload(no, data, &mut at, len)?;
        let sorted = match &self.kind {
            Kind::Rowid => 0,
            // Tables have no fixed number of values.
            Kind::Index(o) if o.fields.is_none() => o.parts.len(),
            Kind::Index(_) => usize::MAX,
        };
        decode_record(&p, &left_out, sorted, rec)?;
        if let Kind::Index(o) = &self.kind
            && (rec.len() < o.parts.len() || !o.more && o.fields.is_some_and(|n| n != rec.len()))
        {
            return Err(format!("wrong number of values ({}) in entry", rec.len()));
        }
        if let Kind::Index(Order { most: Some(n), .. }) = self.kind
            && rec.len() > *n
        {
            return Err(format!("too many values ({}) in entry", rec.len()));
        }
        Ok((rowid, at.max(start + 4)))
    }

    fn sequence(&self, no: u32, at: (&str, usize), a: &[Val], b: &[Val]) {
        let Kind::Index(order) = &self.kind else { return };
        match order.check(a, b, self.db.encoding) {
            Seq::Good => {}
            Seq::Disorder => self.error(no, &format!("{} {}: entries out of order", at.0, at.1)),
            Seq::Duplicate => {
                let key: Vec<_> = a[..order.unique.unwrap_or(0)].iter().map(|v| v.display(self.db.encoding)).collect();
                self.error(no, &format!("{} {}: non-unique entry ({})", at.0, at.1, key.join(", ")));
            }
        }
    }

    fn own(&self, rowid: i64, rec: &[Val]) -> Key {
        match &self.kind {
            Kind::Rowid => Key::Rowid(rowid),
            Kind::Index(o) => Key::Rec(rec.iter().take(o.parts.len()).cloned().map(Val::into_owned).collect()),
        }
    }

    fn leaf(&self, no: u32, p: &Page, t: &mut Tree<V::Acc>) -> Result<(), String> {
        let u = self.db.usable;
        let mut used = Vec::with_capacity(if self.verify { p.cells + 8 } else { 0 });
        let (mut rec, mut prev) = (Vec::new(), Vec::new());
        let mut prev_id = 0;
        let mut room = u - p.content;
        for i in 0..p.cells {
            let start = p.cell(i, u)?;
            let (rowid, end) = self.cell(no, p.data, start, true, &mut rec).map_err(|e| format!("cell {i}: {e}"))?;
            Page::room(&mut room, start, end)?;
            t.rows += 1;
            self.visit.row(&mut t.acc, rowid, &rec);
            if i == 0 {
                t.first = Some(self.own(rowid, &rec));
            }
            if self.verify {
                used.push((start, end));
                if i > 0 {
                    match self.kind {
                        Kind::Rowid if prev_id >= rowid => {
                            self.error(no, &format!("cell {i}: rowid {rowid} out of order"));
                        }
                        Kind::Rowid => {}
                        Kind::Index(_) => self.sequence(no, ("cell", i), &prev, &rec),
                    }
                }
            }
            prev_id = rowid;
            std::mem::swap(&mut prev, &mut rec);
        }
        if p.cells > 0 {
            t.last = Some(self.own(prev_id, &prev));
        }
        if self.verify { p.coverage(used, u) } else { Ok(()) }
    }

    fn inner(&self, no: u32, depth: u32, p: &Page, t: &mut Tree<V::Acc>) -> Result<(), String> {
        let u = self.db.usable;
        let mut used = Vec::with_capacity(p.cells + 8);
        let mut kids = Vec::with_capacity(p.cells + 1);
        let mut seps = Vec::with_capacity(p.cells);
        let mut rec = Vec::new();
        let mut room = u - p.content;
        for i in 0..p.cells {
            let start = p.cell(i, u)?;
            kids.push(be32(p.data, start).unwrap_or(0));
            let end = if let Kind::Rowid = self.kind {
                let mut at = start + 4;
                let id = varint(&p.data[..u], &mut at)
                    .ok_or_else(|| format!("cell {i}: extends off the end of the page"))?;
                seps.push(Key::Rowid(id as i64));
                at
            } else {
                let (_, end) = self.cell(no, p.data, start, false, &mut rec).map_err(|e| format!("cell {i}: {e}"))?;
                Page::room(&mut room, start, end)?;
                t.rows += 1;
                self.visit.row(&mut t.acc, 0, &rec);
                seps.push(self.own(0, &rec));
                end
            };
            used.push((start, end));
        }
        kids.push(be32(p.data, p.hdr + 8).unwrap_or(0));
        if self.verify {
            p.coverage(used, u)?;
            kids.iter().for_each(|&k| self.db.expect_ptr(k, PtrKind::Btree, no));
        }
        let subs = self.children(&kids, depth + 1);
        let sound = subs.iter().all(|s| s.ok);
        t.ok = sound;
        let below = subs[0].depth;
        for (i, s) in subs.into_iter().enumerate() {
            if self.verify && sound {
                if s.depth != below {
                    self.error(no, &format!("child {i}: depth differs"));
                }
                if let (Some(last), Some(sep)) = (&s.last, seps.get(i)) {
                    self.boundary(no, i, last, sep, true);
                }
                if let (Some(first), Some(sep)) = (&s.first, i.checked_sub(1).map(|i| &seps[i])) {
                    self.boundary(no, i, sep, first, false);
                }
            }
            t.rows += s.rows;
            self.visit.merge(&mut t.acc, s.acc);
            if t.first.is_none() {
                t.first = s.first;
            }
            t.last = s.last.or(t.last.take());
        }
        t.depth = below + 1;
        Ok(())
    }

    /// `a` precedes `b`; a rowid separator may equal the last rowid to its left.
    fn boundary(&self, no: u32, child: usize, a: &Key, b: &Key, left: bool) {
        match (a, b) {
            (Key::Rowid(a), Key::Rowid(b)) => {
                if a > b || (a == b && !left) {
                    self.error(no, &format!("child {child}: rowid {} out of order", if left { a } else { b }));
                }
            }
            (Key::Rec(a), Key::Rec(b)) => self.sequence(no, ("child", child), a, b),
            _ => {}
        }
    }
}

/// Looks up rows of a table that has been found to be sound. It keeps the pages on the way to the last one.
pub struct Finder<'a> {
    pub db: &'a Db,
    pub root: u32,
    path: Vec<(u32, Vec<u8>)>,
}

struct Nothing;

impl Visit for Nothing {
    type Acc = ();
    fn start(&self) {}
    fn row(&self, (): &mut (), _: i64, _: &[Val]) {}
    fn merge(&self, (): &mut (), (): ()) {}
}

impl<'a> Finder<'a> {
    pub fn new(db: &'a Db, root: u32) -> Finder<'a> {
        Finder { db, root, path: vec![] }
    }

    /// Calls `f` with the values of this row, if there is one.
    pub fn row<R>(&mut self, rowid: i64, f: impl FnOnce(&[Val]) -> R) -> Result<Option<R>, String> {
        let u = self.db.usable;
        let mut no = self.root;
        for level in 0..MAX_DEPTH as usize {
            if self.path.get(level).is_none_or(|p| p.0 != no) {
                self.path.truncate(level);
                let mut buf = vec![];
                self.db.read(no, &mut buf)?;
                self.path.push((no, buf));
            }
            let data = &self.path[level].1[..];
            let hdr = if no == 1 { 100 } else { 0 };
            let leaf = data[hdr] == 13;
            let page = Page {
                data,
                leaf,
                hdr,
                cells: be16(data, hdr + 3).unwrap_or(0),
                content: be16(data, hdr + 5).unwrap_or(0),
            };
            let id = |i| {
                let mut at = page.cell(i, u)? + if leaf { 0 } else { 4 };
                let skipped = if leaf { payload_length(data, &mut at).is_some() } else { true };
                varint(data, &mut at).filter(|_| skipped).map(|v| v as i64).ok_or("invalid cell".to_string())
            };
            // The first cell whose number is not smaller.
            let (mut from, mut to) = (0, page.cells);
            while from < to {
                let mid = (from + to) / 2;
                if id(mid)? < rowid { from = mid + 1 } else { to = mid }
            }
            if !leaf {
                let at = if from < page.cells { page.cell(from, u)? } else { hdr + 8 };
                no = be32(data, at).unwrap_or(0);
                continue;
            }
            if from == page.cells || id(from)? != rowid {
                return Ok(None);
            }
            let quiet = Report::default();
            let walk =
                Walk { db: self.db, name: "", kind: Kind::Rowid, report: &quiet, visit: &Nothing, verify: false };
            let mut rec = vec![];
            walk.cell(no, data, page.cell(from, u)?, true, &mut rec)?;
            return Ok(Some(f(&rec)));
        }
        Err(format!("b-tree depth exceeds {MAX_DEPTH}"))
    }
}
