//! Read-only page access to a database file, including committed WAL content.

use crate::value::{Encoding, be16, be32};
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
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
    let Ok(file) = File::open(sibling(path, "-wal")) else { return Ok(None) };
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
fn has_hot_journal(path: &Path) -> bool {
    let mut b = [0u8; 8];
    File::open(sibling(path, "-journal")).is_ok_and(|f| read_at(&f, &mut b, 0).is_ok())
        && b == [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7]
}

impl Db {
    /// `Ok(None)` for an empty file, which is a valid empty database.
    pub fn open(path: &Path) -> Result<Option<Db>, String> {
        let stamp = stamp(path);
        let file = File::open(path).map_err(|e| e.to_string())?;
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("not a regular file".into());
        }
        if has_hot_journal(path) {
            return Err("an unfinished transaction left a rollback journal next to this file; \
                        open the database with SQLite once so that it can recover"
                .into());
        }
        let wal = read_wal(path)?;
        // Like SQLite, treat a single byte as nothing: some systems need it for locking.
        if meta.len() <= 1 && wal.is_none() {
            return Ok(None);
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
        let pages = if in_header != 0 && field(24) == field(92) { in_header } else { on_disk };
        if pages > on_disk {
            return Err(format!("file is truncated: the header says {pages} pages, but there are only {on_disk}"));
        }
        let auto_vacuum = field(52) != 0;
        let slots = pages as usize + 1;
        Ok(Some(Db {
            file,
            len: meta.len(),
            wal: wal.map(|w| (w.file, w.frames)),
            path: path.to_path_buf(),
            stamp,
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

    /// Whether indexes honour DESC, which the oldest format ignores.
    pub fn descending(&self) -> bool {
        self.header[47] >= 4
    }

    /// True if the file ends in the middle of a page.
    pub fn cut_short(&self) -> bool {
        self.len < u64::from(self.pages) * self.page_size as u64 && self.wal.is_none()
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
        // A partial last page is taken to continue with zeros; `cut_short` tells about it.
        let here = if in_wal.is_none() && off < self.len && self.len - off < buf.len() as u64 {
            (self.len - off) as usize
        } else {
            buf.len()
        };
        buf[here..].fill(0);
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
