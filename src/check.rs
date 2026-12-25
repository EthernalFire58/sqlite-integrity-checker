//! Decides what to verify, and compares tables with their indexes.
//!
//! SQLite looks up every row in every index. Here both sides are scanned once, in any
//! order, and an order-independent sum of entry hashes is compared. Only when the sums
//! differ are further passes made, to find out which rows are affected.

use crate::btree::{Kind, Order, Tree, Visit, Walk};
use crate::expr::{self, Affinity, Expr, Unsure, apply_affinity};
use crate::hash::Hash;
use crate::keys;
use crate::pager::{Db, PtrKind};
use crate::query;
use crate::report::Report;
use crate::schema::{Default as ColDefault, Generated, Index, Key, KeyPart, Table, Virtual, virtual_table};
use crate::value::{Coll, Encoding, Val, be32, schema_text, text_to_number};
use crate::words;
use crate::{fts3, fts5, rtree};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Whether SQLite accepts the parameters of a virtual table that only shows something else and has no contents of its own.
/// `None` for other tables.
fn shows_others(v: &Virtual) -> Option<bool> {
    let args: Vec<String> = v.args.iter().map(|a| schema_text(&fts3::unquote(a.as_bytes()))).collect();
    let is = |i: usize, names: &[&str]| names.iter().any(|n| args[i].eq_ignore_ascii_case(n));
    Some(match v.module.as_str() {
        // It could be for an attached database, but nobody can know the name of that one.
        "dbstat" => args.is_empty() || is(0, &["main", "temp"]),
        // The name of a database can only be before that of the table in the schema for temporary tables.
        "fts4aux" => args.len() == 1,
        "fts5vocab" => args.len() == 2 && is(1, &["col", "row", "instance"]),
        "fts3tokenize" => {
            let args: Vec<_> = args.into_iter().map(String::into_bytes).collect();
            args.is_empty() || words::Words::old(&args).is_ok()
        }
        _ => return None,
    })
}

#[derive(Clone, Copy, Default, PartialEq)]
pub struct Sum {
    pub n: u64,
    a: u64,
    b: u64,
}

impl Sum {
    pub fn add(&mut self, h: u64) {
        self.merge(Sum { n: 1, a: h, b: (h ^ (h >> 32)).wrapping_mul(h | 1) });
    }
    pub fn merge(&mut self, o: Sum) {
        self.n += o.n;
        self.a = self.a.wrapping_add(o.a);
        self.b = self.b.wrapping_add(o.b);
    }
}

/// Where the value of an index field comes from.
enum Src {
    /// A stored column.
    Col(usize),
    Rowid,
    /// Computed, which may fail for some rows.
    Computed(Expr),
    /// Never computed here.
    Opaque(Option<Expr>),
}

/// The hash of a whole index entry, and of just its stored columns.
#[derive(Clone, Copy)]
struct Hashes {
    full: u64,
    stored: u64,
}

impl Hashes {
    /// If nothing is computed, both are the same.
    fn plain(h: Hash) -> Hashes {
        let full = h.finish();
        Hashes { full, stored: full }
    }
}

/// Sums of the two hashes.
#[derive(Clone, Copy, Default)]
struct Sums {
    full: Sum,
    stored: Sum,
}

impl Sums {
    fn add(&mut self, h: Hashes) {
        self.full.add(h.full);
        self.stored.add(h.stored);
    }
    fn merge(&mut self, o: Sums) {
        self.full.merge(o.full);
        self.stored.merge(o.stored);
    }
}

fn icu(report: &Report, name: &str) {
    report.note(format!(
        "{name}: errors about lower(), upper() or LIKE can also mean that a program with its own version of them \
         (ICU) wrote this file; SQLite itself reports them too"
    ));
}

/// Everything needed to compare an index with its table.
struct Plan {
    name: String,
    root: u32,
    order: Order,
    src: Vec<Src>,
    /// Whether any source is computed.
    computed: bool,
    /// Whether every source is a stored column or the rowid.
    plain: bool,
    filter: Option<Expr>,
    /// Set when a computed value was uncertain, so that only stored columns can be compared.
    partial: AtomicBool,
    /// Set when it was uncertain whether some row belongs in the index.
    unsure: AtomicBool,
    /// Set when a stored column has an unknown default.
    lost: AtomicBool,
    /// Hashes of the entries, for deciding about uncertain rows.
    entries: Option<HashSet<u64>>,
}

impl Plan {
    fn exprs(&self) -> impl Iterator<Item = &Expr> {
        let keys = self.src.iter().filter_map(|s| if let Src::Computed(e) = s { Some(e) } else { None });
        self.filter.iter().chain(keys)
    }

    fn new(name: &str, root: u32, t: &Table, ix: Index, automatic: bool) -> Plan {
        let col_ok = |c: usize| t.cols[c].certain;
        let src = |k: &KeyPart| match &k.key {
            Key::Col(c) if t.cols[*c].expr.is_none() => Src::Col(*c),
            Key::Col(c) if col_ok(*c) => Src::Computed(Expr::Col(*c)),
            Key::Expr(e) if e.is_certain(&col_ok) => Src::Computed(e.clone()),
            Key::Expr(e) => Src::Opaque(Some(e.clone())),
            Key::Col(_) => Src::Opaque(None),
        };
        let mut parts: Vec<_> = ix.key.iter().map(|k| (k.coll.clone(), k.desc)).collect();
        let mut srcs: Vec<_> = ix.key.iter().map(src).collect();
        match t.primary().filter(|_| t.without_rowid) {
            Some(pk) => {
                for k in &pk.key {
                    if !ix.key.iter().any(|o| o.same(k)) {
                        srcs.push(src(k));
                        // Automatic indexes ignore DESC here: SQLite ticket bba7b69f9849b5bf.
                        parts.push((k.coll.clone(), k.desc && !automatic));
                    }
                }
            }
            None => {
                srcs.push(Src::Rowid);
                parts.push((Coll::Binary, false));
            }
        }
        Plan {
            name: name.to_string(),
            root,
            order: Order {
                unique: ix.unique.then_some(ix.key.len()),
                fields: Some(parts.len()),
                more: false,
                most: None,
                parts,
                before: vec![],
            },
            computed: srcs.iter().any(|s| matches!(s, Src::Computed(_))),
            plain: srcs.iter().all(|s| matches!(s, Src::Col(_) | Src::Rowid)),
            partial: AtomicBool::new(srcs.iter().any(|s| matches!(s, Src::Opaque(_)))),
            src: srcs,
            filter: ix.filter,
            unsure: AtomicBool::new(false),
            lost: AtomicBool::new(false),
            entries: None,
        }
    }

    fn hashes<'v>(&'v self, value: impl Fn(usize, &'v Src) -> Option<Val<'v>>) -> Hashes {
        let mut full = Hash::new();
        let mut stored = Hash::new();
        for (i, s) in self.src.iter().enumerate() {
            let Some(v) = value(i, s) else { continue };
            match s {
                Src::Opaque(_) => {}
                Src::Computed(_) => v.hash_into(&mut full),
                _ => {
                    v.hash_into(&mut full);
                    if self.computed {
                        v.hash_into(&mut stored);
                    }
                }
            }
        }
        let full = full.finish();
        Hashes { full, stored: if self.computed { stored.finish() } else { full } }
    }

    fn hash_entry(&self, rec: &[Val]) -> Hashes {
        // Values that compare equal may be stored in different ways, except for the rowid: 1.0 is none.
        const BAD: Val = Val::Null;
        let wrong = |s: &Src, v: &Val| matches!(s, Src::Rowid) && !matches!(v, Val::Int(_));
        if self.plain {
            let mut h = Hash::new();
            for (s, v) in self.src.iter().zip(rec) {
                if wrong(s, v) { &BAD } else { v }.hash_into(&mut h);
            }
            return Hashes::plain(h);
        }
        self.hashes(|i, s| rec.get(i).map(|v| if wrong(s, v) { BAD } else { v.borrow() }))
    }

    /// The hash of the entry this row should have, or `None` if it should have none.
    fn hash_row(&self, row: &Row) -> Option<Hashes> {
        let wanted = match &self.filter {
            None => Ok(Some(true)),
            Some(f) => f.test(row, row.enc),
        };
        if matches!(wanted, Ok(None | Some(false))) {
            return None;
        }
        if self.plain && wanted.is_ok() {
            let mut h = Hash::new();
            for s in &self.src {
                match s {
                    Src::Col(c) => match row.get(*c) {
                        Some(v) => v.hash_into(&mut h),
                        None => self.lost.store(true, Relaxed),
                    },
                    _ => row.rowid.hash_into(&mut h),
                }
            }
            return Some(Hashes::plain(h));
        }
        let flag = |f: &AtomicBool| {
            f.store(true, Relaxed);
            None
        };
        let h = self.hashes(|_, s| match s {
            Src::Col(c) => row.get(*c).map(Val::borrow).or_else(|| flag(&self.lost)),
            Src::Rowid => Some(row.rowid.borrow()),
            Src::Computed(e) => e.eval(row, row.enc).ok().or_else(|| flag(&self.partial)),
            Src::Opaque(_) => None,
        });
        if wanted.is_err() {
            self.unsure.store(true, Relaxed);
            // Trust the index: the row belongs there if it is there.
            return self.entries.as_ref()?.contains(&h.stored).then_some(h);
        }
        Some(h)
    }

    /// The hash, or sum, to compare after everything was read.
    fn pick<T>(&self, full: T, stored: T) -> T {
        if self.partial.load(Relaxed) { stored } else { full }
    }
}

/// Which stored columns of a table have contents that matter for checking it.
fn needed(t: &Table, plans: &[Plan]) -> Vec<bool> {
    let mut read = vec![];
    t.checks.iter().chain(t.cols.iter().filter_map(|c| c.expr.as_ref())).for_each(|e| e.columns(&mut read));
    plans.iter().flat_map(|p| p.exprs()).for_each(|e| e.columns(&mut read));
    // Of texts, some columns allow only those that are no numbers.
    let texts = |c: &usize| !t.strict && t.cols[*c].affinity.is_numeric();
    let keys = plans.iter().flat_map(|p| &p.src).filter_map(|s| if let Src::Col(c) = s { Some(*c) } else { None });
    // Errors name the primary key.
    let primary = t.primary().into_iter().flat_map(|c| &c.key).filter_map(KeyPart::col);
    let mut out = vec![false; t.cols.len()];
    for c in keys.chain(primary).chain(read).chain((0..t.cols.len()).filter(texts)) {
        if let Some(n) = t.cols[c].stored.and_then(|i| out.get_mut(i)) {
            *n = true;
        }
    }
    out
}

/// For each column, whether SQLite could stop with an error when it computes the value.
fn may_fail(t: &Table) -> Vec<bool> {
    let mut out: Vec<_> = t.cols.iter().map(|c| c.expr.as_ref().is_some_and(Expr::may_fail)).collect();
    let columns = |e: &Expr| {
        let mut used = vec![];
        e.columns(&mut used);
        used
    };
    let uses: Vec<Vec<usize>> = t.cols.iter().map(|c| c.expr.as_ref().map(columns).unwrap_or_default()).collect();
    while out.contains(&true) {
        let more: Vec<_> = (0..out.len()).filter(|&c| !out[c] && uses[c].iter().any(|&u| out[u])).collect();
        if more.is_empty() {
            break;
        }
        more.iter().for_each(|&c| out[c] = true);
    }
    out
}

pub struct Row<'r> {
    table: &'r Table,
    rowid: Val<'r>,
    rec: &'r [Val<'r>],
    enc: Encoding,
}

impl<'r> Row<'r> {
    pub fn new(table: &'r Table, rowid: i64, rec: &'r [Val<'r>], enc: Encoding) -> Row<'r> {
        Row { table, rowid: Val::Int(rowid), rec, enc }
    }

    fn get(&self, col: usize) -> Option<&Val<'_>> {
        if self.table.rowid_alias == Some(col) {
            return Some(&self.rowid);
        }
        let c = &self.table.cols[col];
        match self.rec.get(c.stored?) {
            Some(v) => Some(v),
            None => match &c.default {
                ColDefault::Value(v) => Some(v),
                ColDefault::Unknown => None,
            },
        }
    }

    /// The value of a virtual column too.
    pub fn value(&self, c: usize) -> Result<Val<'_>, Unsure> {
        let col = &self.table.cols[c];
        let v = match &col.expr {
            Some(e) => apply_affinity(e.eval(self, self.enc)?, col.affinity, self.enc)?,
            None => self.get(c).ok_or(Unsure)?.borrow(),
        };
        Ok(match v {
            // Stored as an integer to save space.
            Val::Int(i) if col.affinity == Affinity::Real => Val::Real(i as f64),
            v => v,
        })
    }

    fn is_number_as_text(&self, c: usize) -> bool {
        let col = &self.table.cols[c];
        let computed = col.expr.as_ref().map(|e| e.eval(self, self.enc));
        col.affinity == Affinity::Text && matches!(computed, Some(Ok(Val::Int(_) | Val::Real(_))))
    }

    pub fn label(&self) -> String {
        match self.table.primary().filter(|_| self.table.without_rowid) {
            Some(pk) => {
                let show = |k: &KeyPart| self.get(k.col()?).map(|v| v.display(self.enc));
                let v: Vec<_> = pk.key.iter().map(|k| show(k).unwrap_or_default()).collect();
                format!("row ({})", v.join(", "))
            }
            None => format!("row {}", self.rowid.display(self.enc)),
        }
    }
}

impl expr::Row for Row<'_> {
    fn col(&self, c: usize) -> Result<Val<'_>, Unsure> {
        self.value(c)
    }
    fn rowid(&self) -> Val<'_> {
        self.rowid.borrow()
    }
}

/// A column with restrictions on its values.
struct Typed {
    col: usize,
    stored: usize,
    /// Kinds of values that need no closer look, by [`kind`].
    fine: [bool; 6],
}

impl Typed {
    fn new(t: &Table, col: usize) -> Option<Typed> {
        let c = &t.cols[col];
        let stored = c.stored.filter(|_| t.rowid_alias != Some(col))?;
        let (number, text) = (c.affinity != Affinity::Text && !t.strict, !c.affinity.is_numeric() && !t.strict);
        // NaN is NULL, but in a type that is not allowed for it.
        let fine = [!c.not_null, number, number, text, !t.strict, !c.not_null && number];
        (fine != [true; 6]).then_some(Typed { col, stored, fine })
    }
}

#[inline]
fn kind(v: &Val) -> usize {
    match v {
        Val::Null => 0,
        Val::Int(_) => 1,
        Val::Real(r) => 2 + 3 * usize::from(r.is_nan()),
        Val::Text(_) => 3,
        Val::Blob(_) => 4,
    }
}

struct TableVisit<'a> {
    table: &'a Table,
    plans: &'a [Plan],
    report: &'a Report,
    enc: Encoding,
    typed: Vec<Typed>,
    needed: Vec<bool>,
    /// Virtual columns with restrictions on their values.
    virtuals: Vec<usize>,
    unsure_check: AtomicBool,
    unsure_default: AtomicBool,
    unsure_virtual: AtomicBool,
}

impl TableVisit<'_> {
    fn has_nul(&self, text: &[u8]) -> bool {
        self.enc.decode(text).contains(&0)
    }

    fn value_error(&self, col: usize, v: &Val) -> Option<String> {
        let c = &self.table.cols[col];
        if v.is_null() && (c.not_null || matches!(v, Val::Null)) {
            return c.not_null.then(|| "NULL value".into());
        }
        if self.table.strict {
            let ok = match c.strict_type.as_str() {
                "INT" | "INTEGER" => matches!(v, Val::Int(_)),
                "REAL" => matches!(v, Val::Int(_) | Val::Real(_)),
                "TEXT" => matches!(v, Val::Text(_)),
                "BLOB" => matches!(v, Val::Blob(_)),
                _ => true,
            };
            return (!ok).then(|| format!("non-{} value", c.strict_type));
        }
        match v {
            Val::Int(_) | Val::Real(_) if c.affinity == Affinity::Text => Some("NUMERIC value".into()),
            Val::Text(t) if c.affinity.is_numeric() && self.has_nul(t) => {
                // SQLite versions disagree about whether such text counts as a number.
                self.report
                    .unverified(format!("{}.{}: text with NUL characters was not verified", self.table.name, c.name));
                None
            }
            Val::Text(t) if c.affinity.is_numeric() && text_to_number(&self.enc.decode(t)).is_some() => {
                Some("TEXT value".into())
            }
            _ => None,
        }
    }
}

impl Visit for TableVisit<'_> {
    type Acc = Vec<Sums>;

    fn needs(&self, value: usize) -> bool {
        self.needed.get(value).is_none_or(|n| *n)
    }

    fn start(&self) -> Vec<Sums> {
        vec![Sums::default(); self.plans.len()]
    }

    fn row(&self, acc: &mut Vec<Sums>, rowid: i64, rec: &[Val]) {
        let row = Row { table: self.table, rowid: Val::Int(rowid), rec, enc: self.enc };
        let fail = |c: usize, e: Option<String>| {
            if let Some(e) = e {
                self.report
                    .error(|| format!("{e} in {}.{} ({})", self.table.name, self.table.cols[c].name, row.label()));
            }
        };
        for t in &self.typed {
            if !rec.get(t.stored).is_some_and(|v| t.fine[kind(v)]) {
                match row.get(t.col) {
                    Some(v) => fail(t.col, self.value_error(t.col, v)),
                    // Not NULL, and suitable for the column unless its type is strict.
                    None if !self.table.strict => {}
                    None => self.unsure_default.store(true, Relaxed),
                }
            }
        }
        for &c in &self.virtuals {
            match row.value(c) {
                Ok(v) => fail(c, self.value_error(c, &v)),
                // Which text it becomes is uncertain, but not that it is text.
                Err(Unsure) if row.is_number_as_text(c) => {}
                Err(Unsure) => self.unsure_virtual.store(true, Relaxed),
            }
        }
        for p in &self.table.checks {
            match p.test(&row, self.enc) {
                Ok(Some(false)) => {
                    self.report.error(|| format!("CHECK constraint failed in {} ({})", self.table.name, row.label()));
                    if p.folds_case() {
                        icu(self.report, &self.table.name);
                    }
                }
                Ok(_) => {}
                Err(Unsure) => self.unsure_check.store(true, Relaxed),
            }
        }
        for (sum, p) in acc.iter_mut().zip(self.plans) {
            if let Some(h) = p.hash_row(&row) {
                sum.add(h);
            }
        }
    }

    fn merge(&self, into: &mut Vec<Sums>, from: Vec<Sums>) {
        into.iter_mut().zip(from).for_each(|(a, b)| a.merge(b));
    }
}

/// Repeats the count for one index once its entries are known.
struct Recount<'a> {
    table: &'a Table,
    plan: &'a Plan,
    enc: Encoding,
}

impl Visit for Recount<'_> {
    type Acc = Sums;
    fn start(&self) -> Sums {
        Sums::default()
    }
    fn row(&self, acc: &mut Sums, rowid: i64, rec: &[Val]) {
        let row = Row { table: self.table, rowid: Val::Int(rowid), rec, enc: self.enc };
        if let Some(h) = self.plan.hash_row(&row) {
            acc.add(h);
        }
    }
    fn merge(&self, into: &mut Sums, from: Sums) {
        into.merge(from);
    }
}

struct IndexVisit<'a> {
    plan: &'a Plan,
    collect: bool,
}

impl Visit for IndexVisit<'_> {
    type Acc = (Sums, Vec<u64>);

    fn start(&self) -> Self::Acc {
        Self::Acc::default()
    }
    fn row(&self, acc: &mut Self::Acc, _: i64, rec: &[Val]) {
        let h = self.plan.hash_entry(rec);
        acc.0.add(h);
        if self.collect {
            acc.1.push(h.stored);
        }
    }
    fn merge(&self, into: &mut Self::Acc, from: Self::Acc) {
        into.0.merge(from.0);
        into.1.extend(from.1);
    }
}

/// Walks a tree for its structure alone.
struct Nothing;

impl Visit for Nothing {
    type Acc = ();
    fn start(&self) {}
    fn row(&self, _: &mut (), _: i64, _: &[Val]) {}
    fn merge(&self, _: &mut (), _: ()) {}
    fn needs(&self, _: usize) -> bool {
        false
    }
}

/// Finds the differing entries of one index: first narrows down to hash buckets, then collects.
struct Locate<'a> {
    plan: &'a Plan,
    /// `None` when visiting the index.
    table: Option<&'a Table>,
    enc: Encoding,
    buckets: &'a [AtomicU64],
    collect: bool,
    found: Mutex<HashMap<u64, String>>,
}

const BUCKETS: usize = 1 << 18;
const MAX_LOCATED: usize = 100_000;

impl Visit for Locate<'_> {
    type Acc = ();
    fn start(&self) {}
    fn merge(&self, _: &mut (), _: ()) {}
    fn row(&self, _: &mut (), rowid: i64, rec: &[Val]) {
        let row = self.table.map(|table| Row { table, rowid: Val::Int(rowid), rec, enc: self.enc });
        let hash = match &row {
            Some(r) => self.plan.hash_row(r),
            None => Some(self.plan.hash_entry(rec)),
        };
        let Some(h) = hash.map(|h| self.plan.pick(h.full, h.stored)) else { return };
        let bucket = &self.buckets[(h >> 46) as usize];
        if !self.collect {
            // Rows add, entries subtract: agreeing buckets end at zero.
            let _ = if row.is_some() { bucket.fetch_add(h, Relaxed) } else { bucket.fetch_sub(h, Relaxed) };
        } else if bucket.load(Relaxed) != 0 {
            let mut found = self.found.lock().unwrap_or_else(|e| e.into_inner());
            if found.len() < MAX_LOCATED {
                let label = match row {
                    Some(r) => r.label(),
                    None => {
                        let v: Vec<_> = rec.iter().map(|v| v.display(self.enc)).collect();
                        format!("({})", v.join(", "))
                    }
                };
                found.insert(h, label);
            }
        }
    }
}

struct Object {
    rowid: i64,
    kind: String,
    name: String,
    table: String,
    root: i64,
    sql: Option<String>,
    /// The type, name and table as they are stored, if they are text without NUL characters.
    stored: [Option<String>; 3],
}

/// The table for the last numbers of AUTOINCREMENT.
const SEQUENCE: &str = "sqlite_sequence";

struct SchemaVisit<'a>(&'a Report, Encoding);

impl Visit for SchemaVisit<'_> {
    type Acc = Vec<Object>;
    fn start(&self) -> Vec<Object> {
        vec![]
    }
    fn row(&self, acc: &mut Vec<Object>, rowid: i64, rec: &[Val]) {
        // Like SQLite, take anything as text, up to a NUL character. `None` for NULL and for what is missing.
        let text = |i: usize| match rec.get(i)? {
            Val::Text(t) | Val::Blob(t) => {
                let t = self.1.decode(t);
                Some(schema_text(t.split(|c| *c == 0).next().unwrap_or_default()))
            }
            Val::Int(n) => Some(n.to_string()),
            Val::Null | Val::Real(_) => None,
        };
        let digits = |t: &String| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
        let root = match rec.get(3) {
            Some(Val::Int(i)) => *i,
            _ => text(3).filter(digits).and_then(|t| t.parse().ok()).unwrap_or_else(|| {
                self.0.error(|| format!("sqlite_schema: invalid root page in row {rowid}"));
                0
            }),
        };
        let sql = text(4).filter(|s| !s.is_empty());
        // The rules for values that the columns of any table have, here type text, name text, tbl_name text,
        // rootpage int, sql text.
        let numbers = [0, 1, 2, 4].iter().any(|&i| matches!(rec.get(i), Some(Val::Int(_) | Val::Real(_))));
        if numbers || matches!(rec.get(3), Some(Val::Text(t)) if text_to_number(&self.1.decode(t)).is_some()) {
            self.0.error(|| format!("sqlite_schema: value of the wrong type in row {rowid}"));
        }
        if matches!(rec.get(3), Some(Val::Text(t)) if self.1.decode(t).contains(&0)) {
            self.0.suspicious("sqlite_schema: text with NUL characters was not verified".into());
        }
        let (mut kind, name, mut table) = (text(0), text(1), text(2));
        // Without a definition, only the name counts.
        let automatic = name.as_ref().filter(|_| sql.is_none()).and_then(|n| n.strip_prefix("sqlite_autoindex_"));
        if let Some((t, _)) = automatic.and_then(|n| n.rsplit_once('_')) {
            (kind, table) = (Some("index".into()), Some(t.into()));
        }
        match (kind, name, table) {
            (Some(mut kind), Some(name), Some(table)) => {
                kind.make_ascii_lowercase();
                let stored = [0, 1, 2].map(|i| match rec.get(i)? {
                    Val::Text(t) => Some(self.1.decode(t)).filter(|t| !t.contains(&0)).map(|t| schema_text(&t)),
                    _ => None,
                });
                acc.push(Object { rowid, kind, name, table, root, sql, stored })
            }
            _ => self.0.error(|| format!("sqlite_schema: malformed row {rowid}")),
        }
    }
    fn merge(&self, into: &mut Vec<Object>, mut from: Vec<Object>) {
        into.append(&mut from);
    }
}

#[derive(Default)]
pub struct Stats {
    pub tables: u64,
    pub indexes: u64,
    pub rows: u64,
}

struct Checker<'a> {
    db: &'a Db,
    report: &'a Report,
    /// Cleared when some tree could not be traversed completely.
    sound: AtomicBool,
}

pub fn check(db: &Db, report: &Report, foreign_keys: bool) -> Stats {
    Checker { db, report, sound: AtomicBool::new(true) }.run(foreign_keys)
}

impl Checker<'_> {
    fn walk<V: Visit>(&self, name: &str, root: u32, kind: Kind, visit: &V) -> Tree<V::Acc> {
        let t = Walk { db: self.db, name, kind, report: self.report, visit, verify: true }.run(root);
        if !t.ok {
            self.sound.store(false, Relaxed);
        }
        t
    }

    fn run(&self, foreign_keys: bool) -> Stats {
        if let Some(n) = self.db.promised {
            self.report.error(|| format!("the file is too short: {} pages instead of {n}", self.db.pages));
        }
        // SQLite then takes UTF-8 in some places, and refuses the file in others, such as ATTACH.
        if let Some(e) = self.db.no_encoding {
            self.report.error(|| format!("the file header has {e}, which is not a text encoding"));
        }
        let schema = SchemaVisit(self.report, self.db.encoding);
        let objects = self.walk("sqlite_schema", 1, Kind::Rowid, &schema).acc;
        let lower = |s: &str| s.to_ascii_lowercase();
        // In a certain order, so that the same table gets a page that several of them claim.
        let mut groups: BTreeMap<String, (Option<&Object>, Vec<&Object>)> = BTreeMap::new();
        let mut max_root = 1;
        // The kind and position of whatever can be read from or have triggers.
        let mut sources: HashMap<String, (&str, i64)> = HashMap::new();
        let (mut rtrees, mut texts, mut old_texts) = (vec![], vec![], vec![]);
        // Two names of the schema itself are taken.
        let mut seen: HashSet<_> = ["sqlite_master", "sqlite_schema"].map(|n| (false, false, n.to_string())).into();
        for o in &objects {
            if matches!(o.kind.as_str(), "table" | "index") {
                max_root = max_root.max(o.root);
            }
            let text = o.sql.as_deref().unwrap_or_default();
            let kind = if o.kind == "table" && o.root == 0 { "virtual table" } else { o.kind.as_str() };
            if !seen.insert((kind == "index", kind == "trigger", lower(&o.name))) {
                self.report.error(|| format!("{}: defined twice", o.name));
            }
            // The other way round, it is allowed.
            if matches!(kind, "table" | "view" | "virtual table") && seen.contains(&(true, false, lower(&o.name))) {
                self.report.error(|| format!("{}: defined after an index of the same name", o.name));
            }
            // Triggers have no pages either, but there SQLite accepts any that exists.
            let highest = if kind == "trigger" { i64::from(self.db.pages) } else { 0 };
            if matches!(kind, "view" | "trigger") && !(0..=highest).contains(&o.root) {
                self.report.error(|| format!("{}: invalid root page {}", o.name, o.root));
            }
            // SQLite insists on these letters coming first, without a space or comment.
            let starts = text.get(..2).is_some_and(|s| s.eq_ignore_ascii_case("cr"));
            if !starts && (o.sql.is_some() || matches!(kind, "virtual table" | "view" | "trigger")) {
                self.report.error(|| format!("{}: invalid schema entry", o.name));
            }
            match kind {
                "virtual table" | "view" | "trigger" if !starts => {}
                "virtual table" => match virtual_table(text) {
                    Some(v) => {
                        self.same(o, &v.name, &v.name);
                        if rtree::is_rtree(&v) {
                            rtrees.push((o, v));
                        } else if v.module == "fts5" {
                            texts.push((o, v));
                        } else if fts3::is_fts(&v) {
                            old_texts.push((o, v));
                        } else {
                            match shows_others(&v) {
                                Some(true) => {}
                                Some(false) => self.report.not_understood(&o.name),
                                None => self.report.virtual_table(&o.name, &v.module),
                            }
                        }
                    }
                    // Variables as in Tcl can stand there, which are not understood here.
                    None if text.contains(['$', '@', ':', '#']) => self.report.not_understood(&o.name),
                    None => self.report.error(|| format!("{}: invalid schema entry", o.name)),
                },
                "table" => groups.entry(lower(&o.name)).or_default().0 = Some(o),
                "index" => groups.entry(lower(&o.table)).or_default().1.push(o),
                "view" => match query::view(text) {
                    Some(n) => self.same(o, &n, &n),
                    None => self.report.not_understood(&o.name),
                },
                "trigger" => {}
                k => self.report.error(|| format!("{}: unknown schema object type '{k}'", o.name)),
            }
            if matches!(kind, "table" | "view" | "virtual table") {
                sources.insert(lower(&o.name), (kind, o.rowid));
            }
        }
        let mut triggered = HashSet::new();
        for o in objects.iter().filter(|o| o.kind == "trigger") {
            let Some(t) = o.sql.as_deref().and_then(query::trigger) else {
                self.report.not_understood(&o.name);
                continue;
            };
            self.same(o, &t.name, &t.table);
            triggered.insert(lower(&t.table));
            let ok = match sources.get(&lower(&t.table)) {
                Some(("table", at)) => !t.instead && !lower(&t.table).starts_with("sqlite_") && *at < o.rowid,
                Some(("view", at)) => t.instead && *at < o.rowid,
                _ => false,
            };
            if !ok {
                self.report.error(|| format!("{}: trigger does not suit {}", o.name, t.table));
            }
        }
        for o in objects.iter().filter(|o| o.kind == "index") {
            if sources.get(&lower(&o.table)).is_some_and(|(_, at)| *at > o.rowid) {
                self.report.error(|| format!("{}: defined before its table", o.name));
            }
        }
        // Where SQLite keeps the last numbers of AUTOINCREMENT. Without this, or with another shape, it refuses to add rows.
        let numbers = groups.get(SEQUENCE).and_then(|g| g.0).is_some_and(|o| {
            let t = o.sql.as_deref().and_then(|s| Table::parse(s, self.db.encoding, self.db.descending()));
            t.is_none_or(|t| t.name == SEQUENCE && !t.without_rowid && t.cols.len() == 2)
        });
        let stats = Mutex::new(Stats::default());
        rayon::join(
            || self.freelist(),
            || {
                groups.par_iter().for_each(|(_, (t, ix))| {
                    let rows = match t {
                        Some(t) => self.table(t, ix, numbers),
                        None => {
                            for i in ix {
                                self.report.error(|| format!("{}: index on a missing table {}", i.name, i.table));
                            }
                            return;
                        }
                    };
                    let mut s = stats.lock().unwrap_or_else(|e| e.into_inner());
                    s.tables += 1;
                    s.indexes += ix.len() as u64;
                    s.rows += rows;
                })
            },
        );
        rtrees.par_iter().for_each(|(o, v)| {
            let part = |name: &str| groups.get(&lower(name)).and_then(|g| g.0);
            self.rtree(o, v, part, |name| triggered.contains(&lower(name)));
        });
        texts.par_iter().for_each(|(o, v)| self.fts5(o, v, |name| groups.get(&lower(name)).and_then(|g| g.0)));
        old_texts.par_iter().for_each(|(o, v)| {
            let kind = |name: &str| sources.get(&lower(name)).map(|s| s.0);
            self.fts3(o, v, |name| groups.get(&lower(name)).and_then(|g| g.0), kind);
        });
        self.pages(max_root);
        if foreign_keys {
            let kind = |name: &str| match name {
                "sqlite_master" | "sqlite_schema" => Some("view"),
                _ => sources.get(name).map(|s| s.0),
            };
            let tables = groups.values().filter_map(|(t, indexes)| Some(((*t)?, &indexes[..])));
            self.foreign_keys(tables.collect(), kind);
        }
        if let (None, Some(p)) = (self.db.promised, self.db.missing()) {
            // SQLite does the same, or reports an I/O error, depending on how it reads the page.
            self.report
                .suspicious(format!("the file ends before the end of page {p}; what is missing was taken to be zeros"));
        }
        stats.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    fn rtree<'o>(
        &self,
        o: &Object,
        v: &Virtual,
        find: impl Fn(&str) -> Option<&'o Object>,
        has_trigger: impl Fn(&str) -> bool,
    ) {
        let parts = rtree::PARTS.map(|end| {
            let name = format!("{}{end}", v.name);
            let part = find(&name);
            if part.is_none() {
                self.report.error(|| format!("{}: there is no table {name}", o.name));
            }
            part
        });
        let [Some(a), Some(b), Some(c)] = parts else { return };
        let table = |o: &Object| Table::parse(o.sql.as_deref()?, self.db.encoding, self.db.descending());
        let shape = rtree::shape(v);
        let (Some(shape), Some(a_), Some(b_), Some(c_)) = (shape, table(a), table(b), table(c)) else {
            return self.report.not_understood(&o.name);
        };
        let statistics = find("sqlite_stat1").map(table);
        if statistics.as_ref().is_some_and(Option::is_none)
            || !rtree::suits(shape, &[a_, b_, c_], statistics.flatten().as_ref())
        {
            return self.report.not_understood(&o.name);
        }
        if [a, b, c].iter().any(|t| has_trigger(&t.name)) {
            // SQLite prepares to change these tables as soon as it opens the R-Tree. It fails if a trigger does.
            self.report.unverified(format!("{}: SQLite may not open it, as its own tables have triggers", o.name));
        }
        if !self.sound.load(Relaxed) {
            return self.report.note(format!("{}: this R-Tree was not checked because of the errors above", o.name));
        }
        if let (Some(a), Some(b), Some(c)) = (self.root(a), self.root(b), self.root(c)) {
            rtree::check(self.db, self.report, &o.name, shape, [a, b, c]);
        }
    }

    fn fts5<'o>(&self, o: &Object, v: &Virtual, find: impl Fn(&str) -> Option<&'o Object>) {
        let Some(shape) = fts5::shape(v) else { return self.report.not_understood(&o.name) };
        let mut parts = [None; fts5::PARTS.len()];
        for (i, end) in fts5::PARTS.iter().enumerate().filter(|(i, _)| shape.needs(*i)) {
            let name = format!("{}{end}", v.name);
            let Some(part) = find(&name) else {
                self.report.error(|| format!("{}: there is no table {name}", o.name));
                continue;
            };
            let table = part.sql.as_deref().and_then(|s| Table::parse(s, self.db.encoding, self.db.descending()));
            if table.is_none_or(|t| !shape.suits(i, &t)) {
                return self.report.not_understood(&o.name);
            }
            parts[i] = Some(part);
        }
        if (0..parts.len()).any(|i| shape.needs(i) && parts[i].is_none()) {
            return;
        }
        let roots = parts.map(|p| p.and_then(|p| self.root(p)));
        if !self.sound.load(Relaxed) {
            return self.report.note(format!("{}: this index was not checked because of the errors above", o.name));
        }
        fts5::check(self.db, self.report, &o.name, &shape, roots);
    }

    fn fts3<'o>(
        &self,
        o: &Object,
        v: &Virtual,
        find: impl Fn(&str) -> Option<&'o Object>,
        kind: impl Fn(&str) -> Option<&'o str>,
    ) {
        let Some(mut shape) = fts3::shape(v) else { return self.report.not_understood(&o.name) };
        let parse = |o: &Object| Table::parse(o.sql.as_deref()?, self.db.encoding, self.db.descending());
        // The table with the text, if it is not one of its own.
        let other = match &shape.content {
            fts3::Content::Table(name) => Some((name.clone(), find(name), kind(name))),
            _ => None,
        };
        let table = other.as_ref().and_then(|t| t.1).map(parse);
        if let Some((name, _, kind)) = &other {
            match (&table, kind) {
                (Some(None), _) => return self.report.not_understood(&o.name),
                (Some(Some(t)), _) if !shape.complete(&v.name, t) => return self.report.not_understood(&o.name),
                (None, Some(_)) if !shape.has_columns() => {
                    let what = format!("{}: this index was not checked, as its text is in {name}", o.name);
                    return self.report.unverified(format!("{what}, which is no ordinary table"));
                }
                (None, None) if !shape.has_columns() => {
                    let what = format!("{}: SQLite cannot open it, as there is no table {name}", o.name);
                    return self.report.suspicious(what);
                }
                _ => {}
            }
        }
        let mut parts = [None; fts3::PARTS.len()];
        for (i, end) in fts3::PARTS.iter().enumerate().filter(|(i, _)| shape.needs(*i)) {
            let name = format!("{}{end}", v.name);
            let Some(part) = find(&name) else {
                self.report.error(|| format!("{}: there is no table {name}", o.name));
                continue;
            };
            if parse(part).is_none_or(|t| !shape.suits(i, &t)) {
                return self.report.not_understood(&o.name);
            }
            parts[i] = Some(part);
        }
        if (0..parts.len()).any(|i| shape.needs(i) && parts[i].is_none()) {
            return;
        }
        let roots = parts.map(|p| p.and_then(|p| self.root(p)));
        let other_root =
            other.as_ref().and_then(|t| t.1).filter(|_| !matches!(&table, Some(Some(t)) if t.without_rowid));
        let other_root = other_root.and_then(|t| self.root(t));
        if !self.sound.load(Relaxed) {
            return self.report.note(format!("{}: this index was not checked because of the errors above", o.name));
        }
        let unchecked = |why: &str| {
            self.report.unverified(format!("{}: the text was not compared with the index, as {why}", o.name));
        };
        let columns = match &table {
            Some(Some(t)) => shape.columns_of(t),
            _ => Ok(vec![]),
        };
        let mut source = match (&other, &table) {
            (None, _) if shape.content == fts3::Content::None => fts3::Source::Nowhere,
            (None, _) => fts3::Source::Own,
            (Some((name, ..)), Some(Some(t))) => match (&columns, other_root) {
                (Err(c), _) => {
                    self.report.error(|| format!("{}: there is no column {c} in {name}, which has its text", o.name));
                    fts3::Source::Unknown
                }
                (Ok(_), None) => {
                    let what = format!("{}: its text cannot be read, as {name} has no rowid", o.name);
                    self.report.error(|| what);
                    fts3::Source::Unknown
                }
                (Ok(_), _) if t.cols.iter().any(|c| c.name.eq_ignore_ascii_case("rowid")) => {
                    unchecked(&format!("{name} has a column with the name rowid"));
                    fts3::Source::Unknown
                }
                (Ok(c), Some(root)) => fts3::Source::Table(t, root, c),
            },
            (Some((name, _, Some(_))), _) => {
                unchecked(&format!("{name} is no ordinary table"));
                fts3::Source::Unknown
            }
            (Some((name, ..)), _) => {
                self.report.error(|| format!("{}: there is no table {name}, which should have its text", o.name));
                fts3::Source::Unknown
            }
        };
        match &shape.words {
            Err(words::Refused::BadOptions) => {
                let msg = "this index was not checked completely, as SQLite refuses the options of its tokenizer";
                self.report.suspicious(format!("{}: {msg}", o.name));
            }
            Err(words::Refused::Unknown(n)) => unchecked(&format!("SQLite does not have its tokenizer {n}")),
            Ok(_) => {}
        }
        if let Some(f) = &shape.uncompress {
            unchecked(&format!("it is compressed, and only {f}() of an application can read it"));
            source = fts3::Source::Unknown;
        }
        fts3::check(self.db, self.report, &o.name, &shape, source, roots);
    }

    fn foreign_keys<'o>(&self, tables: Vec<(&Object, &[&Object])>, kind: impl Fn(&str) -> Option<&'o str> + Sync) {
        let (enc, descending) = (self.db.encoding, self.db.descending());
        let read = |(o, indexes): &(&Object, &[&Object])| {
            let table = Table::parse(o.sql.as_deref()?, enc, descending)?;
            let unique = indexes.iter().filter_map(|i| table.index(i.sql.as_deref()?, enc, descending));
            let unique = unique.filter(|i| i.unique).collect();
            Some((
                o.name.to_ascii_lowercase(),
                keys::Source { order: table_order(&table), root: self.root(o)?, unique, table },
            ))
        };
        let tables: HashMap<_, _> = tables.par_iter().filter_map(read).collect();
        if !self.sound.load(Relaxed) {
            return self.report.note("the foreign keys were not checked because of the errors above".into());
        }
        keys::check(self.db, self.report, &tables, kind);
    }

    fn root(&self, o: &Object) -> Option<u32> {
        let r = u32::try_from(o.root).ok().filter(|&r| r > 1 && r <= self.db.pages);
        if r.is_none() {
            self.sound.store(false, Relaxed);
            self.report.error(|| format!("{}: invalid root page {}", o.name, o.root));
        }
        r
    }

    /// The definition must create exactly what its schema row describes. SQLite's check ignores much of this, such as
    /// the case. But it looks for exactly these texts when it drops something, or in `VACUUM`. If it does not find
    /// them, the row remains, and the database cannot be opened any more.
    fn same(&self, o: &Object, name: &str, table: &str) {
        let [kind, own, of] = o.stored.each_ref().map(|s| s.as_deref().unwrap_or("\0"));
        let named = match o.kind.as_str() {
            // It finds these by the other name.
            "table" | "view" => o.name.eq_ignore_ascii_case(name),
            "index" if o.sql.is_none() => own.eq_ignore_ascii_case(name),
            _ => own == name,
        };
        // For a trigger, it stores the name of the table as it was typed.
        let placed = if o.kind == "trigger" { of.eq_ignore_ascii_case(table) } else { of == table };
        // This one cannot be dropped, and VACUUM only looks whether it has exactly this name.
        let fits = if o.kind == "table" && name.eq_ignore_ascii_case(SEQUENCE) {
            own == SEQUENCE && of.eq_ignore_ascii_case(SEQUENCE)
        } else {
            kind == o.kind && named && placed
        };
        if !fits {
            self.report.error(|| format!("{}: schema entry does not match its definition", o.name));
        }
        // SQLite reads it in any case, but VACUUM looks for this, and leaves out the others without a word. It copies
        // virtual tables in another way, and makes a new sqlite_sequence.
        let made = kind == "index" || kind == "table" && o.root > 0 && own != SEQUENCE;
        if made && o.sql.as_ref().is_some_and(|s| !s.starts_with("CRE")) {
            self.report
                .error(|| format!("{}: the definition does not begin with CREATE; VACUUM would drop it", o.name));
        }
    }

    /// Structure only, for objects whose definition is not understood.
    fn structure(&self, o: &Object) -> u64 {
        let Some(root) = self.root(o) else { return 0 };
        let mut page = Vec::new();
        let is_rowid = self.db.read(root, &mut page).is_ok() && matches!(page[0], 5 | 13);
        let order = Order::default();
        let kind = if is_rowid { Kind::Rowid } else { Kind::Index(&order) };
        self.walk(&o.name, root, kind, &Nothing).rows
    }

    fn table(&self, o: &Object, indexes: &[&Object], numbers: bool) -> u64 {
        let enc = self.db.encoding;
        let desc_ok = self.db.descending();
        let table = o.sql.as_deref().and_then(|s| Table::parse(s, enc, desc_ok));
        let Some(table) = table else {
            self.report.not_understood(&o.name);
            indexes.par_iter().for_each(|i| {
                self.structure(i);
            });
            return self.structure(o);
        };
        self.same(o, &table.name, &table.name);
        // SQLite looks for this whenever a table gets another name, and when one with AUTOINCREMENT is dropped.
        if table.name.eq_ignore_ascii_case(SEQUENCE) && !table.cols.iter().any(|c| c.name.eq_ignore_ascii_case("name"))
        {
            self.report.error(|| format!("{}: it has no column name, so that no table can be renamed", o.name));
        }
        if table.autoincrement && !numbers {
            self.report.error(|| {
                format!("{}: AUTOINCREMENT needs the table sqlite_sequence(name,seq), which is missing", o.name)
            });
        }
        let mut plans = vec![];
        let mut automatic = vec![];
        for i in indexes {
            let def = match &i.sql {
                Some(s) => table.index(s, enc, desc_ok),
                None => automatic_index(&table, &i.name, &mut automatic),
            };
            match def {
                Some(def) => {
                    self.same(i, &def.name, &table.name);
                    if !def.table.eq_ignore_ascii_case(&table.name) {
                        self.report.error(|| format!("{}: it belongs to {}, not to {}", i.name, def.table, table.name));
                    }
                    plans.extend(self.root(i).map(|r| Plan::new(&i.name, r, &table, def, i.sql.is_none())));
                }
                None => {
                    if i.sql.is_some() {
                        self.report.not_understood(&i.name);
                    } else {
                        self.report.error(|| format!("{}: index for no constraint of {}", i.name, table.name));
                    }
                    self.structure(i);
                }
            }
        }
        for (n, c) in table.constraints.iter().enumerate() {
            if !(automatic.contains(&n) || table.without_rowid && c.primary) {
                self.report.error(|| format!("{}: automatic index {} is missing", table.name, n + 1));
            }
        }
        for f in &table.unknown_functions {
            self.report.unknown_function(&table.name, f);
        }
        let pk = table.primary().filter(|_| table.without_rowid);
        for c in table.cols.iter().map(|c| &c.coll).chain(pk.iter().flat_map(|c| &c.key).map(|k| &k.coll)) {
            if let Coll::Unknown(c) = c {
                self.report.unknown_collation(&table.name, c);
            }
        }
        for c in table.checks.iter().chain(table.cols.iter().filter_map(|c| c.expr.as_ref())) {
            if let Some(c) = c.unknown_collation() {
                self.report.unknown_collation(&table.name, c);
            }
        }
        let exprs = table.cols.iter().filter_map(|c| c.expr.as_ref()).chain(plans.iter().flat_map(Plan::exprs));
        let mut fails = [false; 2];
        for e in table.checks.iter().chain(exprs) {
            fails[0] |= e.misuses_rows();
            fails[1] |= e.always_fails(enc);
        }
        if fails[0] {
            self.report.suspicious(format!("{}: SQLite refuses one of the expressions", table.name));
        } else if fails[1] {
            self.report
                .unverified(format!("{}: SQLite could stop with an error at one of the expressions", table.name));
        }
        for p in &plans {
            let opaque = p.src.iter().filter_map(|s| if let Src::Opaque(e) = s { e.as_ref() } else { None });
            for e in p.exprs().chain(opaque) {
                if let Some(f) = e.unknown_function() {
                    self.report.unknown_function(&p.name, f);
                }
                if let Some(c) = e.unknown_collation() {
                    self.report.unknown_collation(&p.name, c);
                }
            }
            for (c, _) in &p.order.parts {
                if let Coll::Unknown(c) = c {
                    self.report.unknown_collation(&p.name, c);
                }
            }
        }
        let Some(root) = self.root(o) else {
            plans.par_iter().for_each(|p| {
                self.walk(&p.name, p.root, Kind::Index(&p.order), &Nothing);
            });
            return 0;
        };

        let scan =
            |p: &Plan, collect| self.walk(&p.name, p.root, Kind::Index(&p.order), &IndexVisit { plan: p, collect });
        // Conditions that cannot be computed need the entries of the index beforehand.
        let col_ok = |c: usize| table.cols[c].certain;
        let early = |p: &mut Plan| {
            p.filter.as_ref().filter(|f| !f.is_certain(&col_ok))?;
            let mut t = scan(p, true);
            p.entries = Some(std::mem::take(&mut t.acc.1).into_iter().collect());
            Some(t)
        };
        let early: Vec<_> = plans.par_iter_mut().map(early).collect();

        let typed = (0..table.cols.len()).filter_map(|c| Typed::new(&table, c)).collect();
        let failing = may_fail(&table);
        let virtuals = (0..table.cols.len())
            .filter(|&c| {
                let col = &table.cols[c];
                // If it has a type, SQLite computes the value to look at it.
                let typed = table.strict && col.strict_type != "ANY" || col.affinity != Affinity::Blob && failing[c];
                col.generated == Generated::Virtual && (col.not_null || typed)
            })
            .collect();
        let visit = TableVisit {
            table: &table,
            plans: &plans,
            report: self.report,
            enc,
            typed,
            needed: needed(&table, &plans),
            virtuals,
            unsure_check: AtomicBool::new(false),
            unsure_default: AtomicBool::new(false),
            unsure_virtual: AtomicBool::new(false),
        };
        let pk_order = table_order(&table);
        let table_kind = pk_order.as_ref().map_or(Kind::Rowid, Kind::Index);
        let (t, ix) = rayon::join(
            || self.walk(&table.name, root, table_kind, &visit),
            || {
                let rest = |(p, t): (_, Option<_>)| t.unwrap_or_else(|| scan(p, false));
                plans.par_iter().zip(early).map(rest).collect::<Vec<_>>()
            },
        );
        if visit.unsure_check.load(Relaxed) {
            self.report.unverified(format!("{}: some CHECK constraints were not verified", table.name));
        }
        if visit.unsure_default.load(Relaxed) {
            self.report.unverified(format!("{}: some default values were not verified", table.name));
        }
        if visit.unsure_virtual.load(Relaxed) {
            self.report.unverified(format!("{}: some values of virtual columns were not verified", table.name));
        }
        plans.par_iter_mut().zip(ix).zip(t.acc).for_each(|((p, i), mut rows)| {
            if !(t.ok && i.ok) {
                return;
            }
            if p.unsure.load(Relaxed) && p.entries.is_none() {
                p.entries = Some(self.entries(p));
                let v = Recount { table: &table, plan: p, enc };
                rows = Walk {
                    db: self.db,
                    name: "",
                    kind: table_kind,
                    report: &Report::default(),
                    visit: &v,
                    verify: false,
                }
                .run(root)
                .acc;
            }
            if p.lost.load(Relaxed) {
                self.report.unverified(format!("{}: contents not compared with the table", p.name));
                return;
            }
            if p.partial.load(Relaxed) {
                self.report.unverified(format!("{}: values of some expressions were not verified", p.name));
            }
            if p.unsure.load(Relaxed) {
                self.report
                    .unverified(format!("{}: condition not computed for some rows, which could be missing", p.name));
            }
            let (rows, entries) = (p.pick(rows.full, rows.stored), p.pick(i.acc.0.full, i.acc.0.stored));
            if rows != entries {
                self.locate(p, &table, root, rows, entries);
                if p.exprs().chain(table.cols.iter().filter_map(|c| c.expr.as_ref())).any(Expr::folds_case) {
                    icu(self.report, &p.name);
                }
            }
        });
        t.rows
    }

    fn entries(&self, p: &Plan) -> HashSet<u64> {
        // The structure is verified in the main scan; this one only collects.
        let visit = IndexVisit { plan: p, collect: true };
        let report = Report::default();
        Walk { db: self.db, name: &p.name, kind: Kind::Index(&p.order), report: &report, visit: &visit, verify: false }
            .run(p.root)
            .acc
            .1
            .into_iter()
            .collect()
    }

    fn locate(&self, p: &Plan, table: &Table, root: u32, rows: Sum, entries: Sum) {
        if rows.n != entries.n {
            self.report
                .error(|| format!("wrong # of entries in index {}: {} instead of {}", p.name, entries.n, rows.n));
        }
        let buckets: Vec<AtomicU64> = std::iter::repeat_with(AtomicU64::default).take(BUCKETS).collect();
        let pass = |collect| {
            let new = |table| Locate {
                plan: p,
                table,
                enc: self.db.encoding,
                buckets: &buckets,
                collect,
                found: Mutex::default(),
            };
            let (vt, vi) = (new(Some(table)), new(None));
            let order = table_order(table);
            let kind = order.as_ref().map_or(Kind::Rowid, Kind::Index);
            let quiet = Report::default();
            rayon::join(
                || Walk { db: self.db, name: "", kind, report: &quiet, visit: &vt, verify: false }.run(root),
                || {
                    Walk {
                        db: self.db,
                        name: "",
                        kind: Kind::Index(&p.order),
                        report: &quiet,
                        visit: &vi,
                        verify: false,
                    }
                    .run(p.root)
                },
            );
            let take = |v: Locate| v.found.into_inner().unwrap_or_else(|e| e.into_inner());
            (take(vt), take(vi))
        };
        pass(false);
        let (t, i) = pass(true);
        if t.len() >= MAX_LOCATED || i.len() >= MAX_LOCATED {
            self.report.error(|| format!("contents of index {} differ widely from the table", p.name));
            return;
        }
        let (mut missing, mut extra) = (0, 0);
        for (_, label) in t.iter().filter(|(h, _)| !i.contains_key(h)) {
            missing += 1;
            self.report.error(|| format!("{label} missing from index {}", p.name));
        }
        for (_, label) in i.iter().filter(|(h, _)| !t.contains_key(h)) {
            extra += 1;
            self.report.error(|| format!("entry {label} in index {} matches no row", p.name));
        }
        if missing + extra == 0 && rows.n == entries.n {
            self.report.error(|| format!("contents of index {} differ from the table", p.name));
        }
    }

    fn freelist(&self) {
        let db = self.db;
        let expected = db.field(36);
        let (mut page, mut count, mut ok) = (db.field(32), 0u32, true);
        let mut buf = Vec::new();
        while page != 0 {
            let r = (|| {
                db.claim(page)?;
                db.expect_ptr(page, PtrKind::Free, 0);
                db.read(page, &mut buf)?;
                count += 1;
                let n = be32(&buf, 4).unwrap_or(0) as usize;
                if n > db.usable / 4 - 2 {
                    return Err(format!("leaf count too big on page {page}"));
                }
                for i in 0..n {
                    let leaf = be32(&buf, 8 + 4 * i).unwrap_or(0);
                    db.claim(leaf)?;
                    db.expect_ptr(leaf, PtrKind::Free, 0);
                    count += 1;
                }
                Ok(be32(&buf, 0).unwrap_or(0))
            })();
            page = r.unwrap_or_else(|e: String| {
                self.report.error(|| format!("freelist: {e}"));
                ok = false;
                0
            });
        }
        if !ok {
            self.sound.store(false, Relaxed);
        } else if count != expected {
            self.report.error(|| format!("freelist: size is {count} but should be {expected}"));
        }
    }

    /// Every page must have been used, and pointer maps must agree with that use.
    fn pages(&self, max_root: i64) {
        let db = self.db;
        if db.auto_vacuum() {
            let stated = db.field(52);
            if i64::from(stated) != max_root {
                self.report.error(|| format!("max root page ({max_root}) disagrees with header ({stated})"));
            }
        } else if db.field(64) != 0 {
            self.report.error(|| "incremental vacuum enabled with a max root page of zero".into());
        }
        if !self.sound.load(Relaxed) {
            self.report.note("unused pages were not looked for because of the errors above".into());
            return;
        }
        let is_map = |p: u32| db.auto_vacuum() && db.ptrmap_for(p) == p;
        let mut unused: Option<(u32, u32)> = None;
        let flush = |r: Option<(u32, u32)>| match r {
            Some((a, b)) if a == b => self.report.error(|| format!("page {a}: never used")),
            Some((a, b)) => self.report.error(|| format!("pages {a} to {b}: never used")),
            None => {}
        };
        for p in 1..=db.pages {
            let used = db.is_claimed(p);
            if used && is_map(p) {
                self.report.error(|| format!("page {p}: pointer map page is in use as something else"));
            }
            if used || is_map(p) || p == db.pending_page() {
                continue;
            }
            match &mut unused {
                Some((_, b)) if *b + 1 == p => *b = p,
                _ => flush(unused.replace((p, p))),
            }
        }
        flush(unused);
        if !db.auto_vacuum() {
            return;
        }
        let maps: Vec<u32> = (2..=db.pages).filter(|&p| is_map(p)).collect();
        maps.par_iter().for_each(|&m| {
            let mut buf = Vec::new();
            if let Err(e) = db.read(m, &mut buf) {
                self.report.error(|| format!("pointer map: {e}"));
                return;
            }
            for (i, e) in buf[..db.usable].as_chunks::<5>().0.iter().enumerate() {
                let p = m + 1 + i as u32;
                if p > db.pages {
                    break;
                }
                let got = (e[0], be32(e, 1).unwrap_or(0));
                if let Some(want) = db.expected_ptr(p)
                    && want != got
                {
                    self.report.error(|| format!("bad pointer map entry for page {p}: expected {want:?}, got {got:?}"));
                }
            }
        });
    }
}

pub fn table_order(t: &Table) -> Option<Order> {
    let pk = t.primary().filter(|_| t.without_rowid)?;
    let before = pk.key.iter().filter_map(|k| {
        let c = &t.cols[k.col()?];
        Some((c.stored?, c.affinity == Affinity::Real))
    });
    Some(Order {
        parts: pk.key.iter().map(|k| (k.coll.clone(), k.desc)).collect(),
        unique: None,
        fields: None,
        more: true,
        most: t.cols.iter().all(|c| c.stored.is_none_or(|i| i < pk.key.len())).then_some(pk.key.len()),
        before: before.collect(),
    })
}

/// sqlite_autoindex_TABLE_N belongs to the Nth constraint.
fn automatic_index(t: &Table, name: &str, used: &mut Vec<usize>) -> Option<Index> {
    let n = name.rsplit_once('_')?.1.parse::<usize>().ok()?;
    if !name.eq_ignore_ascii_case(&format!("sqlite_autoindex_{}_{n}", t.name)) {
        return None;
    }
    let n = n.checked_sub(1)?;
    // The primary key of a table without rowid is the table itself.
    let c = t.constraints.get(n).filter(|c| !(t.without_rowid && c.primary))?;
    used.push(n);
    Some(Index { name: name.to_string(), table: t.name.clone(), key: c.key.clone(), unique: true, filter: None })
}
