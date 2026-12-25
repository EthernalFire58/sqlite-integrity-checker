//! Multi-core integrity checker for SQLite database files.

mod btree;
mod check;
mod date;
mod expr;
mod fts3;
mod fts5;
mod func;
#[cfg(test)]
mod grammar;
mod hash;
mod json;
mod keys;
mod like;
mod lock;
mod pager;
mod query;
mod report;
mod rtree;
mod schema;
mod sql;
mod unicode;
mod value;
mod words;

pub use check::Stats;
pub use report::printable;
use std::path::Path;
use std::sync::OnceLock;

/// Room for expressions as high as SQLite allows, and more for builds without optimization.
const STACK: usize = if cfg!(debug_assertions) { 32 << 20 } else { 8 << 20 };

/// What the threads need together besides their stacks, at the least.
const ROOM: usize = 16 << 20;

/// More take longer to start than they could ever save.
pub const MAX_THREADS: usize = 1000;

static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();

/// Starts the threads, some for each core if `threads` is 0. Without this, the first check does it.
pub fn start(threads: usize) -> Result<(), String> {
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    // More threads than cores, as many of them wait for the disk.
    let mut n = if threads == 0 { cores.max((4 * cores).min(64)) } else { threads }.min(MAX_THREADS);
    loop {
        // Threads that fill the memory could not do anything.
        let mut room: Vec<u8> = vec![];
        let _ = room.try_reserve_exact(ROOM);
        let room = std::hint::black_box(room);
        let mut started = vec![];
        let pool = rayon::ThreadPoolBuilder::new().num_threads(n).stack_size(STACK).spawn_handler(|t| {
            started.push(std::thread::Builder::new().stack_size(STACK).spawn(|| t.run())?);
            Ok(())
        });
        let pool = pool.build();
        drop(room);
        let error = match pool {
            Ok(pool) => {
                // If they have been started already, those stay.
                let _ = POOL.set(pool);
                return Ok(());
            }
            Err(e) => e,
        };
        // Those that did start end now, and only then their memory is free again.
        started.into_iter().for_each(|t| drop(t.join()));
        // Where memory or the number of threads is limited, fewer will do.
        if threads > 0 || n == 1 {
            return Err(format!("cannot start {n} threads: {error}"));
        }
        n /= 2;
    }
}

pub struct Outcome {
    /// Sorted; at most 10,000 are kept.
    pub errors: Vec<String>,
    pub error_count: u64,
    /// How many of the errors are only about foreign keys.
    pub foreign_keys: u64,
    /// What could not be verified, and other remarks.
    pub notes: Vec<String>,
    /// Something could not be verified, so finding no errors does not mean there are none.
    pub incomplete: bool,
    /// Some of that is a sign of damage: a definition that could not be read, or a part of the file that is missing.
    pub suspicious: bool,
    pub stats: Stats,
    pub pages: u32,
    /// Another process wrote to the database during the check.
    pub changed: bool,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Options {
    /// Take the locks of a reader of SQLite during the check, on Linux and macOS. Others can read, and write to a
    /// write-ahead log. Anything else that writes has to wait. On Windows, others can only read, and none may have the
    /// database open for writing. If the lock is not available within 5 seconds, that is an error.
    pub lock: bool,
    /// Also look for rows whose foreign keys refer to missing rows, like `PRAGMA foreign_key_check`.
    pub foreign_keys: bool,
}

/// Checks one database. `Err` means it could not be checked at all.
///
/// Do not use this on a database that the same process has opened with SQLite: on Unix, a process that closes a file
/// loses all locks that SQLite holds there.
pub fn check_file(path: &Path) -> Result<Outcome, String> {
    check_file_with(path, Options::default())
}

/// Like [`check_file`], with options.
pub fn check_file_with(path: &Path, options: Options) -> Result<Outcome, String> {
    if POOL.get().is_none() {
        start(0)?;
    }
    // Not `install`: a caller that uses rayon, too, would begin more and more checks while it waits
    // for this one, until its stack is full.
    let (send, result) = std::sync::mpsc::channel();
    let path = path.to_path_buf();
    POOL.get().ok_or("no threads")?.spawn(move || {
        let _ = send.send(std::panic::catch_unwind(|| check_here(&path, options)));
    });
    match result.recv().map_err(|e| e.to_string())? {
        Ok(outcome) => outcome,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

fn check_here(path: &Path, options: Options) -> Result<Outcome, String> {
    let report = report::Report::default();
    let (stats, pages, changed) = match pager::Db::open(path, options.lock)? {
        None => (Stats::default(), 0, false),
        Some(db) => {
            if db.rolled_back() {
                report.note(
                    "a transaction was not finished; this is about the database after SQLite has undone it with the \
                     rollback journal next to it, so keep both files together"
                        .into(),
                );
            }
            (check::check(&db, &report, options.foreign_keys), db.pages, db.changed())
        }
    };
    let (incomplete, suspicious) = (report.is_incomplete(), report.is_suspicious());
    let foreign_keys = report.foreign_keys();
    let (error_count, errors, notes) = report.finish();
    Ok(Outcome { errors, error_count, foreign_keys, notes, incomplete, suspicious, stats, pages, changed })
}
