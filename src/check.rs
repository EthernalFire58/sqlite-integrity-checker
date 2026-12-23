//! Decides what to verify, and compares tables with their indexes.
//!
//! SQLite looks up every row in every index. Here both sides are scanned once, in any
//! order, and an order-independent sum of entry hashes is compared. Only when the sums
//! differ are further passes made, to find out which rows are affected.

use crate::btree::{Kind, Order, Tree, Visit, Walk};
use crate::hash::Hash;
use crate::pager::{Db, PtrKind};
use crate::report::Report;
use crate::schema::{Constraint, Default as ColDefault, Filter, Generated, Index, KeyPart, Table, virtual_table};
use crate::sql::Affinity;
use crate::value::{Coll, Encoding, Val, be32, text_to_number};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy, Default, PartialEq)]
struct Sum {
    n: u64,
    a: u64,
    b: u64,
}

impl Sum {
    fn add(&mut self, h: u64) {
        self.merge(Sum { n: 1, a: h, b: (h ^ (h >> 32)).wrapping_mul(h | 1) });
    }
    fn merge(&mut self, o: Sum) {
        self.n += o.n;
        self.a = self.a.wrapping_add(o.a);
        self.b = self.b.wrapping_add(o.b);
    }
}

/// Where the value of an index field comes from.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Src {
    Col(usize),
    Rowid,
    /// An expression or virtual column, which is not computed here.
    Opaque,
}

struct Plan {
    name: String,
    root: u32,
    order: Order,
    src: Vec<Src>,
    filter: Filter,
    /// Set when some row could not be evaluated with certainty.
    unsure: AtomicBool,
    /// Hashes of the entries, when the filter is not understood.
    entries: HashSet<u64>,
}

impl Plan {
    fn new(name: &str, root: u32, t: &Table, ix: Index, automatic: bool) -> Plan {
        let src = |k: &KeyPart| match k.col {
            Some(c) if t.cols[c].stored.is_some() || t.rowid_alias == Some(c) => Src::Col(c),
            _ => Src::Opaque,
        };
        let mut parts: Vec<_> = ix.key.iter().map(|k| (k.coll.clone(), k.desc)).collect();
        let mut srcs: Vec<_> = ix.key.iter().map(src).collect();
        match t.primary().filter(|_| t.without_rowid) {
            Some(pk) => {
                for k in &pk.key {
                    if !ix.key.iter().any(|o| o.col == k.col && o.coll == k.coll) {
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
            order: Order { unique: ix.unique.then_some(ix.key.len()), fields: Some(parts.len()), parts },
            src: srcs,
            filter: ix.filter,
            unsure: AtomicBool::new(false),
            entries: HashSet::new(),
        }
    }

    fn hash_entry(&self, rec: &[Val]) -> u64 {
        let mut h = Hash::new();
        for (s, v) in self.src.iter().zip(rec) {
            if *s != Src::Opaque {
                v.hash_into(&mut h);
            }
        }
        h.finish()
    }

    /// The hash of the entry this row should have, or `None` if it should have none.
    fn hash_row(&self, row: &Row) -> Option<u64> {
        let unsure = || {
            self.unsure.store(true, Relaxed);
            None
        };
        if let Filter::Where(p) = &self.filter {
            match p.eval(&|c| row.get(c), row.enc) {
                Ok(Some(true)) => {}
                Ok(_) => return None,
                Err(_) => return unsure(),
            }
        }
        let mut h = Hash::new();
        for s in &self.src {
            match s {
                Src::Col(c) => match row.get(*c) {
                    Some(v) => v.hash_into(&mut h),
                    None => return unsure(),
                },
                Src::Rowid => row.rowid.hash_into(&mut h),
                Src::Opaque => {}
            }
        }
        Some(h.finish())
    }
}

struct Row<'r> {
    table: &'r Table,
    rowid: Val<'r>,
    rec: &'r [Val<'r>],
    enc: Encoding,
}

impl Row<'_> {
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

    fn label(&self) -> String {
        match self.table.primary().filter(|_| self.table.without_rowid) {
            Some(pk) => {
                let show = |k: &KeyPart| self.get(k.col?).map(|v| v.display(self.enc));
                let v: Vec<_> = pk.key.iter().map(|k| show(k).unwrap_or_default()).collect();
                format!("row ({})", v.join(", "))
            }
            None => format!("row {}", self.rowid.display(self.enc)),
        }
    }
}

struct TableVisit<'a> {
    table: &'a Table,
    plans: &'a [Plan],
    report: &'a Report,
    enc: Encoding,
    typed: Vec<usize>,
    unsure_check: AtomicBool,
}

impl TableVisit<'_> {
    fn has_nul(&self, text: &[u8]) -> bool {
        self.enc.decode(text).contains(&0)
    }

    fn value_error(&self, col: usize, v: &Val) -> Option<String> {
        let c = &self.table.cols[col];
        if v.is_null() {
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
                self.report.note(format!("{}.{}: text with NUL characters was not verified", self.table.name, c.name));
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
    type Acc = Vec<Sum>;

    fn start(&self) -> Vec<Sum> {
        vec![Sum::default(); self.plans.len()]
    }

    fn row(&self, acc: &mut Vec<Sum>, rowid: i64, rec: &[Val]) {
        let row = Row { table: self.table, rowid: Val::Int(rowid), rec, enc: self.enc };
        for &c in &self.typed {
            if let Some(e) = row.get(c).and_then(|v| self.value_error(c, v)) {
                self.report.error(|| format!("{e} in {}.{} ({})", self.table.name, self.table.cols[c].name, row.label()));
            }
        }
        for p in self.table.checks.iter().flatten() {
            match p.eval(&|c| row.get(c), self.enc) {
                Ok(Some(false)) => {
                    self.report.error(|| format!("CHECK constraint failed in {} ({})", self.table.name, row.label()));
                }
                Ok(_) => {}
                Err(_) => self.unsure_check.store(true, Relaxed),
            }
        }
        for (sum, p) in acc.iter_mut().zip(self.plans) {
            if let Some(h) = p.hash_row(&row)
                && (!matches!(p.filter, Filter::Unsupported) || p.entries.contains(&h))
            {
                sum.add(h);
            }
        }
    }

    fn merge(&self, into: &mut Vec<Sum>, from: Vec<Sum>) {
        into.iter_mut().zip(from).for_each(|(a, b)| a.merge(b));
    }
}

struct IndexVisit<'a>(&'a Plan);

impl Visit for IndexVisit<'_> {
    type Acc = (Sum, Vec<u64>);

    fn start(&self) -> Self::Acc {
        Self::Acc::default()
    }
    fn row(&self, acc: &mut Self::Acc, _: i64, rec: &[Val]) {
        let h = self.0.hash_entry(rec);
        acc.0.add(h);
        if matches!(self.0.filter, Filter::Unsupported) {
            acc.1.push(h);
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
        let Some(h) = hash else { return };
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
    kind: String,
    name: String,
    table: String,
    root: i64,
    sql: Option<String>,
}

struct SchemaVisit<'a>(&'a Report, Encoding);

impl Visit for SchemaVisit<'_> {
    type Acc = Vec<Object>;
    fn start(&self) -> Vec<Object> {
        vec![]
    }
    fn row(&self, acc: &mut Vec<Object>, rowid: i64, rec: &[Val]) {
        let text = |i: usize| match rec.get(i) {
            Some(Val::Text(t)) => Some(String::from_utf8_lossy(&self.1.decode(t)).into_owned()),
            _ => None,
        };
        let root = match rec.get(3) {
            Some(Val::Int(i)) => *i,
            _ => 0,
        };
        match (text(0), text(1), text(2)) {
            (Some(kind), Some(name), Some(table)) => acc.push(Object { kind, name, table, root, sql: text(4) }),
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

pub fn check(db: &Db, report: &Report) -> Stats {
    Checker { db, report, sound: AtomicBool::new(true) }.run()
}

impl Checker<'_> {
    fn walk<V: Visit>(&self, name: &str, root: u32, kind: Kind, visit: &V) -> Tree<V::Acc> {
        let t = Walk { db: self.db, name, kind, report: self.report, visit, verify: true }.run(root);
        if !t.ok {
            self.sound.store(false, Relaxed);
        }
        t
    }

    fn run(&self) -> Stats {
        let schema = SchemaVisit(self.report, self.db.encoding);
        let objects = self.walk("sqlite_schema", 1, Kind::Rowid, &schema).acc;
        let lower = |s: &str| s.to_ascii_lowercase();
        let mut groups: HashMap<String, (Option<&Object>, Vec<&Object>)> = HashMap::new();
        let mut max_root = 1;
        for o in &objects {
            max_root = max_root.max(o.root);
            match o.kind.as_str() {
                "table" if o.root == 0 => {
                    match o.sql.as_deref().and_then(virtual_table) {
                        Some(n) => {
                            self.same(o, &n, &n);
                            self.report.note(format!(
                                "{}: virtual table; its shadow tables are checked, its own consistency is not",
                                o.name
                            ));
                        }
                        None => self.report.error(|| format!("{}: invalid schema entry", o.name)),
                    }
                }
                "table" => groups.entry(lower(&o.name)).or_default().0 = Some(o),
                "index" => groups.entry(lower(&o.table)).or_default().1.push(o),
                "view" | "trigger" => {}
                k => self.report.error(|| format!("{}: unknown schema object type '{k}'", o.name)),
            }
        }
        let stats = Mutex::new(Stats::default());
        rayon::join(
            || self.freelist(),
            || {
                groups.par_iter().for_each(|(_, (t, ix))| {
                    let rows = match t {
                        Some(t) => self.table(t, ix),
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
        self.pages(max_root);
        stats.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    fn root(&self, o: &Object) -> Option<u32> {
        let r = u32::try_from(o.root).ok().filter(|&r| r > 1 && r <= self.db.pages);
        if r.is_none() {
            self.sound.store(false, Relaxed);
            self.report.error(|| format!("{}: invalid root page {}", o.name, o.root));
        }
        r
    }

    /// The definition must create exactly what its schema row describes.
    fn same(&self, o: &Object, name: &str, table: &str) {
        if !(o.name.eq_ignore_ascii_case(name) && o.table.eq_ignore_ascii_case(table)) {
            self.report.error(|| format!("{}: schema entry does not match its definition", o.name));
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

    fn table(&self, o: &Object, indexes: &[&Object]) -> u64 {
        let enc = self.db.encoding;
        let desc_ok = self.db.field(44) >= 4;
        let table = o.sql.as_deref().and_then(|s| Table::parse(s, enc, desc_ok));
        let Some(table) = table else {
            self.report.not_understood(&o.name);
            indexes.par_iter().for_each(|i| {
                self.structure(i);
            });
            return self.structure(o);
        };
        self.same(o, &table.name, &table.name);
        let mut plans = vec![];
        let mut automatic = vec![];
        for i in indexes {
            let def = match &i.sql {
                Some(s) => table.index(s, enc, desc_ok),
                None => automatic_index(&table, &i.name, &mut automatic),
            };
            match def {
                Some(def) => {
                    self.same(i, &def.name, &def.table);
                    plans.extend(self.root(i).map(|r| Plan::new(&i.name, r, &table, def, i.sql.is_none())));
                }
                None => {
                    self.report.not_understood(&i.name);
                    self.structure(i);
                }
            }
        }
        for (n, c) in table.constraints.iter().enumerate() {
            if !(automatic.contains(&n) || table.without_rowid && c.primary) {
                self.report.error(|| format!("{}: automatic index {} is missing", table.name, n + 1));
            }
        }
        for p in &plans {
            if p.src.contains(&Src::Opaque) {
                self.report.note(format!("{}: values of expressions or virtual columns were not verified", p.name));
            }
            for (c, _) in &p.order.parts {
                if let Coll::Unknown(c) = c
                    && c != "expression"
                {
                    self.report.note(format!("{}: order not verified, unknown collation {c}", p.name));
                }
            }
        }
        if table.checks.iter().any(Option::is_none) {
            self.report.note(format!("{}: some CHECK constraints were not verified", table.name));
        }
        let Some(root) = self.root(o) else {
            plans.par_iter().for_each(|p| {
                self.walk(&p.name, p.root, Kind::Index(&p.order), &Nothing);
            });
            return 0;
        };

        // Indexes with a condition that is not understood must be read before the table.
        let scan = |p: &Plan| self.walk(&p.name, p.root, Kind::Index(&p.order), &IndexVisit(p));
        let early = |p: &&mut Plan| matches!(p.filter, Filter::Unsupported);
        plans.iter_mut().filter(early).par_bridge().for_each(|p| {
            // The structure is verified in the main scan; this one only collects.
            let v = IndexVisit(p);
            let w = Walk { db: self.db, name: &p.name, kind: Kind::Index(&p.order), report: &Report::default(), visit: &v, verify: false };
            let entries = w.run(p.root).acc.1.into_iter().collect();
            p.entries = entries;
        });

        let typed = (0..table.cols.len())
            .filter(|&c| {
                let col = &table.cols[c];
                let has_type = if table.strict { col.strict_type != "ANY" } else { col.affinity != Affinity::Blob };
                if col.generated == Generated::Virtual && (col.not_null || table.strict && has_type) {
                    self.report.note(format!("{}.{}: values of this virtual column were not verified", table.name, col.name));
                }
                col.stored.is_some() && table.rowid_alias != Some(c) && (col.not_null || has_type)
            })
            .collect();
        let visit = TableVisit { table: &table, plans: &plans, report: self.report, enc, typed, unsure_check: AtomicBool::new(false) };
        let pk_order = table.primary().filter(|_| table.without_rowid).map(table_order);
        let table_kind = pk_order.as_ref().map_or(Kind::Rowid, Kind::Index);
        let (t, ix) = rayon::join(
            || self.walk(&table.name, root, table_kind, &visit),
            || plans.par_iter().map(scan).collect::<Vec<_>>(),
        );
        if visit.unsure_check.load(Relaxed) {
            self.report.note(format!("{}: some CHECK constraints were not verified", table.name));
        }
        for ((p, i), rows) in plans.iter().zip(&ix).zip(&t.acc) {
            if !(t.ok && i.ok) {
                continue;
            }
            let entries = i.acc.0;
            if p.unsure.load(Relaxed) {
                self.report.note(format!("{}: contents not compared with the table", p.name));
            } else if matches!(p.filter, Filter::Unsupported) {
                self.report.note(format!("{}: condition not understood, so missing entries would go unnoticed", p.name));
                if rows.n != entries.n {
                    let extra = entries.n.saturating_sub(rows.n);
                    self.report.error(|| format!("{extra} entries in index {} do not match the table", p.name));
                }
            } else if *rows != entries {
                self.locate(p, &table, root, *rows, entries);
            }
        }
        t.rows
    }

    fn locate(&self, p: &Plan, table: &Table, root: u32, rows: Sum, entries: Sum) {
        if rows.n != entries.n {
            self.report.error(|| format!("wrong # of entries in index {}: {} instead of {}", p.name, entries.n, rows.n));
        }
        let buckets: Vec<AtomicU64> = std::iter::repeat_with(AtomicU64::default).take(BUCKETS).collect();
        let pass = |collect| {
            let new = |table| Locate { plan: p, table, enc: self.db.encoding, buckets: &buckets, collect, found: Mutex::default() };
            let (vt, vi) = (new(Some(table)), new(None));
            let order = table.primary().filter(|_| table.without_rowid).map(table_order);
            let kind = order.as_ref().map_or(Kind::Rowid, Kind::Index);
            let quiet = Report::default();
            rayon::join(
                || Walk { db: self.db, name: "", kind, report: &quiet, visit: &vt, verify: false }.run(root),
                || Walk { db: self.db, name: "", kind: Kind::Index(&p.order), report: &quiet, visit: &vi, verify: false }.run(p.root),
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

fn table_order(pk: &Constraint) -> Order {
    Order { parts: pk.key.iter().map(|k| (k.coll.clone(), k.desc)).collect(), unique: None, fields: None }
}

/// sqlite_autoindex_TABLE_N belongs to the Nth constraint.
fn automatic_index(t: &Table, name: &str, used: &mut Vec<usize>) -> Option<Index> {
    let (of, n) = name.strip_prefix("sqlite_autoindex_")?.rsplit_once('_')?;
    let n = n.parse::<usize>().ok().filter(|_| of.eq_ignore_ascii_case(&t.name))?.checked_sub(1)?;
    let c = t.constraints.get(n)?;
    used.push(n);
    Some(Index { name: name.to_string(), table: t.name.clone(), key: c.key.clone(), unique: true, filter: Filter::All })
}
