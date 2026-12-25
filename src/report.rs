//! Thread-safe collection of findings.

use crate::value::raw_byte;
use std::collections::{BTreeSet, BinaryHeap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// The first ones in alphabetical order are kept, without letting a ruined file exhaust memory.
const KEEP: usize = 10_000;

/// Names come from the file: they must not end the line or control the terminal.
pub fn printable(msg: String) -> String {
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
    /// How many of these are about foreign keys.
    foreign: AtomicU64,
    errors: Mutex<BinaryHeap<String>>,
    notes: Mutex<BTreeSet<String>>,
    incomplete: AtomicBool,
    suspicious: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Report {
    pub fn error(&self, msg: impl FnOnce() -> String) {
        self.count.fetch_add(1, Relaxed);
        let msg = printable(msg());
        let mut kept = lock(&self.errors);
        if kept.len() < KEEP {
            kept.push(msg);
        } else if let Some(mut last) = kept.peek_mut().filter(|last| msg < **last) {
            *last = msg;
        }
    }

    /// Where a foreign key is violated.
    pub fn foreign(&self, msg: impl FnOnce() -> String) {
        self.foreign.fetch_add(1, Relaxed);
        self.error(msg);
    }

    pub fn foreign_keys(&self) -> u64 {
        self.foreign.load(Relaxed)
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

    /// The same where it could well be because of damage. Nobody should accept that without a closer look.
    pub fn suspicious(&self, msg: String) {
        self.suspicious.store(true, Relaxed);
        self.unverified(msg);
    }

    /// A definition that could not be read: damaged, or newer than this program.
    pub fn not_understood(&self, name: &str) {
        self.suspicious(format!("{name}: definition not understood; only the structure was checked"));
    }

    /// SQLite itself could not check this without the application that defines the function.
    pub fn unknown_function(&self, name: &str, function: &str) {
        self.unverified(format!(
            "{name}: uses {function}(), which is not a function of SQLite; not everything was checked"
        ));
    }

    pub fn virtual_table(&self, name: &str, module: &str) {
        let how = format!("that needs a program with the module {module}");
        self.unverified(format!("{name}: this virtual table was not checked, only the tables behind it; {how}"));
    }

    pub fn unknown_collation(&self, name: &str, collation: &str) {
        self.unverified(format!(
            "{name}: uses collation {collation}, which SQLite does not have; not everything was checked"
        ));
    }

    pub fn is_incomplete(&self) -> bool {
        self.incomplete.load(Relaxed)
    }

    pub fn is_suspicious(&self) -> bool {
        self.suspicious.load(Relaxed)
    }

    pub fn finish(self) -> (u64, Vec<String>, Vec<String>) {
        let e = self.errors.into_inner().unwrap_or_else(|e| e.into_inner()).into_sorted_vec();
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
            // In any order, the same ones are kept.
            (0..n).for_each(|i| r.error(|| format!("{:06}", (i * 7919 + 13) % n)));
            let (count, errors, notes) = r.finish();
            let first: Vec<_> = (0..n.min(KEEP)).map(|i| format!("{i:06}")).collect();
            assert_eq!((count, notes.len()), (n as u64, 0));
            assert!(errors == first);
        }
    }

    #[test]
    fn only_control_characters_are_replaced() {
        let show = |s: &str| printable(s.into());
        assert_eq!(show("\u{e9} \u{1f600}"), "\u{e9} \u{1f600}");
        assert_eq!(show("\u{e9}\n\u{1f600}\u{9b}"), "\u{e9}\\n\u{1f600}\\u{9b}");
        assert_eq!(printable(crate::value::schema_text(b"T\xe4\xc3\xa9")), "T\\xe4\u{e9}");
    }

    #[test]
    fn what_makes_it_incomplete() {
        let after = |f: fn(&Report)| {
            let r = Report::default();
            f(&r);
            assert!(r.is_incomplete() || !r.is_suspicious());
            (r.is_incomplete(), r.is_suspicious(), r.finish().2.join(";"))
        };
        assert_eq!(after(|r| r.note("hm".into())), (false, false, "hm".into()));
        assert_eq!(after(|r| r.unverified("hm".into())), (true, false, "hm".into()));
        assert_eq!(after(|r| r.suspicious("hm".into())), (true, true, "hm".into()));
        let (incomplete, suspicious, text) = after(|r| r.unknown_function("t", "f"));
        assert!(incomplete && !suspicious && text.starts_with("t: uses f(), "));
        let (incomplete, suspicious, text) = after(|r| r.unknown_collation("t", "c"));
        assert!(incomplete && !suspicious && text.starts_with("t: uses collation c, "));
        let (incomplete, suspicious, text) = after(|r| r.not_understood("t"));
        assert!(incomplete && suspicious && text.starts_with("t: definition not understood"));
    }
}
