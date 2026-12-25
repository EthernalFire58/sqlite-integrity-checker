//! Foreign keys: finds the rows that `PRAGMA foreign_key_check` lists. SQLite does not count them as corruption, and
//! enforces them only for connections that ask for it.
//!
//! The keys of the other table are collected as hashes, so that no search in its index is needed for each row.

use crate::btree::{Kind, Order, Visit, Walk};
use crate::check::Row;
use crate::expr::{Affinity, Unsure, apply_affinity};
use crate::fts5::text;
use crate::hash::Hash;
use crate::pager::Db;
use crate::report::Report;
use crate::schema::{Foreign, Index, KeyPart, Table};
use crate::value::{Coll, Encoding, Val};
use rayon::prelude::*;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// How many rows to name for each foreign key.
const NAMED: usize = 100;

/// A table with its root page and those of its indexes that a foreign key could refer to.
pub struct Source {
    pub table: Table,
    pub root: u32,
    pub unique: Vec<Index>,
    /// For a table without rowid.
    pub order: Option<Order>,
}

/// What a foreign key refers to.
enum Parent<'a> {
    /// The number of the row.
    Rowid,
    /// These columns, in the order of the columns of the foreign key.
    Columns(Vec<(usize, &'a Coll)>),
}

impl Source {
    /// The same choice as in SQLite. `None` if nothing makes sure that there is only one such row.
    fn parent(&self, f: &Foreign) -> Option<Parent<'_>> {
        let t = &self.table;
        if let (Some(alias), 1) = (t.rowid_alias, f.from.len())
            && f.to.as_ref().is_none_or(|to| to[0].eq_ignore_ascii_case(&t.cols[alias].name))
        {
            return Some(Parent::Rowid);
        }
        let part = |k: &'_ KeyPart| k.col();
        let Some(names) = &f.to else {
            let key = &t.primary().filter(|c| c.key.len() == f.from.len())?.key;
            return key.iter().map(|k| Some((part(k)?, &k.coll))).collect::<Option<_>>().map(Parent::Columns);
        };
        // Every column of the index must be one of these.
        let suits = |key: &&[KeyPart]| {
            key.len() == names.len()
                && key.iter().all(|k| {
                    part(k).is_some_and(|c| {
                        t.cols[c].coll == k.coll && names.iter().any(|n| n.eq_ignore_ascii_case(&t.cols[c].name))
                    })
                })
        };
        let unique = self.unique.iter().filter(|i| i.unique && i.filter.is_none()).map(|i| &i.key[..]);
        t.constraints.iter().map(|c| &c.key[..]).chain(unique).find(suits)?;
        let column = |n: &String| {
            let c = t.cols.iter().position(|c| c.name.eq_ignore_ascii_case(n))?;
            Some((c, &t.cols[c].coll))
        };
        names.iter().map(column).collect::<Option<_>>().map(Parent::Columns)
    }
}

/// Adds a value so that those that count as equal add the same. `None` if only an application knows.
fn add(h: &mut Hash, v: &Val, coll: &Coll, enc: Encoding) -> Option<()> {
    let Val::Text(t) = v else {
        v.hash_into(h);
        return Some(());
    };
    match coll {
        Coll::Binary => h.bytes(3, t),
        Coll::NoCase => {
            let mut t = enc.decode(t).into_owned();
            let n = t.len();
            // What follows a NUL character only counts by its length.
            t.truncate(t.iter().position(|c| *c == 0).unwrap_or(n));
            t.make_ascii_lowercase();
            h.bytes(3, &t);
            h.int(3, n as u64);
        }
        Coll::Rtrim => {
            let t = enc.decode(t);
            h.bytes(3, &t[..t.iter().rposition(|c| *c != b' ').map_or(0, |i| i + 1)]);
        }
        Coll::Unknown(_) => return None,
    }
    Some(())
}

/// Which stored values are needed for these columns.
fn needed(t: &Table, columns: &[usize]) -> Vec<bool> {
    let mut out = vec![false; t.cols.len()];
    for &c in columns {
        match t.cols[c].stored {
            Some(i) => out[i] = true,
            // Computed from any of them.
            None => return vec![true; t.cols.len()],
        }
    }
    out
}

/// The keys of the other table.
enum Keys {
    /// Row numbers from the first one to the last one of each pair.
    Rows(Vec<(i64, i64)>),
    /// Hashes in order, and where those with the same first bits begin.
    Hashes(Vec<u64>, Vec<usize>),
}

impl Keys {
    fn rows(mut all: Vec<i64>) -> Keys {
        all.par_sort_unstable();
        let mut out: Vec<(i64, i64)> = vec![];
        for r in all {
            match out.last_mut() {
                Some(l) if l.1.checked_add(1) == Some(r) => l.1 = r,
                _ => out.push((r, r)),
            }
        }
        Keys::Rows(out)
    }

    fn hashes(mut all: Vec<u64>) -> Keys {
        all.par_sort_unstable();
        let bits = (all.len() / 4).max(1).ilog2();
        let starts = (0..=1usize << bits)
            .into_par_iter()
            .map(|i| all.partition_point(|h| u128::from(*h) < (i as u128) << (64 - bits)))
            .collect();
        Keys::Hashes(all, starts)
    }

    fn has_row(&self, row: i64) -> bool {
        let Keys::Rows(r) = self else { return false };
        r.get(r.partition_point(|r| r.1 < row)).is_some_and(|r| r.0 <= row)
    }

    fn has_hash(&self, h: u64) -> bool {
        let Keys::Hashes(all, starts) = self else { return false };
        let first = ((u128::from(h) * (starts.len() as u128 - 1)) >> 64) as usize;
        all[starts[first]..starts[first + 1]].binary_search(&h).is_ok()
    }
}

struct RowVisit;

impl Visit for RowVisit {
    type Acc = Vec<i64>;
    fn start(&self) -> Vec<i64> {
        vec![]
    }
    fn row(&self, acc: &mut Vec<i64>, rowid: i64, _: &[Val]) {
        acc.push(rowid);
    }
    fn merge(&self, into: &mut Vec<i64>, mut from: Vec<i64>) {
        into.append(&mut from);
    }
    fn needs(&self, _: usize) -> bool {
        false
    }
}

struct KeyVisit<'a> {
    table: &'a Table,
    key: &'a [(usize, &'a Coll)],
    enc: Encoding,
    needed: Vec<bool>,
    unsure: AtomicBool,
}

impl Visit for KeyVisit<'_> {
    type Acc = Vec<u64>;
    fn start(&self) -> Vec<u64> {
        vec![]
    }
    fn row(&self, acc: &mut Vec<u64>, rowid: i64, rec: &[Val]) {
        let row = Row::new(self.table, rowid, rec, self.enc);
        let mut h = Hash::new();
        for (c, coll) in self.key {
            match row.value(*c) {
                // No row can refer to this.
                Ok(v) if v.is_null() => return,
                Ok(v) if add(&mut h, &v, coll, self.enc).is_some() => {}
                _ => return self.unsure.store(true, Relaxed),
            }
        }
        acc.push(h.finish());
    }
    fn merge(&self, into: &mut Vec<u64>, mut from: Vec<u64>) {
        into.append(&mut from);
    }
    fn needs(&self, value: usize) -> bool {
        self.needed.get(value).is_none_or(|n| *n)
    }
}

/// One foreign key.
struct Link<'a> {
    from: &'a [usize],
    /// The other table, with its name if there is one, and its key.
    to: &'a str,
    parent: Option<(&'a Table, Parent<'a>)>,
    keys: Keys,
    /// The first ones.
    found: Mutex<BTreeSet<(i64, String)>>,
    count: AtomicU64,
    /// Whether some keys of the other table are not known.
    lost: bool,
    unsure: AtomicBool,
}

impl Link<'_> {
    /// Whether the row refers to one that is missing.
    fn is_broken(&self, row: &Row, enc: Encoding) -> Result<bool, Unsure> {
        let mut h = Hash::new();
        let mut missing = self.parent.is_none();
        let mut unsure = false;
        for (i, c) in self.from.iter().enumerate() {
            let v = match row.value(*c) {
                // With any NULL, nothing is missing.
                Ok(v) if v.is_null() => return Ok(false),
                Ok(v) => v,
                Err(Unsure) => {
                    unsure = true;
                    continue;
                }
            };
            match &self.parent {
                None => {}
                Some((_, Parent::Rowid)) => {
                    missing = match apply_affinity(v, Affinity::Numeric, enc) {
                        Ok(Val::Int(n)) => !self.keys.has_row(n),
                        Ok(Val::Real(0.0)) => !self.keys.has_row(0),
                        Ok(_) => true,
                        Err(Unsure) => {
                            unsure = true;
                            false
                        }
                    };
                }
                Some((t, Parent::Columns(key))) => {
                    let (c, coll) = &key[i];
                    // Like SQLite, without a difference between the kinds of numbers.
                    let affinity = t.cols[*c].affinity;
                    let affinity = if affinity.is_numeric() { Affinity::Numeric } else { affinity };
                    let v = match (&v, affinity) {
                        (Val::Real(_), Affinity::Text) => {
                            text(&v, enc).ok().map(|t| Val::Text(enc.encode(&String::from_utf8_lossy(&t)).into()))
                        }
                        _ => apply_affinity(v, affinity, enc).ok(),
                    };
                    let done = v.and_then(|v| add(&mut h, &v, coll, enc));
                    unsure |= done.is_none();
                }
            }
        }
        if unsure {
            return Err(Unsure);
        }
        Ok(match &self.parent {
            Some((_, Parent::Columns(_))) => !self.keys.has_hash(h.finish()),
            _ => missing,
        })
    }
}

struct LinkVisit<'a> {
    table: &'a Table,
    links: &'a [Link<'a>],
    enc: Encoding,
    needed: Vec<bool>,
}

impl Visit for LinkVisit<'_> {
    type Acc = ();
    fn start(&self) {}
    fn merge(&self, _: &mut (), _: ()) {}
    fn row(&self, _: &mut (), rowid: i64, rec: &[Val]) {
        let row = Row::new(self.table, rowid, rec, self.enc);
        for l in self.links {
            match l.is_broken(&row, self.enc) {
                Ok(false) => {}
                Ok(true) if l.lost => l.unsure.store(true, Relaxed),
                Ok(true) => {
                    l.count.fetch_add(1, Relaxed);
                    let mut found = l.found.lock().unwrap_or_else(|e| e.into_inner());
                    if found.len() < NAMED || found.last().is_some_and(|l| l.0 >= rowid) {
                        found.insert((rowid, row.label()));
                    }
                    if found.len() > NAMED {
                        found.pop_last();
                    }
                }
                Err(Unsure) => l.unsure.store(true, Relaxed),
            }
        }
    }
    fn needs(&self, value: usize) -> bool {
        self.needed.get(value).is_none_or(|n| *n)
    }
}

/// Checks all foreign keys of these tables, by their names in lower case. `kind` tells what else has a name, such as a
/// view, or a table whose definition was not understood.
pub fn check<'o>(
    db: &Db,
    report: &Report,
    tables: &HashMap<String, Source>,
    kind: impl Fn(&str) -> Option<&'o str> + Sync,
) {
    let quiet = Report::default();
    let enc = db.encoding;
    let children: Vec<&Source> = tables.values().filter(|s| !s.table.foreign.is_empty()).collect();
    children.par_iter().for_each(|child| {
        let t = &child.table;
        let show = |f: &Foreign| f.from.iter().map(|c| &t.cols[*c].name[..]).collect::<Vec<_>>().join(", ");
        let links = t.foreign.par_iter().filter_map(|f| {
            let name = f.table.to_ascii_lowercase();
            let source = tables.get(&name);
            let parent = source.and_then(|s| Some((&s.table, s.parent(f)?)));
            if source.is_none() && kind(&name) == Some("table") {
                let what = "whose definition was not understood";
                report.unverified(format!("{}: its foreign key to {} was not checked, {what}", t.name, f.table));
                return None;
            }
            if parent.is_none() && (source.is_some() || kind(&name).is_some()) {
                report.foreign(|| {
                    let what = "there is no PRIMARY KEY or UNIQUE index for the columns it refers to";
                    format!("{}: the foreign key ({}) does not suit {}, as {what}", t.name, show(f), f.table)
                });
                return None;
            }
            let mut unsure = false;
            let keys = match (&parent, source) {
                (Some((table, p)), Some(s)) => {
                    let kind = s.order.as_ref().map_or(Kind::Rowid, Kind::Index);
                    match p {
                        Parent::Rowid => Keys::rows(
                            Walk { db, name: "", kind, report: &quiet, visit: &RowVisit, verify: false }
                                .run(s.root)
                                .acc,
                        ),
                        Parent::Columns(key) => {
                            let columns: Vec<_> = key.iter().map(|k| k.0).collect();
                            let needed = needed(table, &columns);
                            let visit = KeyVisit { table, key, enc, needed, unsure: AtomicBool::new(false) };
                            let all =
                                Walk { db, name: "", kind, report: &quiet, visit: &visit, verify: false }.run(s.root);
                            unsure = visit.unsure.load(Relaxed);
                            Keys::hashes(all.acc)
                        }
                    }
                }
                _ => Keys::Rows(vec![]),
            };
            Some(Link {
                from: &f.from,
                to: &f.table,
                parent,
                keys,
                found: Mutex::default(),
                count: AtomicU64::new(0),
                lost: unsure,
                unsure: AtomicBool::new(false),
            })
        });
        let links: Vec<Link> = links.collect();
        let columns: Vec<_> = links.iter().flat_map(|l| l.from).copied().chain(primary(t)).collect();
        let visit = LinkVisit { table: t, links: &links, enc, needed: needed(t, &columns) };
        let kind = child.order.as_ref().map_or(Kind::Rowid, Kind::Index);
        Walk { db, name: "", kind, report: &quiet, visit: &visit, verify: false }.run(child.root);
        for l in &links {
            if l.unsure.load(Relaxed) {
                let what = "as some values depend on an application or on the version of SQLite";
                report.unverified(format!(
                    "{}: its foreign key to {} was not checked for all rows, {what}",
                    t.name, l.to
                ));
            }
            let n = l.count.load(Relaxed);
            let found = l.found.lock().unwrap_or_else(|e| e.into_inner());
            for (_, row) in found.iter() {
                report.foreign(|| format!("{}: {row} refers to a row that is missing in {}", t.name, l.to));
            }
            if n > found.len() as u64 {
                let more = n - found.len() as u64;
                report.foreign(|| format!("{}: {more} more rows refer to rows that are missing in {}", t.name, l.to));
            }
        }
    });
}

/// The columns that errors name.
fn primary(t: &Table) -> impl Iterator<Item = usize> + '_ {
    t.primary().filter(|_| t.without_rowid).into_iter().flat_map(|c| &c.key).filter_map(KeyPart::col)
}
