//! Read-only page access to a database file, including committed WAL content.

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

type Stamp = Vec<Option<(u64, Option<SystemTime>)>>;

pub struct Db {
    file: File,
    len: u64,
    wal: Option<(File, HashMap<u32, u64>)>,
    path: PathBuf,
    stamp: Stamp,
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

fn stamp(p: &Path) -> Stamp {
    [p.to_path_buf(), sibling(p, "-wal"), sibling(p, "-journal")]
        .iter()
        .map(|f| std::fs::metadata(f).ok().map(|m| (m.len(), m.modified().ok())))
        .collect()
}

fn valid_page_size(n: usize) -> bool {
    n.is_power_of_two() && (512..=65536).contains(&n)
}

struct Wal {
    file: File,
    page_size: usize,
    frames: HashMap<u32, u64>,
    pages: u32,
}

/// Reads the WAL up to the last commit whose checksums are intact, as SQLite's recovery does.
fn read_wal(path: &Path) -> Result<Option<Wal>, String> {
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
    let sum = |b: &[u8], mut s: (u32, u32)| {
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
    };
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
    while off + buf.len() as u64 <= len {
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
        }
        off += buf.len() as u64;
    }
    if pages == 0 {
        return Ok(None);
    }
    frames.retain(|&p, _| p <= pages);
    Ok(Some(Wal { file, page_size, frames, pages }))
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

impl Db {
    /// `Ok(None)` for an empty file, which is a valid empty database.
    pub fn open(path: &Path) -> Result<Option<Db>, String> {
        // The log and the journal are next to the file itself, not next to links to it. On Windows, SQLite
        // does not follow links.
        let path = &if cfg!(unix) { path.canonicalize().map_err(|e| e.to_string())? } else { path.to_path_buf() };
        let stamp = stamp(path);
        // Before it is opened, as opening a pipe would wait for someone to write to it.
        if !std::fs::metadata(path).map_err(|e| e.to_string())?.is_file() {
            return Err("not a regular file".into());
        }
        let file = File::open(path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if has_hot_journal(path)? {
            return Err("there is a rollback journal next to this file, probably of an unfinished transaction; \
                        open the database with SQLite once so that it can recover"
                .into());
        }
        let wal = read_wal(path)?;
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
        let mut header = vec![0u8; 100];
        match wal.as_ref().and_then(|w| w.frames.get(&1).map(|&o| (w, o))) {
            Some((w, off)) => read_at(&w.file, &mut header, off),
            None => read_at(&file, &mut header, 0),
        }
        .map_err(|_| "file is too short to be a database")?;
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
        let there = (meta.len() / page_size as u64).saturating_add(wal.as_ref().map_or(0, |w| w.frames.len() as u64));
        if u64::from(pages) > there.saturating_add(1 << 20) {
            return Err(format!("the write-ahead log says there are {pages} pages, but there are only {there}"));
        }
        let auto_vacuum = field(52) != 0;
        let slots = pages as usize + 1;
        Ok(Some(Db {
            file,
            len: meta.len(),
            wal: wal.map(|w| (w.file, w.frames)),
            path: path.to_path_buf(),
            stamp,
            promised: (in_header > pages).then_some(in_header),
            missing: AtomicU32::new(u32::MAX),
            page_size,
            usable,
            pages,
            encoding,
            seen: std::iter::repeat_with(AtomicU8::default).take(slots).collect(),
            ptrs: std::iter::repeat_with(AtomicU64::default).take(if auto_vacuum { slots } else { 0 }).collect(),
            header,
        }))
    }

    pub fn field(&self, at: usize) -> u32 {
        be32(&self.header, at).unwrap_or(0)
    }

    /// True if another process modified the database since `open`.
    pub fn changed(&self) -> bool {
        stamp(&self.path) != self.stamp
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
        let in_wal = self.wal.as_ref().and_then(|(f, m)| m.get(&page).map(|&o| (f, o)));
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

    /// Whatever another program does to one of the files is noticed.
    #[test]
    fn notices_changes() {
        let dir = std::env::temp_dir().join(format!("parcheck-changes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.db");
        rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE t(a)").unwrap();
        let bytes = std::fs::read(&path).unwrap();
        for name in ["a.db", "a.db-wal", "a.db-journal"] {
            let f = dir.join(name);
            // A new length.
            let db = Db::open(&path).unwrap().unwrap();
            assert!(!db.changed());
            std::fs::write(&f, [&bytes[..], b"more"].concat()).unwrap();
            assert!(db.changed(), "{name}");
            // The same length, but a new time.
            std::fs::write(&f, &bytes).unwrap();
            let db = Db::open(&path).unwrap().unwrap();
            assert!(!db.changed());
            let later = SystemTime::now() + std::time::Duration::from_secs(60);
            File::options().write(true).open(&f).unwrap().set_modified(later).unwrap();
            assert!(db.changed(), "{name}");
            if name != "a.db" {
                let db = Db::open(&path).unwrap().unwrap();
                std::fs::remove_file(&f).unwrap();
                assert!(db.changed(), "{name}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
