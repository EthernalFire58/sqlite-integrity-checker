//! Read-only page access to a database file as SQLite would see it: with what is committed in the write-ahead log, and
//! without what the rollback journal would undo.

use crate::lock;
use crate::value::{Encoding, be16, be32};
use std::collections::HashMap;
use std::fs::File;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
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

/// The write-ahead log, up to its last commit when it was opened. Or the rollback journal.
struct Log {
    file: File,
    /// It changes when the log starts anew. Until then, others only add to it. Not used for the journal.
    start: [u8; 32],
    /// Where the latest version of each page is.
    frames: HashMap<u32, u64>,
}

pub struct Db {
    file: File,
    /// The length of the file, and what it will be after the rollback, if there is a journal.
    real: u64,
    len: u64,
    wal: Option<Log>,
    /// Pages as they were before a transaction that was never finished.
    journal: Option<Log>,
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

const JOURNAL: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// A journal with a valid header means a crashed transaction that SQLite would roll back.
fn has_hot_journal(path: &Path) -> Result<bool, String> {
    let Some(f) = open_sibling(path, "-journal")? else { return Ok(false) };
    let mut b = [0u8; 8];
    match read_at(&f, &mut b, 0) {
        Ok(()) => Ok(b == JOURNAL),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(cannot_read(e)),
    }
}

fn cannot_read(e: std::io::Error) -> String {
    format!("cannot read the rollback journal: {e}")
}

struct Journal {
    log: Log,
    page_size: usize,
    /// How long the database is after the rollback.
    len: u64,
}

/// Whether the journal names a file for a transaction in several databases, and that file is gone. Then the transaction
/// was finished, and there is nothing to undo.
fn is_finished(f: &File, len: u64) -> std::io::Result<bool> {
    // Longer names are not taken for one.
    const LONGEST: u32 = if cfg!(windows) { 1040 } else { 512 };
    let mut end = [0; 16];
    let Some(at) = len.checked_sub(16) else { return Ok(false) };
    read_at(f, &mut end, at)?;
    let (n, sum) = (be32(&end, 0).unwrap_or(0), be32(&end, 4).unwrap_or(0));
    let at = match at.checked_sub(u64::from(n)) {
        Some(at) if n > 0 && n <= LONGEST && end[8..] == JOURNAL => at,
        _ => return Ok(false),
    };
    let mut name = vec![0; n as usize];
    read_at(f, &mut name, at)?;
    // Some systems have added up signed bytes.
    let plain = name.iter().fold(0u32, |s, b| s.wrapping_add(u32::from(*b)));
    let signed = name.iter().fold(0u32, |s, b| s.wrapping_add_signed(i32::from(b.cast_signed())));
    let name = name.split(|b| *b == 0).next().unwrap_or_default();
    let usual = name.len().checked_sub(12).is_some_and(|at| {
        let end = &name[at..];
        end.starts_with(b"-mj") && end[9] == b'9' && end[3..].iter().all(u8::is_ascii_hexdigit)
    });
    if !usual || sum != plain && sum != signed {
        return Ok(false);
    }
    #[cfg(unix)]
    let name = std::ffi::OsStr::from_bytes(name);
    #[cfg(not(unix))]
    let name = String::from_utf8_lossy(name).into_owned();
    Ok(!std::fs::metadata(Path::new(&name)).is_ok_and(|m| !m.is_file() || m.len() > 0))
}

/// What SQLite does when it opens a database after a crash, but without changing anything. `None` if there is nothing to
/// undo. `len` is that of the database, and `page_size` what its header says.
fn read_journal(path: &Path, len: u64, page_size: usize) -> Result<Option<Journal>, String> {
    let Some(file) = open_sibling(path, "-journal")? else { return Ok(None) };
    let size = file.metadata().map_err(cannot_read)?.len();
    // Shorter than the smallest sector that SQLite expects.
    if size < 512 || is_finished(&file, size).map_err(cannot_read)? {
        return Ok(None);
    }
    let mut head = [0; 28];
    read_at(&file, &mut head, 0).map_err(cannot_read)?;
    let word = |b: &[u8], i: usize| be32(b, i).unwrap_or(0);
    let (pages, sector) = (word(&head, 16), word(&head, 20));
    let page_size = match word(&head, 24) as usize {
        0 => page_size,
        n => n,
    };
    if !valid_page_size(page_size) || !sector.is_power_of_two() || !(32..=65536).contains(&sector) {
        return Ok(None);
    }
    let (sector, record) = (u64::from(sector), page_size as u64 + 8);
    let mut result = Journal {
        log: Log { file, start: [0; 32], frames: HashMap::new() },
        page_size,
        len: u64::from(pages) * page_size as u64,
    };
    // If less than a page is missing, it stays so.
    if len < result.len && result.len < len + page_size as u64 {
        result.len = len;
    }
    let (file, lock_page) = (&result.log.file, (PENDING_BYTE / page_size as u64) as u32 + 1);
    let mut buf = vec![0; page_size + 8];
    let mut at = 0;
    'parts: while at + sector <= size {
        read_at(file, &mut head, at).map_err(cannot_read)?;
        if head[..8] != JOURNAL {
            break;
        }
        // Without synchronization, the number is not known in advance.
        let n = match word(&head, 8) {
            u32::MAX => (size - sector) / record,
            n => u64::from(n),
        };
        at += sector;
        for _ in 0..n {
            let there = size.saturating_sub(at).min(record) as usize;
            if there < page_size + 4 {
                break 'parts;
            }
            read_at(file, &mut buf[..there], at).map_err(cannot_read)?;
            let page = word(&buf, 0);
            if page == 0 || page == lock_page {
                break 'parts;
            }
            if page <= pages {
                let data = &buf[4..page_size + 4];
                let sum = (1..page_size.div_ceil(200)).map(|i| u32::from(data[page_size - 200 * i]));
                let sum = sum.fold(word(&head, 12), u32::wrapping_add);
                if there < buf.len() || sum != word(&buf, page_size + 4) {
                    break 'parts;
                }
                result.log.frames.insert(page, at + 4);
                result.len = result.len.max(u64::from(page) * page_size as u64);
            }
            at += record;
        }
        at = at.next_multiple_of(sector);
    }
    Ok(Some(result))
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
            guard = Some(lock::shared(&file, path)?);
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
        let real = meta.len();
        let start = first_bytes(&file, real).map_err(|e| e.to_string())?;
        let journal = if hot {
            let size = match be16(&start, 16) {
                Some(1) => 65536,
                n => n.unwrap_or(0),
            };
            read_journal(path, real, if valid_page_size(size) { size } else { 4096 })?
        } else {
            None
        };
        let len = journal.as_ref().map_or(real, |j| j.len);
        // SQLite takes a single byte for nothing, see below.
        if real <= 1 && len > 1 {
            return Err(
                "the file is empty, but the rollback journal next to it is not; SQLite would delete that journal, \
                        so make a copy of it before you open the database"
                    .into(),
            );
        }
        let wal = match &index {
            Some((_, i)) => read_wal_in_use(path, i)?,
            None => read_wal(path, u32::MAX)?.map(|(w, _)| w),
        };
        // Like SQLite, treat a single byte as nothing: some systems need it for locking.
        if len <= 1 {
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
        let logs = [wal.as_ref().map(|w| &w.log), journal.as_ref().map(|j| &j.log)];
        match logs.into_iter().flatten().find_map(|l| l.frames.get(&1).map(|&o| (l, o))) {
            Some((l, off)) => read_at(&l.file, &mut header, off).map_err(|_| SHORT)?,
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
        if journal.as_ref().is_some_and(|j| j.page_size != page_size && !j.log.frames.is_empty()) {
            return Err("rollback journal and database disagree on the page size".into());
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
            None => u32::try_from(len.div_ceil(page_size as u64)).map_err(|_| "file is too large")?,
        };
        let field = |at| be32(&header, at).unwrap_or(0);
        let in_header = field(28);
        let in_header = if in_header != 0 && field(24) == field(92) { in_header } else { on_disk };
        let pages = in_header.min(on_disk);
        // Each missing page takes memory here, and the number is easily damaged.
        let there =
            (real / page_size as u64).saturating_add(logs.iter().flatten().map(|l| l.frames.len() as u64).sum());
        if u64::from(pages) > there.saturating_add(1 << 20) {
            let which = if wal.is_some() { "write-ahead log" } else { "rollback journal" };
            return Err(format!("the {which} says there are {pages} pages, but there are only {there}"));
        }
        let auto_vacuum = field(52) != 0;
        let slots = pages as usize + 1;
        Ok(Some(Db {
            file,
            real,
            len,
            wal: wal.map(|w| w.log),
            journal: journal.map(|j| j.log),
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
            || first_bytes(&self.file, self.real).ok().as_ref() != Some(&self.start)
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
        self.wal.is_none() && self.journal.is_none()
    }

    /// Whether this is what SQLite would restore after a crash, and not what is in the file.
    pub fn rolled_back(&self) -> bool {
        self.journal.is_some()
    }

    /// Reads `n` consecutive pages.
    pub fn read_run(&self, page: u32, n: u32, buf: &mut Vec<u8>) -> Result<(), String> {
        if page == 0 || n == 0 || page.checked_add(n - 1).is_none_or(|last| last > self.pages) {
            return Err(format!("invalid page number {page}"));
        }
        debug_assert!(n == 1 || self.can_batch());
        buf.resize(self.page_size * n as usize, 0);
        let logs = [&self.wal, &self.journal].into_iter().flatten();
        let logged = logs.into_iter().find_map(|l| l.frames.get(&page).map(|&o| (&l.file, o)));
        let (f, off) = logged.unwrap_or((&self.file, u64::from(page - 1) * self.page_size as u64));
        let mut here = buf.len();
        if logged.is_none() {
            let up_to = |len: u64| usize::try_from(len.saturating_sub(off)).unwrap_or(usize::MAX);
            here = here.min(up_to(self.len));
            if here < buf.len() {
                self.missing.fetch_min(page + (here / self.page_size) as u32, Relaxed);
            }
            // The rollback makes the file longer if necessary, with zeros.
            here = here.min(up_to(self.real));
            buf[here..].fill(0);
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

    /// What a crash leaves behind: the database and its journal at some moments of a transaction that never ends.
    fn crashes(dir: &Path, page: usize, setup: &str, change: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
        let (db, journal) = (dir.join("live.db"), dir.join("live.db-journal"));
        for f in [&db, &journal] {
            let _ = std::fs::remove_file(f);
        }
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(&format!(
            "PRAGMA page_size = {page}; {setup}; CREATE TABLE t(a INTEGER PRIMARY KEY, b); CREATE INDEX i ON t(b);
             WITH n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 60)
             INSERT INTO t SELECT x, printf('%.*c', {page} / 9 + x, 'b') FROM n; PRAGMA cache_size = 3; BEGIN;"
        ))
        .unwrap();
        let mut found = vec![];
        for sql in change.split_inclusive(';') {
            c.execute_batch(sql).unwrap();
            found.push((std::fs::read(&db).unwrap(), std::fs::read(&journal).unwrap_or_default()));
        }
        drop(c);
        found
    }

    /// Lets SQLite recover the database, and compares each byte with what is seen here before. Whether there was anything
    /// to undo.
    fn same_rollback(dir: &Path, what: &str, db: &[u8], journal: &[u8]) -> bool {
        let path = dir.join("crashed.db");
        let log = sibling(&path, "-journal");
        std::fs::write(&path, db).unwrap();
        std::fs::write(&log, journal).unwrap();
        let ours = Db::open(&path, false);
        // SQLite would write files of many gigabytes.
        if journal.len() > 20 && be32(journal, 16).unwrap() > 1 << 18 {
            return false;
        }
        assert!(std::fs::read(&path).unwrap() == db && std::fs::read(&log).unwrap() == journal, "{what}: changed");
        let c = rusqlite::Connection::open(&path).unwrap();
        let theirs = c.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get::<_, i64>(0));
        drop(c);
        let after = std::fs::read(&path).unwrap();
        let undone = after != db;
        match ours {
            Err(e) if theirs.is_ok() => {
                // Only where SQLite would throw the journal away with everything in it.
                assert!(db.len() <= 1 && e.contains("make a copy"), "{what}: {e}");
            }
            Err(_) => {}
            Ok(None) => assert!(after.len() <= 1, "{what}: not empty, but {} bytes", after.len()),
            Ok(Some(o)) => {
                assert_eq!(o.len, after.len() as u64, "{what}: length");
                assert!(!undone || o.rolled_back(), "{what}: the journal was ignored");
                let mut buf = vec![];
                for n in 1..=o.pages {
                    o.read(n, &mut buf).unwrap();
                    let at = (n as usize - 1) * o.page_size;
                    let mut page = after[at.min(after.len())..after.len().min(at + o.page_size)].to_vec();
                    page.resize(o.page_size, 0);
                    assert!(buf == page, "{what}: page {n} of {} differs", o.pages);
                }
            }
        }
        for f in [&path, &log] {
            let _ = std::fs::remove_file(f);
        }
        undone
    }

    const CHANGES: &str = "UPDATE t SET b = b || 'x' WHERE a % 7 = 0; DELETE FROM t WHERE a BETWEEN 20 AND 45;
        INSERT INTO t SELECT a + 100, zeroblob(900) FROM t; CREATE TABLE u(x); INSERT INTO u SELECT b FROM t; DROP TABLE t;";

    #[test]
    fn rollback() {
        let dir = Folder::new("rollback");
        let mut undone = 0;
        for page in [512, 1024, 4096, 65536] {
            for setup in [
                "PRAGMA synchronous = OFF",
                "PRAGMA synchronous = FULL",
                "PRAGMA synchronous = EXTRA; PRAGMA journal_mode = PERSIST",
                "PRAGMA auto_vacuum = 2; PRAGMA journal_mode = TRUNCATE",
            ] {
                for (i, (db, journal)) in crashes(&dir.0, page, setup, CHANGES).iter().enumerate() {
                    let what = format!("{page}, {setup}, {i}");
                    undone += u32::from(same_rollback(&dir.0, &what, db, journal));
                    // The file did not get as long as it should, or longer.
                    for n in [0, 1, page / 2, page, db.len() / 2, db.len() - page, db.len() - 1] {
                        same_rollback(&dir.0, &format!("{what}, {n} bytes"), &db[..n.min(db.len())], journal);
                    }
                    same_rollback(
                        &dir.0,
                        &format!("{what}, more"),
                        &[&db[..], &vec![7; page * 5 / 2]].concat(),
                        journal,
                    );
                }
            }
        }
        assert!(undone > 40, "{undone}");
        // A database that is new, and has nothing yet.
        for setup in ["", "PRAGMA synchronous = OFF"] {
            let (db, log) = (dir.0.join("new.db"), dir.0.join("new.db-journal"));
            let c = rusqlite::Connection::open(&db).unwrap();
            c.execute_batch(&format!("{setup}; PRAGMA cache_size = 1; BEGIN; CREATE TABLE t(a)")).unwrap();
            c.execute_batch("INSERT INTO t VALUES (zeroblob(99999)), (2); CREATE TABLE u(a)").unwrap();
            let (old, journal) = (std::fs::read(&db).unwrap(), std::fs::read(&log).unwrap());
            drop(c);
            assert!(!journal.is_empty());
            same_rollback(&dir.0, "new", &old, &journal);
            same_rollback(&dir.0, "new and empty", &[], &journal);
            let _ = std::fs::remove_file(db);
        }
    }

    /// The same with journals that are damaged, too: each field gets many values, and any byte any other.
    #[test]
    fn damaged_journals() {
        let dir = Folder::new("journals");
        let env = |name: &str, default: u64| std::env::var(name).map_or(default, |v| v.parse().unwrap());
        let mut seed = env("FUZZ_SEED", 0) << 32 | 1;
        let mut random = |n: usize| {
            seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
            (seed >> 33) as usize % n.max(1)
        };
        let mut undone = 0;
        let mut total = 0;
        for (page, setup) in [(512, "PRAGMA synchronous = OFF"), (1024, "PRAGMA synchronous = FULL")] {
            let all = crashes(&dir.0, page, setup, CHANGES);
            let (db, journal) = &all[3];
            assert!(journal.len() > 5 * page && journal.starts_with(&JOURNAL));
            let mut variants = vec![];
            let fields = [8, 12, 16, 20, 24, 512, 512 + 4 + page];
            for at in fields {
                let old = be32(journal, at).unwrap();
                let near = [old.wrapping_sub(1), old.wrapping_add(1), old * 2, old / 2, old | 1 << 31];
                let any =
                    [0, 1, 2, 3, 16, 31, 32, 48, 64, 256, 512, 513, 1024, 4096, 65535, 65536, 1 << 17, !0, !0 >> 1];
                for v in near.into_iter().chain(any) {
                    let mut j = journal.clone();
                    j[at..at + 4].copy_from_slice(&v.to_be_bytes());
                    variants.push((format!("{at} = {v}"), j));
                }
            }
            for n in (0..40).chain(500..530).chain([0, 1, 3, 4, 5, 7, 8, 9].map(|i| 512 + 3 * (page + 8) + i)) {
                variants.push((format!("{n} bytes"), journal[..n].to_vec()));
                variants.push((format!("all but {n} bytes"), journal[..journal.len() - n].to_vec()));
            }
            for i in 0..env("FUZZ_ROUNDS", 400) {
                let mut j = journal.clone();
                for _ in 0..1 + random(3) {
                    // Many of them where the numbers and checksums are.
                    let record = 512 + random(j.len() / (page + 8)) * (page + 8);
                    let at =
                        [random(j.len()), random(28), record + random(4), record + 4 + page + random(4)][random(4)];
                    let at = at.min(j.len() - 1);
                    j[at] = random(256) as u8;
                }
                variants.push((format!("random {i}"), j));
            }
            for (what, j) in variants {
                total += 1;
                undone += u32::from(same_rollback(&dir.0, &format!("{page}: {what}"), db, &j));
            }
        }
        println!("{undone} of {total} undone");
        assert!(undone > total / 3 && undone < total, "{undone} of {total}");
    }

    /// A transaction in several databases is finished when the file that names all of them is gone.
    #[test]
    fn several_databases() {
        let dir = Folder::new("several");
        let (one, two) = (dir.0.join("one.db"), dir.0.join("two.db"));
        let c = rusqlite::Connection::open(&one).unwrap();
        c.execute("ATTACH ? AS two", [two.to_str().unwrap()]).unwrap();
        c.execute_batch("CREATE TABLE t(a); CREATE TABLE two.u(a); PRAGMA cache_size = 1; INSERT INTO t VALUES (1)")
            .unwrap();
        c.execute_batch("BEGIN; UPDATE t SET a = 2; INSERT INTO t VALUES (zeroblob(99999)); INSERT INTO u VALUES (3)")
            .unwrap();
        let name = dir.0.join("one.db-mj0123AB9cd");
        let (db, journal) = (std::fs::read(&one).unwrap(), std::fs::read(sibling(&one, "-journal")).unwrap());
        drop(c);
        // As SQLite writes it, in its own sector.
        let with = |name: &[u8], sum: u32, len: u32, end: &[u8]| {
            let mut j = journal.clone();
            j.resize(j.len().next_multiple_of(512), 0);
            j.extend(0x4000_1000u32.to_be_bytes());
            j.extend(name);
            j.extend(len.to_be_bytes());
            j.extend(sum.to_be_bytes());
            j.extend(end);
            j
        };
        let sum = |b: &[u8]| b.iter().map(|b| u32::from(*b)).sum::<u32>();
        let long = "x".repeat(600) + "-mj0123AB9cd";
        let accent = dir.0.join("\u{e9}-mj0123AB9cd");
        let mut seen = [0, 0];
        for exists in [None, Some(&b""[..]), Some(b"names")] {
            for n in [
                name.to_str().unwrap(),
                accent.to_str().unwrap(),
                "missing-mj0123AB9cd",
                "no-such-file",
                &long,
                "-mj0123AB9c",
                "",
            ] {
                let _ = std::fs::remove_file(n);
                if let Some(content) = exists.filter(|_| n.starts_with('/')) {
                    std::fs::write(n, content).unwrap();
                }
                let (b, len) = (n.as_bytes(), n.len() as u32);
                let signed = b.iter().fold(0u32, |s, b| s.wrapping_add_signed(i32::from(b.cast_signed())));
                for (sum, len, end) in [
                    (sum(b), len, &JOURNAL[..]),
                    (signed, len, &JOURNAL),
                    (sum(b) + 1, len, &JOURNAL),
                    (sum(b), len + 1, &JOURNAL),
                    (sum(b), u32::MAX, &JOURNAL),
                    (sum(b), len, b"SQLiteDB"),
                ] {
                    let j = with(b, sum, len, end);
                    let what = format!("{n:.30}, {exists:?}, {sum}, {len}, {end:?}");
                    // It is deleted when the last journal that names it is.
                    if let Some(content) = exists.filter(|_| n.starts_with('/')) {
                        std::fs::write(n, content).unwrap();
                    }
                    seen[usize::from(same_rollback(&dir.0, &what, &db, &j))] += 1;
                }
            }
        }
        assert!(seen[0] >= 10 && seen[1] >= 10, "{seen:?}");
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
        let rows = crate::check::check(db, &report, false).rows;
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

        // While someone writes a transaction, the journal looks like that of a crashed program. Without the lock, it is
        // undone. Usually, SQLite completes its header later.
        assert_eq!(other.run("PRAGMA synchronous = OFF"), "");
        assert_eq!(other.run("BEGIN IMMEDIATE"), "");
        assert_eq!(other.run("INSERT INTO t VALUES (3, 'z')"), "");
        let db = Db::open(&dir.db(), false).unwrap().unwrap();
        assert!(!db.changed() && db.rolled_back() && rows(&db) == 1);
        let db = Db::open(&dir.db(), true).unwrap().unwrap();
        assert!(!db.changed() && !db.rolled_back() && rows(&db) == 1);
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
        let db = Db::open(&left.db(), true).unwrap().unwrap();
        assert!(db.rolled_back() && rows(&db) == 1);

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

    /// Nobody else may have the database open for writing, and nobody can open it like that during the check.
    #[cfg(windows)]
    #[test]
    fn lock_on_windows() {
        let dir = Folder::new("windows");
        for mode in ["DELETE", "WAL"] {
            let write = "INSERT INTO t VALUES (1)";
            let c = rusqlite::Connection::open(dir.db()).unwrap();
            c.execute_batch(&format!("PRAGMA journal_mode = {mode}; CREATE TABLE IF NOT EXISTS t(a)")).unwrap();
            assert!(Db::open(&dir.db(), true).is_err_and(|e| e.starts_with("another program has the database open")));
            drop(c);
            let db = Db::open(&dir.db(), true).unwrap().unwrap();
            let again = Db::open(&dir.db(), true).unwrap().unwrap();
            for _ in 0..2 {
                // SQLite can only read then.
                let c = rusqlite::Connection::open(dir.db());
                assert!(c.is_err() || c.is_ok_and(|c| c.execute_batch(write).is_err()), "{mode}");
            }
            assert!(!db.changed() && !again.changed());
            drop((db, again));
            rusqlite::Connection::open(dir.db()).unwrap().execute_batch(write).unwrap();
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos", windows)))]
    #[test]
    fn no_lock() {
        let dir = Folder::new("none");
        rusqlite::Connection::open(dir.db()).unwrap().execute_batch("CREATE TABLE t(a)").unwrap();
        assert!(Db::open(&dir.db(), true).is_err_and(|e| e.contains("not supported")));
        assert!(Db::open(&dir.db(), false).is_ok_and(|db| db.is_some_and(|db| !db.changed())));
    }
}
