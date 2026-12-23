//! Multi-core integrity checker for SQLite database files.

mod btree;
mod check;
mod expr;
#[cfg(test)]
mod grammar;
mod hash;
mod like;
mod pager;
mod query;
mod report;
mod schema;
mod sql;
mod value;

pub use check::Stats;
use std::path::Path;

pub struct Outcome {
    /// Sorted; at most 10,000 are kept.
    pub errors: Vec<String>,
    pub error_count: u64,
    /// What could not be verified, and other remarks.
    pub notes: Vec<String>,
    /// Something could not be verified, so finding no errors does not mean there are none.
    pub incomplete: bool,
    pub stats: Stats,
    pub pages: u32,
    /// Another process wrote to the database during the check.
    pub changed: bool,
}

/// Checks one database. `Err` means it could not be checked at all.
pub fn check_file(path: &Path) -> Result<Outcome, String> {
    let report = report::Report::default();
    let (stats, pages, changed) = match pager::Db::open(path)? {
        None => (Stats::default(), 0, false),
        Some(db) => (check::check(&db, &report), db.pages, db.changed()),
    };
    let incomplete = report.is_incomplete();
    let (error_count, errors, notes) = report.finish();
    Ok(Outcome { errors, error_count, notes, incomplete, stats, pages, changed })
}
