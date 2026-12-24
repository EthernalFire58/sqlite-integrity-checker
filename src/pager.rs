//! Read-only page access to a database file, including committed WAL content.

use crate::lock;
use crate::value::{Encoding, be16, be32};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::SystemTime;

pub const PENDING_BYTE: u64 = 0x4000_0000;

/// Expected pointer-map entries (auto-vacuum databases only).
#[derive(Clone, Copy)]
pub enum PtrKind {
    Root = 1,
    Free = 2,
    OverflowFirst = 3,
    OverflowNext = 4,
    Btree = 5,
}

type Stamp = Option<(u64, Option<SystemTime>)>;

/// The write-ahead log, up to its last commit when it was opened.
struct Log {
    file: File,
    /// It changes when the log starts anew. Until then, others only add to it.
    start: [u8; 32],
    /// Where the latest version of each page is.
    frames: HashMap<u32, u64>,
}

pub struct Db {
    file: File,
    len: u64,
    wal: Option<Log>,
    path: PathBuf,
    /// Of the database and its journal.
    stamps: [Stamp; 2],
    /// The first bytes of the file, which most changes change.
    start: Vec<u8>,
    /// Whether the locks of SQLite keep others from writing.
    locked: bool,
    /// The locks of the database and of the log.
    _guards: [Option<lock::Guard>; 2],
    /// How many pages the header promises, if the file has fewer.
    pub promised: Option<u32>,
    /// The first page that was read, but is neither in the log nor completely in the file.
    missing: AtomicU32,
    pub page_size: usize,
    /// Page size minus the reserved bytes at the end of each page.
    pub usable: usize,
    pub pages: u32,
    pub header: Vec<u8>,
    pub encoding: Encoding,
    /// What the header says instead of an encoding, where SQLite does not take it for one.
    pub no_encoding: Option<u32>,
    seen: Vec<AtomicU8>,
    ptrs: Vec<AtomicU64>,
}

#[cfg(unix)]
fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}

#[cfg(windows)]
fn read_at(f: &File, mut buf: &mut [u8], mut off: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = std::os::windows::fs::FileExt::seek_read(f, buf, off)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

/// Opens a file that belongs to the database, if it exists.
fn open_sibling(p: &Path, suffix: &str) -> Result<Option<File>, String> {
    // It may hold changes that belong to the database.
    let cannot = |e: &dyn std::fmt::Display| Err(format!("cannot open the {suffix} file next to this one: {e}"));
    let p = sibling(p, suffix);
    match std::fs::metadata(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return cannot(&e),
        // Opening a pipe would wait for someone to write to it.
        Ok(m) if !m.is_file() => return cannot(&"not a regular file"),
        Ok(_) => {}
    }
    if cfg!(unix) && p.is_symlink() {
        return cannot(&"SQLite does not follow symbolic links here");
    }
    match File::open(&p) {
        Ok(f) => Ok(Some(f)),
        Err(e) => cannot(&e),
    }
}

fn sibling(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

fn stamps(p: &Path) -> [Stamp; 2] {
    [p, &sibling(p, "-journal")].map(|f| std::fs::metadata(f).ok().map(|m| (m.len(), m.modified().ok())))
}

fn valid_page_size(n: usize) -> bool {
    n.is_power_of_two() && (512..=65536).contains(&n)
}

struct Wal {
    log: Log,
    page_size: usize,
    pages: u32,
}

/// What the index of the log says while others use it.
struct Index {
    /// Those that belong to finished transactions.
    frames: u32,
    salt: [u8; 8],
}

/// `None` if the index is not ready, or is being written just now.
fn read_index(f: &File) -> Option<Index> {
    let mut b = [0; 96];
    read_at(f, &mut b, 0).ok()?;
    let (one, two) = b.split_at(48);
    let word = |i: usize| one.get(i..i + 4)?.try_into().ok().map(u32::from_ne_bytes);
    let sum = checksum(&one[..40], (0, 0), cfg!(target_endian = "big"));
    let good = one == two && one[12] != 0 && (word(40)?, word(44)?) == sum;
    good.then_some(Index { frames: word(16)?, salt: one[32..40].try_into().ok()? })
}

fn checksum(b: &[u8], mut s: (u32, u32), big: bool) -> (u32, u32) {
    for c in b.as_chunks::<8>().0 {
        let (x, y) = ([c[0], c[1], c[2], c[3]], [c[4], c[5], c[6], c[7]]);
        let (x, y) = if big {
            (u32::from_be_bytes(x), u32::from_be_bytes(y))
        } else {
            (u32::from_le_bytes(x), u32::from_le_bytes(y))
        };
        s.0 = s.0.wrapping_add(x).wrapping_add(s.1);
        s.1 = s.1.wrapping_add(y).wrapping_add(s.0);
    }
    s
}

/// The log as those see it who use it. Whoever starts it anew says so in the index first, and only then writes to the
/// log. Until then, what is there looks valid, but can be overwritten at any time.
fn read_wal_in_use(path: &Path, index: &Index) -> Result<Option<Wal>, String> {
    if index.frames == 0 {
        return Ok(None);
    }
    match read_wal(path, index.frames)? {
        Some((w, n)) if n == index.frames && w.log.start[16..24] == index.salt => Ok(Some(w)),
        _ => Err("the write-ahead log is damaged: it does not have what its index says".into()),
    }
}

/// Reads the WAL up to the last commit whose checksums are intact, as SQLite's recovery does, but not more than `most`
/// frames. Also returns how many there are up to that commit.
fn read_wal(path: &Path, most: u32) -> Result<Option<(Wal, u32)>, String> {
    let Some(file) = open_sibling(path, "-wal")? else { return Ok(None) };
    let err = |e: std::io::Error| format!("cannot read the write-ahead log: {e}");
    let len = file.metadata().map_err(err)?.len();
    let mut hdr = [0u8; 32];
    if len < 32 {
        return Ok(None);
    }
    read_at(&file, &mut hdr, 0).map_err(err)?;
    let word = |b: &[u8], i: usize| be32(b, i).unwrap_or(0);
    let magic = word(&hdr, 0);
    let page_size = word(&hdr, 8) as usize;
    if magic & !1 != 0x377f_0682 || !valid_page_size(page_size) {
        return Ok(None);
    }
    let big = magic & 1 == 1;
    let sum = |b: &[u8], s| checksum(b, s, big);
    let mut ck = sum(&hdr[..24], (0, 0));
    if ck != (word(&hdr, 24), word(&hdr, 28)) {
        return Ok(None);
    }
    if word(&hdr, 4) != 3_007_000 {
        return Err("unsupported write-ahead log version".into());
    }
    let (mut frames, mut pending, mut pages) = (HashMap::new(), Vec::new(), 0);
    let mut buf = vec![0u8; 24 + page_size];
    let mut off = 32u64;
    let mut last = 0;
    for n in 1..=most {
        if off + buf.len() as u64 > len {
            break;
        }
        read_at(&file, &mut buf, off).map_err(err)?;
        let pgno = word(&buf, 0);
        if pgno == 0 || buf[8..16] != hdr[16..24] {
            break;
        }
        ck = sum(&buf[24..], sum(&buf[..8], ck));
        if ck != (word(&buf, 16), word(&buf, 20)) {
            break;
        }
        pending.push((pgno, off + 24));
        let commit = word(&buf, 4);
        if commit != 0 {
            frames.extend(pending.drain(..));
            pages = commit;
            last = n;
        }
        off += buf.len() as u64;
    }
    if pages == 0 {
        return Ok(None);
    }
    frames.retain(|&p, _| p <= pages);
    Ok(Some((Wal { log: Log { file, start: hdr, frames }, page_size, pages }, last)))
}

/// A journal with a valid header means a crashed transaction that SQLite would roll back.
fn has_hot_journal(path: &Path) -> Result<bool, String> {
    let Some(f) = open_sibling(path, "-journal")? else { return Ok(false) };
    let mut b = [0u8; 8];
    match read_at(&f, &mut b, 0) {
        Ok(()) => Ok(b == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(format!("cannot read the rollback journal: {e}")),
    }
}

/// As many as there are, up to the size of the header.
fn first_bytes(f: &File, len: u64) -> std::io::Result<Vec<u8>> {
    let mut b = vec![0; len.min(100) as usize];
    read_at(f, &mut b, 0)?;
    Ok(b)
}

impl Db {
    /// `Ok(None)` for an empty file, which is a valid empty database.
    pub fn open(path: &Path, locked: bool) -> Result<Option<Db>, String> {
        // The log and the journal are next to the file itself, not next to links to it. On Windows, SQLite
        // does not follow links.
        let path = &if cfg!(unix) { path.canonicalize().map_err(|e| e.to_string())? } else { path.to_path_buf() };
        let mut stamps = stamps(path);
        // Before it is opened, as opening a pipe would wait for someone to write to it.
        if !std::fs::metadata(path).map_err(|e| e.to_string())?.is_file() {
            return Err("not a regular file".into());
        }
        let file = File::open(path).map_err(|e| e.to_string())?;
        let mut guard = None;
        let mut index = None;
        if locked {
            guard = Some(lock::shared(&file)?);
            if let Some(f) = open_sibling(path, "-shm")? {
                index = lock::log(f, read_index)?;
            }
            stamps = self::stamps(path);
        }
        let meta = file.metadata().map_err(|e| e.to_string())?;
        let mut hot = has_hot_journal(path)?;
        // Whoever is writing to the journal has not yet written to the database, and has to wait now.
        for _ in 0..3 {
            if !(hot && locked) {
                break;
            }
            if lock::is_reserved(&file)? {
                hot = false;
            } else {
                // Perhaps it was finished just now.
                std::thread::sleep(std::time::Duration::from_millis(10));
                hot = has_hot_journal(path)?;
            }
        }
        if hot {
            return Err("there is a rollback journal next to this file, probably of an unfinished transaction; \
                        open the database with SQLite once so that it can recover"
                .into());
        }
        let wal = match &index {
            Some((_, i)) => read_wal_in_use(path, i)?,
            None => read_wal(path, u32::MAX)?.map(|(w, _)| w),
        };
        // Like SQLite, treat a single byte as nothing: some systems need it for locking.
        if meta.len() <= 1 {
            return match wal {
                None => Ok(None),
                Some(_) => {
                    Err("the file is empty, but the write-ahead log next to it is not; SQLite would delete that \
                                log, so make a copy of it before you open the database"
                        .into())
                }
            };
        }
        const SHORT: &str = "file is too short to be a database";
        let mut header = vec![0u8; 100];
        let start = first_bytes(&file, meta.len()).map_err(|_| SHORT)?;
        match wal.as_ref().and_then(|w| w.log.frames.get(&1).map(|&o| (w, o))) {
            Some((w, off)) => read_at(&w.log.file, &mut header, off).map_err(|_| SHORT)?,
            None => header.copy_from_slice(start.get(..100).ok_or(SHORT)?),
        }
        if !header.starts_with(b"SQLite format 3\0") {
            return Err("not a SQLite database (or it is encrypted)".into());
        }
        let page_size = match be16(&header, 16) {
            Some(1) => 65536,
            n => n.unwrap_or(0),
        };
        let usable = page_size.saturating_sub(usize::from(header[20]));
        if !valid_page_size(page_size) || usable < 480 {
            return Err("invalid page size in the header".into());
        }
        if header[19] > 2 {
            return Err("written by a newer, incompatible SQLite version".into());
        }
        if header[21..24] != [64, 32, 32] {
            return Err("invalid payload fractions in the header".into());
        }
        if wal.as_ref().is_some_and(|w| w.page_size != page_size) {
            return Err("write-ahead log and database disagree on the page size".into());
        }
        // SQLite looks at two bits only.
        let encoding = match header[59] & 3 {
            2 => Encoding::Utf16le,
            3 => Encoding::Utf16be,
            _ => Encoding::Utf8,
        };
        // One byte is what SQLite looks at.
        if header[47] > 4 {
            return Err("unsupported schema format in the header".into());
        }
        let on_disk = match &wal {
            Some(w) => w.pages,
            None => u32::try_from(meta.len().div_ceil(page_size as u64)).map_err(|_| "file is too large")?,
        };
        let field = |at| be32(&header, at).unwrap_or(0);
        let in_header = field(28);
        let in_header = if in_header != 0 && field(24) == field(92) { in_header } else { on_disk };
        let pages = in_header.min(on_disk);
        // Each missing page takes memory here, and the number is easily damaged.
        let there =
            (meta.len() / page_size as u64).saturating_add(wal.as_ref().map_or(0, |w| w.log.frames.len() as u64));
        if u64::from(pages) > there.saturating_add(1 << 20) {
            return Err(format!("the write-ahead log says there are {pages} pages, but there are only {there}"));
        }
        let auto_vacuum = field(52) != 0;
        let slots = pages as usize + 1;
        Ok(Some(Db {
            file,
            len: meta.len(),
            wal: wal.map(|w| w.log),
            path: path.to_path_buf(),
            stamps,
            start,
            locked,
            _guards: [guard, index.map(|(g, _)| g)],
            promised: (in_header > pages).then_some(in_header),
            missing: AtomicU32::new(u32::MAX),
            page_size,
            usable,
            pages,
            encoding,
            // Without any table, it can be 0.
            no_encoding: Some(field(56)).filter(|e| *e != 0 && e % 4 == 0),
            seen: std::iter::repeat_with(AtomicU8::default).take(slots).collect(),
            ptrs: std::iter::repeat_with(AtomicU64::default).take(if auto_vacuum { slots } else { 0 }).collect(),
            header,
        }))
    }

    pub fn field(&self, at: usize) -> u32 {
        be32(&self.header, at).unwrap_or(0)
    }

    /// True if another process modified the database since `open`. What was added to the log since then makes no
    /// difference, as nobody reads that here.
    pub fn changed(&self) -> bool {
        let [file, journal] = stamps(&self.path);
        let mut start = [0; 32];
        file != self.stamps[0]
            || !self.locked && journal != self.stamps[1]
            || first_bytes(&self.file, self.len).ok().as_ref() != Some(&self.start)
            || self.wal.as_ref().is_some_and(|w| read_at(&w.file, &mut start, 0).is_err() || start != w.start)
    }

    /// The first page that was needed, but is neither in the log nor completely in the file. SQLite does
    /// not write unused pages to the log.
    pub fn missing(&self) -> Option<u32> {
        Some(self.missing.load(Relaxed)).filter(|&p| p != u32::MAX)
    }

    /// Whether indexes honour DESC, which the oldest format ignores.
    pub fn descending(&self) -> bool {
        self.header[47] >= 4
    }

    pub fn auto_vacuum(&self) -> bool {
        !self.ptrs.is_empty()
    }

    pub fn read(&self, page: u32, buf: &mut Vec<u8>) -> Result<(), String> {
        self.read_run(page, 1, buf)
    }

    /// Whether `read_run` may span several pages: with a log, neighbours can live elsewhere.
    pub fn can_batch(&self) -> bool {
        self.wal.is_none()
    }

    /// Reads `n` consecutive pages.
    pub fn read_run(&self, page: u32, n: u32, buf: &mut Vec<u8>) -> Result<(), String> {
        if page == 0 || n == 0 || page.checked_add(n - 1).is_none_or(|last| last > self.pages) {
            return Err(format!("invalid page number {page}"));
        }
        debug_assert!(n == 1 || self.can_batch());
        buf.resize(self.page_size * n as usize, 0);
        let in_wal = self.wal.as_ref().and_then(|w| w.frames.get(&page).map(|&o| (&w.file, o)));
        let (f, off) = in_wal.unwrap_or((&self.file, u64::from(page - 1) * self.page_size as u64));
        let left = if in_wal.is_none() { self.len.saturating_sub(off) } else { u64::MAX };
        let here = usize::try_from(left).map_or(buf.len(), |n| n.min(buf.len()));
        if here < buf.len() {
            buf[here..].fill(0);
            self.missing.fetch_min(page + (here / self.page_size) as u32, Relaxed);
        }
        read_at(f, &mut buf[..here], off).map_err(|e| format!("cannot read page {page}: {e}"))
    }

    /// Records that a page is in use; each page may be used once.
    pub fn claim(&self, page: u32) -> Result<(), String> {
        if page == 0 || page > self.pages {
            return Err(format!("invalid page number {page}"));
        }
        if page == self.pending_page() {
            return Err(format!("page {page} is the reserved lock page"));
        }
        if self.seen[page as usize].swap(1, Relaxed) != 0 {
            return Err(format!("2nd reference to page {page}"));
        }
        Ok(())
    }

    pub fn is_claimed(&self, page: u32) -> bool {
        self.seen[page as usize].load(Relaxed) != 0
    }

    pub fn expect_ptr(&self, page: u32, kind: PtrKind, parent: u32) {
        if let Some(p) = self.ptrs.get(page as usize) {
            p.store((kind as u64) << 32 | u64::from(parent), Relaxed);
        }
    }

    pub fn expected_ptr(&self, page: u32) -> Option<(u8, u32)> {
        let v = self.ptrs.get(page as usize)?.load(Relaxed);
        (v != 0).then_some(((v >> 32) as u8, v as u32))
    }

    pub fn pending_page(&self) -> u32 {
        (PENDING_BYTE / self.page_size as u64) as u32 + 1
    }

    /// The pointer-map page that covers `page`.
    pub fn ptrmap_for(&self, page: u32) -> u32 {
        if page < 2 {
            return 0;
        }
        let span = (self.usable / 5) as u32 + 1;
        let p = (page - 2) / span * span + 2;
        if p == self.pending_page() { p + 1 } else { p }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Folder {
            let dir = std::env::temp_dir().join(format!("parcheck-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }
        fn db(&self) -> PathBuf {
            self.0.join("a.db")
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn page_sizes() {
        let valid: Vec<usize> = (0..200_000).filter(|&n| valid_page_size(n)).collect();
        assert_eq!(valid, [512, 1024, 2048, 4096, 8192, 16384, 32768, 65536]);
    }

    /// Whatever another program does to the database or its journal is noticed.
    #[test]
    fn notices_changes() {
        let dir = Folder::new("changes");
        let path = dir.db();
        rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE t(a)").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let open = || Db::open(&path, false).unwrap().unwrap();
        let later = |f: &Path| {
            let later = SystemTime::now() + std::time::Duration::from_secs(60);
            File::options().write(true).open(f).unwrap().set_modified(later).unwrap();
        };
        for name in ["a.db", "a.db-journal"] {
            let f = dir.0.join(name);
            // A new length.
            let db = open();
            assert!(!db.changed());
            std::fs::write(&f, [&bytes[..], b"more"].concat()).unwrap();
            assert!(db.changed(), "{name}");
            // The same length, but a new time.
            std::fs::write(&f, &bytes).unwrap();
            let db = open();
            assert!(!db.changed());
            later(&f);
            assert!(db.changed(), "{name}");
            if name != "a.db" {
                let db = open();
                std::fs::remove_file(&f).unwrap();
                assert!(db.changed(), "{name}");
            }
        }
        // The same length and time, but another number of changes in the header.
        let db = open();
        let time = std::fs::metadata(&path).unwrap().modified().unwrap();
        let mut other = bytes.clone();
        other[27] ^= 1;
        std::fs::write(&path, &other).unwrap();
        File::options().write(true).open(&path).unwrap().set_modified(time).unwrap();
        assert_eq!(stamps(&path), db.stamps);
        assert!(db.changed());
    }

    /// Another program that uses SQLite. In the same process, some locks would have no effect.
    struct Other(std::process::Child, std::io::BufReader<std::process::ChildStdout>);

    impl Other {
        fn new(db: &Path) -> Other {
            use std::process::{Command, Stdio};
            let mut c = Command::new(std::env::current_exe().unwrap());
            c.args(["--exact", "pager::tests::other_program", "--nocapture"]).env("OTHER_PROGRAM", db);
            let mut c = c.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
            let out = std::io::BufReader::new(c.stdout.take().unwrap());
            Other(c, out)
        }

        /// The first value of the result, "" if there is none, or the error.
        fn run(&mut self, sql: &str) -> String {
            use std::io::{BufRead, Write};
            writeln!(self.0.stdin.as_mut().unwrap(), "{sql}").unwrap();
            loop {
                let mut line = String::new();
                assert!(self.1.read_line(&mut line).unwrap() > 0, "it ended at {sql}");
                // The test framework writes something, too.
                if let Some((_, answer)) = line.split_once("answer: ") {
                    return answer.trim_end().into();
                }
            }
        }
    }

    impl Drop for Other {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.wait();
        }
    }

    /// Only does something if it is started by [`Other`].
    #[test]
    fn other_program() {
        let Some(path) = std::env::var_os("OTHER_PROGRAM") else { return };
        let c = rusqlite::Connection::open(path).unwrap();
        c.busy_timeout(std::time::Duration::ZERO).unwrap();
        for sql in std::io::stdin().lines() {
            let result = c.prepare(&sql.unwrap()).and_then(|mut q| {
                let mut rows = q.query([])?;
                let first = rows.next()?.map(|r| r.get::<_, rusqlite::types::Value>(0)).transpose()?;
                while rows.next()?.is_some() {}
                Ok(first)
            });
            println!(
                "answer: {}",
                match result {
                    Ok(None) => String::new(),
                    Ok(Some(rusqlite::types::Value::Integer(i))) => i.to_string(),
                    Ok(Some(v)) => format!("{v:?}"),
                    Err(e) => e.to_string(),
                }
            );
        }
    }

    const MANY: &str = "INSERT INTO t WITH n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 5000) SELECT x, 'abc' || x FROM n";
    const LOCKED: &str = "database is locked";

    /// The number of rows, if everything is right.
    fn rows(db: &Db) -> u64 {
        let report = crate::report::Report::default();
        let rows = crate::check::check(db, &report).rows;
        let (_, errors, notes) = report.finish();
        assert!(errors.is_empty() && notes.is_empty(), "{errors:?} {notes:?}");
        rows
    }

    /// What a program that is just being started has of the locked files. It must not keep the locks.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn copies(db: &Db) -> [Option<File>; 2] {
        db._guards.each_ref().map(|g| g.as_ref().map(|g| g.0.try_clone().unwrap()))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn lock_without_log() {
        let dir = Folder::new("lock");
        let mut other = Other::new(&dir.db());
        assert_eq!(other.run("CREATE TABLE t(a, b UNIQUE)"), "");
        assert_eq!(other.run("INSERT INTO t VALUES (1, 'x')"), "");
        // Without the lock, others can write, which is noticed.
        let db = Db::open(&dir.db(), false).unwrap().unwrap();
        assert_eq!(other.run("DELETE FROM t"), "");
        assert!(db.changed());
        drop(db);

        let db = Db::open(&dir.db(), true).unwrap().unwrap();
        for _ in 0..2 {
            assert_eq!(other.run("SELECT count(*) FROM t"), "0");
            assert_eq!(other.run(MANY), LOCKED);
            assert_eq!(other.run("PRAGMA journal_mode = WAL"), LOCKED);
        }
        // This one remains in the journal, until it cannot go on.
        assert_eq!(other.run("BEGIN IMMEDIATE"), "");
        assert_eq!(other.run("INSERT INTO t VALUES (2, 'y')"), "");
        assert_eq!(other.run("COMMIT"), LOCKED);
        assert!(dir.0.join("a.db-journal").exists());
        assert!(!db.changed() && rows(&db) == 0);
        let copies = copies(&db);
        assert!(copies[0].is_some() && copies[1].is_none());
        drop(db);
        // It is waiting for its turn, so it comes first.
        let e = Db::open(&dir.db(), true).err().unwrap();
        assert_eq!(e, "another program has locked the database");
        assert_eq!(other.run("COMMIT"), "");
        drop(copies);

        // While someone writes a transaction, the database can be checked with the lock, but not without: the journal
        // looks like that of a crashed program. Usually, SQLite completes its header later.
        assert_eq!(other.run("PRAGMA synchronous = OFF"), "");
        assert_eq!(other.run("BEGIN IMMEDIATE"), "");
        assert_eq!(other.run("INSERT INTO t VALUES (3, 'z')"), "");
        assert!(Db::open(&dir.db(), false).is_err_and(|e| e.contains("rollback journal")));
        let db = Db::open(&dir.db(), true).unwrap().unwrap();
        assert!(!db.changed() && rows(&db) == 1);
        // What remains of an unfinished transaction is another matter.
        let journal = std::fs::read(dir.0.join("a.db-journal")).unwrap();
        let mut copy = std::fs::read(dir.db()).unwrap();
        drop(db);
        assert_eq!(other.run("COMMIT"), "");
        assert_eq!(other.run("SELECT count(*) FROM t"), "2");
        copy[27] ^= 1;
        let left = Folder::new("left");
        std::fs::write(left.db(), copy).unwrap();
        std::fs::write(left.0.join("a.db-journal"), journal).unwrap();
        assert!(Db::open(&left.db(), true).is_err_and(|e| e.contains("rollback journal")));

        assert_eq!(other.run("BEGIN EXCLUSIVE"), "");
        assert!(Db::open(&dir.db(), true).is_err_and(|e| e == "another program has locked the database"));
    }

    /// `prepare` is what others do at first, and `locked` whether the lock of the log is needed to have the same
    /// rows until the end.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn with_log(name: &str, prepare: &[&str], change: &[&str]) -> [bool; 2] {
        [false, true].map(|lock| {
            let dir = Folder::new(&format!("{name}-{lock}"));
            let (mut other, mut third) = (Other::new(&dir.db()), Other::new(&dir.db()));
            assert!(other.run("PRAGMA journal_mode = WAL").contains("wal"));
            assert_eq!(other.run("CREATE TABLE t(a, b UNIQUE)"), "");
            assert_eq!(other.run("INSERT INTO t VALUES (1, 'x'), (2, 'y')"), "");
            assert_eq!(third.run("SELECT count(*) FROM t"), "2");
            prepare.iter().for_each(|sql| drop(other.run(sql)));
            let before: u64 = third.run("SELECT count(*) FROM t").parse().unwrap();
            let db = Db::open(&dir.db(), lock).unwrap().unwrap();
            for sql in change {
                assert_eq!(other.run(sql), "", "{sql} with lock: {lock}");
            }
            // Others have the new rows at once.
            assert!(third.run("SELECT count(*) FROM t").parse::<u64>().unwrap() > before);
            assert_eq!(other.run("PRAGMA wal_checkpoint(TRUNCATE)"), if lock { "1" } else { "0" });
            let changed = db.changed();
            if !changed {
                assert_eq!(rows(&db), before);
                assert!(!db.changed());
            }
            let copies = copies(&db);
            assert_eq!(copies.iter().flatten().count(), if lock { 2 } else { 0 });
            drop(db);
            assert_eq!(other.run("PRAGMA wal_checkpoint(TRUNCATE)"), "0");
            assert_eq!(other.run("PRAGMA integrity_check"), "Text(\"ok\")");
            drop(copies);
            changed
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn lock_with_log() {
        let more = "INSERT INTO t VALUES (3, 'z')";
        assert_eq!(with_log("log", &[], &[more, MANY]), [true, false]);
        // All of the log is in the database already, so the next one to write would start it anew.
        assert_eq!(with_log("full", &["PRAGMA wal_checkpoint(FULL)"], &[MANY]), [true, false]);
        assert_eq!(with_log("empty", &["PRAGMA wal_checkpoint(TRUNCATE)"], &[MANY]), [true, false]);
    }

    /// Without the lock, the log can start anew while the database file remains the same.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn new_and_longer_logs() {
        let dir = Folder::new("anew");
        let mut other = Other::new(&dir.db());
        for sql in ["PRAGMA journal_mode = WAL", "PRAGMA wal_autocheckpoint = 0", "CREATE TABLE t(a, b UNIQUE)"] {
            other.run(sql);
        }
        assert_eq!(other.run("INSERT INTO t VALUES (1, 'x')"), "");
        // What is only added makes no difference.
        let db = Db::open(&dir.db(), false).unwrap().unwrap();
        assert_eq!(other.run(MANY), "");
        assert!(!db.changed() && rows(&db) == 1);
        drop(db);
        assert_eq!(other.run("PRAGMA wal_checkpoint(FULL)"), "0");
        let db = Db::open(&dir.db(), false).unwrap().unwrap();
        assert_eq!(rows(&db), 5001);
        assert_eq!(other.run("DELETE FROM t WHERE a < 100"), "");
        assert_eq!(stamps(&dir.db()), db.stamps);
        assert!(db.changed());
    }

    /// Between two steps of someone who starts the log anew: the index says so already, but the log is still the old one.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn log_about_to_start_anew() {
        use std::os::unix::fs::FileExt;
        let dir = Folder::new("about");
        let mut other = Other::new(&dir.db());
        for sql in ["PRAGMA journal_mode = WAL", "CREATE TABLE t(a, b UNIQUE)", MANY, "PRAGMA wal_checkpoint(FULL)"] {
            other.run(sql);
        }
        let log = File::options().read(true).write(true).open(dir.0.join("a.db-wal")).unwrap();
        let shm = File::options().read(true).write(true).open(dir.0.join("a.db-shm")).unwrap();
        let index = read_index(&shm).unwrap();
        assert!(index.frames > 10);
        let mut before = [0; 96];
        shm.read_exact_at(&mut before, 0).unwrap();
        let set = |change: &dyn Fn(&mut [u8])| {
            let mut one = before[..48].to_vec();
            change(&mut one);
            let sum = checksum(&one[..40], (0, 0), cfg!(target_endian = "big"));
            one[40..44].copy_from_slice(&sum.0.to_ne_bytes());
            one[44..].copy_from_slice(&sum.1.to_ne_bytes());
            shm.write_all_at(&[&one[..], &one].concat(), 0).unwrap();
        };
        let open = || Db::open(&dir.db(), true).map(Option::unwrap);
        let db = open().unwrap();
        assert!(db.wal.is_some() && rows(&db) == 5000);
        drop(db);

        set(&|b| {
            b[16..20].fill(0);
            b[35] = b[35].wrapping_add(1);
        });
        let db = open().unwrap();
        assert!(db.wal.is_none());
        let mut old = vec![0; 40_000];
        log.read_exact_at(&mut old, 0).unwrap();
        log.write_all_at(&vec![0x55; old.len()], 0).unwrap();
        assert_eq!(rows(&db), 5000);
        assert!(!db.changed());
        drop(db);
        log.write_all_at(&old, 0).unwrap();

        // An index and a log that do not belong together, or a damaged log.
        let damaged = || assert!(open().is_err_and(|e| e.contains("the write-ahead log is damaged")));
        set(&|b| b[35] = b[35].wrapping_add(1));
        damaged();
        set(&|b| b[16..20].copy_from_slice(&(index.frames + 1).to_ne_bytes()));
        damaged();
        set(&|_| {});
        assert!(open().is_ok());
        log.write_all_at(&[!old[100]], 100).unwrap();
        damaged();
        log.write_all_at(&old, 0).unwrap();

        // An index that is not ready, or whose copies differ.
        set(&|b| b[12] = 0);
        assert!(read_index(&shm).is_none());
        set(&|_| {});
        assert!(read_index(&shm).is_some());
        for at in [0, 8, 47, 48, 95] {
            shm.write_all_at(&[!before[at]], at as u64).unwrap();
            assert!(read_index(&shm).is_none(), "{at}");
            shm.write_all_at(&before[at..=at], at as u64).unwrap();
        }
        let mut wrong = before;
        wrong[8] ^= 1;
        wrong[56] ^= 1;
        shm.write_all_at(&wrong, 0).unwrap();
        assert!(read_index(&shm).is_none());
        let time = std::time::Instant::now();
        assert!(open().is_err_and(|e| e == "another program has locked the database"));
        assert!(time.elapsed().as_secs() >= 5);
        shm.write_all_at(&before, 0).unwrap();
        // Nothing remains locked after that.
        assert_eq!(other.run("PRAGMA wal_checkpoint(TRUNCATE)"), "0");
    }

    /// Nobody uses the log that is there, so that the next one must be able to clear its index.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn log_of_nobody() {
        let dir = Folder::new("nobody");
        let mut other = Other::new(&dir.db());
        for sql in ["PRAGMA journal_mode = WAL", "CREATE TABLE t(a, b UNIQUE)", "INSERT INTO t VALUES (1, 'x')"] {
            other.run(sql);
        }
        // As after a crash.
        other.0.kill().unwrap();
        other.0.wait().unwrap();
        assert!(dir.0.join("a.db-shm").exists() && dir.0.join("a.db-wal").exists());
        let db = Db::open(&dir.db(), true).unwrap().unwrap();
        assert!(db._guards[1].is_none());
        let mut other = Other::new(&dir.db());
        assert_eq!(other.run("INSERT INTO t VALUES (2, 'y')"), "");
        assert_eq!(rows(&db), 1);
        drop(db);
        assert_eq!(other.run("SELECT count(*) FROM t"), "2");
        // While someone uses it, all others can leave and come again.
        let db = Db::open(&dir.db(), true).unwrap().unwrap();
        assert!(db._guards[1].is_some());
        drop(other);
        let mut other = Other::new(&dir.db());
        assert_eq!(other.run("INSERT INTO t VALUES (3, 'z')"), "");
        assert_eq!(other.run("SELECT count(*) FROM t"), "3");
        assert!(!db.changed() && rows(&db) == 2);
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    #[test]
    fn no_lock() {
        let dir = Folder::new("none");
        rusqlite::Connection::open(dir.db()).unwrap().execute_batch("CREATE TABLE t(a)").unwrap();
        assert!(Db::open(&dir.db(), true).is_err_and(|e| e.contains("not supported")));
        assert!(Db::open(&dir.db(), false).is_ok_and(|db| db.is_some_and(|db| !db.changed())));
    }
}
