//! Thread-safe collection of findings.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Enough to print a stable, sorted selection without letting a ruined file exhaust memory.
const KEEP: u64 = 10_000;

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
            let msg = msg();
            lock(&self.errors).push(msg);
        }
    }

    /// Something that could not be verified, as opposed to something wrong.
    pub fn note(&self, msg: String) {
        lock(&self.notes).insert(msg);
    }

    /// A definition that could not be read: damaged, or newer than this program.
    pub fn not_understood(&self, name: &str) {
        self.incomplete.store(true, Relaxed);
        self.note(format!("{name}: definition not understood; only the structure was checked"));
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
