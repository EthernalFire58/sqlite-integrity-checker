//! The contents of R-Trees, with the same checks as SQLite's `rtreecheck()`.
//!
//! An R-Tree lives in three ordinary tables: `_node` has its pages as blobs, `_parent` the parent of each of
//! them, and `_rowid` the page of each row. The leaves are not kept in memory, only what they are compared by.
//!
//! The tables of Geopoly are the same. They have polygons in `_rowid`, and the tree has the boxes around them. SQLite has
//! no check for these at all.

use crate::btree::{Kind, Visit, Walk};
use crate::check::Sum;
use crate::hash::Hash;
use crate::pager::Db;
use crate::report::Report;
use crate::schema::{Table, Virtual};
use crate::sql::{Cur, tokenize};
use crate::value::{Coll, Encoding, Val};
use std::collections::{HashMap, HashSet};

/// Although SQLite's check allows one more, nothing can be read then.
const MAX_DEPTH: usize = 39;
const MAX_DIMENSIONS: usize = 5;
const MAX_ARGS: usize = 100;
/// SQLite refuses a root that is smaller.
const MIN_ROOT: usize = 512 - 64;
/// The number of the page at the root.
const ROOT: i64 = 1;

/// The tables that hold the tree, by the ends of their names.
pub const PARTS: [&str; 3] = ["_node", "_parent", "_rowid"];

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Shape {
    /// Two for each dimension.
    coords: usize,
    /// Additional columns of `_rowid`.
    extra: usize,
    /// Whether the coordinates are integers.
    int: bool,
    /// Whether the first additional column has polygons.
    polygons: bool,
}

pub fn is_rtree(v: &Virtual) -> bool {
    matches!(v.module.as_str(), "rtree" | "rtree_i32" | "geopoly")
}

/// `None` if SQLite refuses the parameters, or could.
pub fn shape(v: &Virtual) -> Option<Shape> {
    if v.args.len() > MAX_ARGS {
        return None;
    }
    if v.module == "geopoly" {
        // SQLite makes a table out of the parameters.
        let columns: String = v.args.iter().map(|a| format!(", {a}")).collect();
        let t = Table::parse(&format!("CREATE TABLE x(_shape{columns})"), Encoding::Utf8, true)?;
        let mut names = HashSet::new();
        let ok = t.cols.len() == 1 + v.args.len() && t.constraints.is_empty() && !t.without_rowid;
        let ok = ok && t.cols.iter().all(|c| names.insert(c.name.to_ascii_lowercase()));
        // SQLite looks for the collations.
        let ok = ok && t.cols.iter().all(|c| !matches!(c.coll, Coll::Unknown(_)));
        return ok.then_some(Shape { coords: 4, extra: t.cols.len(), int: false, polygons: true });
    }
    let mut names = HashSet::new();
    let (mut coords, mut extra) = (0, 0);
    for (i, a) in v.args.iter().enumerate() {
        let more = a.strip_prefix('+').filter(|_| i > 0);
        let tokens = tokenize(more.unwrap_or(a));
        if more.is_some_and(|m| m.starts_with(|c: char| c.is_ascii_whitespace())) {
            return None;
        }
        if !names.insert(Cur::new(&tokens).name()?.to_ascii_lowercase()) {
            return None;
        }
        match more {
            Some(_) => extra += 1,
            None if extra > 0 => return None,
            None => coords += usize::from(i > 0),
        }
    }
    let ok = (2..=2 * MAX_DIMENSIONS).contains(&coords) && coords.is_multiple_of(2);
    ok.then_some(Shape { coords, extra, int: v.module == "rtree_i32", polygons: false })
}

fn has(t: &Table, names: &[&str]) -> bool {
    names.iter().all(|n| t.cols.iter().any(|c| c.name.eq_ignore_ascii_case(n)))
}

/// Whether the tables have the columns that belong there, and those with the statistics too, if they exist.
/// SQLite prepares some statements with their names as soon as it opens the tree.
pub fn suits(s: Shape, tables: &[Table; 3], statistics: Option<&Table>) -> bool {
    let columns = [["nodeno", "data"], ["nodeno", "parentnode"], ["rowid", "nodeno"]];
    let extra: Vec<_> = (0..s.extra).map(|i| format!("a{i}")).collect();
    let extra: Vec<_> = extra.iter().map(String::as_str).collect();
    statistics.is_none_or(|t| has(t, &["tbl", "stat"]))
        && has(&tables[2], &extra)
        && tables.iter().zip(columns).zip([0, 0, s.extra]).all(|((t, names), extra)| {
            !t.without_rowid
                && t.rowid_alias == Some(0)
                && t.cols.len() == 2 + extra
                && t.cols.iter().enumerate().all(|(i, c)| c.stored == Some(i))
                && t.cols.iter().zip(names).all(|(c, n)| c.name.eq_ignore_ascii_case(n))
        })
}

fn pair(row: i64, page: i64) -> u64 {
    let mut h = Hash::new();
    h.int(1, row as u64);
    h.int(1, page as u64);
    h.finish()
}

struct Cell<'a> {
    id: i64,
    coords: &'a [u8],
}

impl Shape {
    /// The cells of a page, if they fit into it.
    fn cells<'a>(&self, page: &'a [u8]) -> Result<impl Iterator<Item = Cell<'a>> + use<'a>, String> {
        let Some(([_, _, a, b], rest)) = page.split_first_chunk() else {
            return Err(format!("too small ({} bytes)", page.len()));
        };
        let (n, size) = (usize::from(u16::from_be_bytes([*a, *b])), 8 + 4 * self.coords);
        let cells = rest.get(..n * size).ok_or_else(|| format!("too small for {n} cells"))?;
        Ok(cells.chunks_exact(size).filter_map(|c| {
            let (id, coords) = c.split_first_chunk()?;
            Some(Cell { id: i64::from_be_bytes(*id), coords })
        }))
    }

    /// The lower and upper ends. As numbers of 64 bits, both kinds are exact.
    fn ends<'a>(&self, c: &Cell<'a>) -> impl Iterator<Item = (f64, f64)> + use<'a> {
        let int = self.int;
        let number = move |b: [u8; 4]| {
            if int { f64::from(i32::from_be_bytes(b)) } else { f64::from(f32::from_be_bytes(b)) }
        };
        c.coords.as_chunks().0.iter().map(move |&[a, b, c, d, e, f, g, h]| (number([a, b, c, d]), number([e, f, g, h])))
    }
}

fn outside(inner: (f64, f64), outer: (f64, f64)) -> bool {
    inner.0 < outer.0 || inner.1 > outer.1
}

enum Page {
    /// A page above the leaves, or something wrong.
    Whole(Box<[u8]>),
    Leaf {
        /// The least box around all cells.
        around: Box<[(f64, f64)]>,
        size: usize,
        cells: Sum,
    },
    /// Not a blob.
    Odd,
}

fn leaf(s: Shape, no: i64, data: &[u8]) -> Option<Page> {
    let mut around = vec![(f64::INFINITY, f64::NEG_INFINITY); s.coords / 2];
    let mut cells = Sum::default();
    for c in s.cells(data).ok()? {
        cells.add(pair(c.id, no));
        for (a, d) in around.iter_mut().zip(s.ends(&c)) {
            if d.0 > d.1 || d.0.is_nan() || d.1.is_nan() {
                return None;
            }
            *a = (a.0.min(d.0), a.1.max(d.1));
        }
    }
    Some(Page::Leaf { around: around.into(), size: data.len(), cells })
}

struct Pages<'a> {
    shape: Shape,
    /// The pages that have others below them.
    inner: &'a HashSet<i64>,
}

impl Visit for Pages<'_> {
    type Acc = Vec<(i64, Page)>;
    fn start(&self) -> Self::Acc {
        vec![]
    }
    fn row(&self, acc: &mut Self::Acc, no: i64, rec: &[Val]) {
        let page = match rec.get(1) {
            Some(Val::Blob(b)) => {
                let digest = if self.inner.contains(&no) { None } else { leaf(self.shape, no, b) };
                digest.unwrap_or_else(|| Page::Whole(b[..].into()))
            }
            _ => Page::Odd,
        };
        acc.push((no, page));
    }
    fn merge(&self, into: &mut Self::Acc, mut from: Self::Acc) {
        into.append(&mut from);
    }
}

/// The rows of `_parent` and `_rowid`: two numbers each.
struct Pairs {
    /// Otherwise only their sum.
    keep: bool,
}

#[derive(Default)]
struct Found {
    sum: Sum,
    kept: Vec<(i64, i64)>,
    odd: bool,
}

impl Found {
    fn merge(&mut self, mut o: Found) {
        self.sum.merge(o.sum);
        self.kept.append(&mut o.kept);
        self.odd |= o.odd;
    }
}

impl Visit for Pairs {
    type Acc = Found;
    fn start(&self) -> Found {
        Found::default()
    }
    fn row(&self, acc: &mut Found, id: i64, rec: &[Val]) {
        let Some(Val::Int(page)) = rec.get(1) else {
            acc.odd = true;
            return;
        };
        if self.keep {
            acc.kept.push((id, *page));
        } else {
            acc.sum.add(pair(id, *page));
        }
    }
    fn merge(&self, into: &mut Found, from: Found) {
        into.merge(from);
    }
    fn needs(&self, value: usize) -> bool {
        value == 1
    }
}

/// The cells of some leaves, for finding out which ones are wrong.
struct Cells<'a> {
    shape: Shape,
    leaves: &'a HashSet<i64>,
}

impl Visit for Cells<'_> {
    type Acc = Vec<(i64, i64)>;
    fn start(&self) -> Self::Acc {
        vec![]
    }
    fn row(&self, acc: &mut Self::Acc, no: i64, rec: &[Val]) {
        if let Some(Val::Blob(b)) = rec.get(1).filter(|_| self.leaves.contains(&no)) {
            acc.extend(self.shape.cells(b).into_iter().flatten().map(|c| (c.id, no)));
        }
    }
    fn merge(&self, into: &mut Self::Acc, mut from: Self::Acc) {
        into.append(&mut from);
    }
}

type Box2 = [f32; 4];

/// The least box around a polygon, as SQLite computes it. The polygon is a blob: a number for the order of the bytes, the
/// number of corners, and their coordinates.
fn around(polygon: &[u8]) -> Option<Box2> {
    let ([order, a, b, c], rest) = polygon.split_first_chunk()?;
    let n = usize::from(*a) << 16 | usize::from(*b) << 8 | usize::from(*c);
    if n < 3 || rest.len() != 8 * n {
        return None;
    }
    let number = match order {
        0 => f32::from_be_bytes,
        1 => f32::from_le_bytes,
        _ => return None,
    };
    let mut out: Option<Box2> = None;
    for &[a, b, c, d, e, f, g, h] in rest.as_chunks().0 {
        let (x, y) = (number([a, b, c, d]), number([e, f, g, h]));
        let o = out.get_or_insert([x, x, y, y]);
        for (i, v) in [(0, x), (2, y)] {
            if v < o[i] {
                o[i] = v;
            } else if v > o[i + 1] {
                o[i + 1] = v;
            }
        }
    }
    out
}

/// The boxes of all rows in these leaves.
struct Boxes<'a>(Cells<'a>);

impl Visit for Boxes<'_> {
    type Acc = Vec<(i64, Box2)>;
    fn start(&self) -> Self::Acc {
        vec![]
    }
    fn row(&self, acc: &mut Self::Acc, no: i64, rec: &[Val]) {
        if let Some(Val::Blob(b)) = rec.get(1).filter(|_| self.0.leaves.contains(&no)) {
            for c in self.0.shape.cells(b).into_iter().flatten() {
                let mut ends = [0.0; 4];
                ends.iter_mut().zip(c.coords.as_chunks().0).for_each(|(e, b)| *e = f32::from_be_bytes(*b));
                acc.push((c.id, ends));
            }
        }
    }
    fn merge(&self, into: &mut Self::Acc, mut from: Self::Acc) {
        into.append(&mut from);
    }
}

/// The boxes around all polygons.
struct Polygons;

impl Visit for Polygons {
    type Acc = Vec<(i64, Option<Box2>)>;
    fn start(&self) -> Self::Acc {
        vec![]
    }
    fn row(&self, acc: &mut Self::Acc, id: i64, rec: &[Val]) {
        acc.push((
            id,
            match rec.get(2) {
                Some(Val::Blob(b)) => around(b),
                _ => None,
            },
        ));
    }
    fn merge(&self, into: &mut Self::Acc, mut from: Self::Acc) {
        into.append(&mut from);
    }
}

struct Tree<'a> {
    name: &'a str,
    shape: Shape,
    report: &'a Report,
    pages: HashMap<i64, Page>,
    parents: HashMap<i64, i64>,
    leaves: HashSet<i64>,
    seen: HashSet<i64>,
    /// How many bytes the root has.
    size: usize,
    /// The number of cells above the leaves, and all cells in them.
    above: usize,
    rows: Sum,
}

impl Tree<'_> {
    fn error(&self, what: impl FnOnce() -> String) {
        self.report.error(|| format!("{}: {}", self.name, what()));
    }

    fn odd(&self, table: usize) {
        self.report.suspicious(format!("{}: {}{} has a value of the wrong type", self.name, self.name, PARTS[table]));
    }

    fn same_size(&self, no: i64, size: usize) {
        if size != self.size {
            self.error(|| format!("node {no} has {size} bytes, but the root has {}", self.size));
        }
    }

    /// SQLite never leaves such a node. Its check does not mind, but a new row that belongs there cannot be added.
    fn nothing_below(&self, no: i64) {
        self.error(|| format!("node {no} is above the leaves, but has no cells"));
    }

    /// Checks what is below a page. `depth` counts from the leaves.
    fn page(&mut self, no: i64, depth: usize, parent: Option<&[(f64, f64)]>) {
        if !self.seen.insert(no) {
            return self.error(|| format!("node {no} is used more than once"));
        }
        // SQLite's check overlooks this and the size, but then it cannot read the node.
        if no < 1 {
            self.error(|| format!("node {no} has an invalid number"));
        }
        if let Some(Page::Leaf { size, .. }) = self.pages.get(&no) {
            self.same_size(no, *size);
        } else if let Some(Page::Whole(p)) = self.pages.get(&no) {
            self.same_size(no, p.len());
        }
        let page = match self.pages.remove(&no) {
            None => return self.error(|| format!("node {no} is missing")),
            Some(Page::Odd) => return self.odd(0),
            Some(Page::Leaf { around, cells, .. }) if depth == 0 => {
                if parent.is_some_and(|p| around.iter().zip(p).any(|(a, p)| outside(*a, *p))) {
                    self.error(|| format!("a cell of node {no} is outside of the box around the node"));
                }
                self.leaves.insert(no);
                return self.rows.merge(cells);
            }
            Some(Page::Leaf { cells, .. }) => {
                if cells.n > 0 {
                    self.error(|| format!("{}{} does not have the nodes below node {no}", self.name, PARTS[1]));
                } else {
                    self.nothing_below(no);
                }
                return;
            }
            Some(Page::Whole(p)) => p,
        };
        let mut cells = match self.shape.cells(&page) {
            Ok(c) => c.peekable(),
            Err(e) => return self.error(|| format!("node {no} is {e}")),
        };
        if depth == 0 {
            self.leaves.insert(no);
        } else if cells.peek().is_none() {
            self.nothing_below(no);
        }
        for (i, c) in cells.enumerate() {
            let ends: Vec<_> = self.shape.ends(&c).collect();
            // SQLite never stores this. Its check does not mind, but a search then overlooks rows.
            if ends.iter().any(|d| d.0.is_nan() || d.1.is_nan()) {
                self.error(|| format!("cell {i} of node {no} has a coordinate that is not a number"));
            }
            if ends.iter().any(|d| d.0 > d.1) {
                self.error(|| format!("cell {i} of node {no} begins behind its end"));
            }
            if parent.is_some_and(|p| ends.iter().zip(p).any(|(a, p)| outside(*a, *p))) {
                self.error(|| format!("cell {i} of node {no} is outside of the box around the node"));
            }
            if depth == 0 {
                self.rows.add(pair(c.id, no));
                continue;
            }
            self.above += 1;
            match self.parents.get(&c.id) {
                Some(p) if *p == no => {}
                Some(p) => self
                    .error(|| format!("node {} is below node {no}, not {p} as {}{} says", c.id, self.name, PARTS[1])),
                None => self.error(|| format!("node {} is missing from {}{}", c.id, self.name, PARTS[1])),
            }
            self.page(c.id, depth - 1, Some(&ends));
        }
    }
}

/// Checks an R-Tree whose tables, with these root pages, are sound b-trees.
pub fn check(db: &Db, report: &Report, name: &str, shape: Shape, roots: [u32; 3]) {
    let [nodes, parents, rowids] = roots;
    let quiet = Report::default();
    let pairs = |root, keep| {
        Walk { db, name: "", kind: Kind::Rowid, report: &quiet, visit: &Pairs { keep }, verify: false }.run(root)
    };
    let of_parents = pairs(parents, true).acc;
    let number = of_parents.kept.len();
    let inner: HashSet<i64> = of_parents.kept.iter().map(|p| p.1).chain([ROOT]).collect();
    let visit = Pages { shape, inner: &inner };
    let (pages, stored) = rayon::join(
        || Walk { db, name: "", kind: Kind::Rowid, report: &quiet, visit: &visit, verify: false }.run(nodes).acc,
        || pairs(rowids, false).acc,
    );
    let mut t = Tree {
        name,
        shape,
        report,
        pages: pages.into_iter().collect(),
        parents: of_parents.kept.into_iter().collect(),
        leaves: HashSet::new(),
        seen: HashSet::new(),
        size: 0,
        above: 0,
        rows: Sum::default(),
    };
    if of_parents.odd {
        return t.odd(1);
    }
    if stored.odd {
        t.odd(2);
    }
    let depth = match t.pages.get(&ROOT) {
        Some(Page::Whole(p)) if p.len() >= MIN_ROOT => {
            t.size = p.len();
            usize::from(u16::from_be_bytes([p[0], p[1]]))
        }
        Some(Page::Odd) => return t.odd(0),
        _ => return t.error(|| "the root node is missing or too small".into()),
    };
    if depth > MAX_DEPTH {
        return t.error(|| format!("depth {depth} is out of range"));
    }
    t.page(ROOT, depth, None);
    if t.above != number {
        t.error(|| format!("{name}{} has {number} entries instead of {}", PARTS[1], t.above));
    }
    let (parents, seen) = (std::mem::take(&mut t.parents), &t.seen);
    for (no, parent) in parents.iter().filter(|(no, _)| !seen.contains(no)) {
        t.error(|| format!("{name}{} says that node {no} is below node {parent}, but it is not", PARTS[1]));
    }
    if t.rows == stored.sum && shape.polygons {
        let visit = Boxes(Cells { shape, leaves: &t.leaves });
        let (mut boxes, mut polygons) = rayon::join(
            || Walk { db, name: "", kind: Kind::Rowid, report: &quiet, visit: &visit, verify: false }.run(nodes).acc,
            || {
                Walk { db, name: "", kind: Kind::Rowid, report: &quiet, visit: &Polygons, verify: false }
                    .run(rowids)
                    .acc
            },
        );
        boxes.sort_unstable_by_key(|b| b.0);
        polygons.sort_unstable_by_key(|p| p.0);
        // They have the same rows.
        for ((row, cell), (_, polygon)) in boxes.iter().zip(&polygons) {
            match polygon {
                None => t.error(|| format!("row {row} has no valid polygon")),
                // What is not a number has been reported.
                Some(p) if p.iter().zip(cell).all(|(p, c)| p == c || p.is_nan()) => {}
                Some(_) => t.error(|| format!("the box of row {row} in the tree is not the one around its polygon")),
            }
        }
    }
    if t.rows == stored.sum || stored.odd {
        return;
    }
    if t.rows.n != stored.sum.n {
        t.error(|| format!("{name}{} has {} entries instead of {}", PARTS[2], stored.sum.n, t.rows.n));
    }
    let visit = Cells { shape, leaves: &t.leaves };
    let mut cells =
        Walk { db, name: "", kind: Kind::Rowid, report: &quiet, visit: &visit, verify: false }.run(nodes).acc;
    let mut kept = pairs(rowids, true).acc.kept;
    cells.sort_unstable();
    kept.sort_unstable();
    // Both are in order; whatever only one of them has is wrong. SQLite overlooks a cell that is a copy of another
    // one in the same node, as long as the numbers match: it replaced a row, or a node, that is lost.
    let (mut a, mut b, mut last) = (cells.iter().peekable(), kept.iter().peekable(), None);
    loop {
        let order = match (a.peek(), b.peek()) {
            (None, None) => break,
            (Some(x), Some(y)) => x.cmp(y),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
        };
        let cell = if order.is_le() { a.next() } else { None };
        let entry = if order.is_ge() { b.next() } else { None };
        match (cell, entry) {
            (Some((row, no)), None) if last == cell => t.error(|| format!("row {row} is in node {no} more than once")),
            (Some((row, no)), None) => t.error(|| format!("row {row} in node {no} is missing from {name}{}", PARTS[2])),
            (None, Some((row, no))) => {
                t.error(|| format!("{name}{} says that row {row} is in node {no}, but it is not", PARTS[2]))
            }
            _ => {}
        }
        last = cell.or(last);
    }
}
