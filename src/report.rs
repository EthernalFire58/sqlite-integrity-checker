//! Thread-safe collection of findings.

use crate::value::raw_byte;
use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Enough to print a stable, sorted selection without letting a ruined file exhaust memory.
const KEEP: u64 = 10_000;

/// Names come from the file: they must not end the line or control the terminal.
fn printable(msg: String) -> String {
    if !msg.contains(|c: char| c.is_control() || raw_byte(c).is_some()) {
        return msg;
    }
    let show = |c: char| match raw_byte(c) {
        Some(b) => format!("\\x{b:02x}"),
        None if c.is_control() => c.escape_default().to_string(),
        None => c.into(),
    };
    msg.chars().map(show).collect()
}

#[derive(Default)]
pub struct Report {
    count: AtomicU64,
    errors: Mutex<Vec<String>>,
    notes: Mutex<BTreeSet<String>>,
    incomplete: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Report {
    pub fn error(&self, msg: impl FnOnce() -> String) {
        if self.count.fetch_add(1, Relaxed) < KEEP {
            let msg = printable(msg());
            lock(&self.errors).push(msg);
        }
    }

    /// Something worth knowing that does not affect the verdict.
    pub fn note(&self, msg: String) {
        lock(&self.notes).insert(printable(msg));
    }

    /// Something that SQLite would check but this program could not.
    pub fn unverified(&self, msg: String) {
        self.incomplete.store(true, Relaxed);
        self.note(msg);
    }

    /// A definition that could not be read: damaged, or newer than this program.
    pub fn not_understood(&self, name: &str) {
        self.unverified(format!("{name}: definition not understood; only the structure was checked"));
    }

    /// SQLite itself could not check this without the application that defines the function.
    pub fn unknown_function(&self, name: &str, function: &str) {
        self.unverified(format!(
            "{name}: uses {function}(), which is not a function of SQLite; not everything was checked"
        ));
    }

    pub fn unknown_collation(&self, name: &str, collation: &str) {
        self.unverified(format!(
            "{name}: uses collation {collation}, which SQLite does not have; not everything was checked"
        ));
    }

    pub fn is_incomplete(&self) -> bool {
        self.incomplete.load(Relaxed)
    }

    pub fn finish(self) -> (u64, Vec<String>, Vec<String>) {
        let mut e = self.errors.into_inner().unwrap_or_else(|e| e.into_inner());
        e.sort();
        let n = self.notes.into_inner().unwrap_or_else(|e| e.into_inner());
        (self.count.into_inner(), e, n.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_a_limited_number() {
        for n in [0, 1, KEEP - 1, KEEP, KEEP + 1, KEEP + 50] {
            let r = Report::default();
            (0..n).for_each(|i| r.error(|| i.to_string()));
            let (count, errors, notes) = r.finish();
            assert_eq!((count, errors.len() as u64, notes.len()), (n, n.min(KEEP), 0));
        }
    }

    #[test]
    fn what_makes_it_incomplete() {
        let after = |f: fn(&Report)| {
            let r = Report::default();
            f(&r);
            (r.is_incomplete(), r.finish().2.join(";"))
        };
        assert_eq!(after(|r| r.note("hm".into())), (false, "hm".into()));
        assert_eq!(after(|r| r.unverified("hm".into())), (true, "hm".into()));
        let (incomplete, text) = after(|r| r.unknown_function("t", "f"));
        assert!(incomplete && text.starts_with("t: uses f(), "));
        let (incomplete, text) = after(|r| r.unknown_collation("t", "c"));
        assert!(incomplete && text.starts_with("t: uses collation c, "));
        let (incomplete, text) = after(|r| r.not_understood("t"));
        assert!(incomplete && text.starts_with("t: definition not understood"));
    }
}
