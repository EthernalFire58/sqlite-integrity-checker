//! The files that count: page sizes, write-ahead logs, journals, and changes during the check.
mod common;
use common::*;
use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use sqlite_parcheck::check_file;

fn path(t: &Temp, suffix: &str) -> std::path::PathBuf {
    let mut p = t.0.clone().into_os_string();
    p.push(suffix);
    p.into()
}

/// The same database before and after a transaction.
fn versions(page: usize) -> (Vec<u8>, Vec<u8>) {
    let t = Temp::new("versions");
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(&format!(
        "PRAGMA page_size = {page}; PRAGMA journal_mode = WAL; CREATE TABLE t(a, b); CREATE INDEX i ON t(b);
         INSERT INTO t VALUES (1, 'x'); PRAGMA wal_checkpoint(TRUNCATE);"
    ))
    .unwrap();
    let old = std::fs::read(&t.0).unwrap();
    c.execute_batch("INSERT INTO t VALUES (2, 'y'), (3, zeroblob(700)); PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    let new = std::fs::read(&t.0).unwrap();
    assert_eq!(old[16..18], ((page % 65535) as u16).to_be_bytes());
    (old, new)
}

fn sum(b: &[u8], mut s: (u32, u32), big: bool) -> (u32, u32) {
    let word = |w: &[u8]| {
        let w = w.try_into().unwrap();
        if big { u32::from_be_bytes(w) } else { u32::from_le_bytes(w) }
    };
    for c in b.chunks(8) {
        s.0 = s.0.wrapping_add(word(&c[..4])).wrapping_add(s.1);
        s.1 = s.1.wrapping_add(word(&c[4..])).wrapping_add(s.0);
    }
    s
}

fn put(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Makes the checksums right again, as far as whole frames go.
fn seal(log: &mut [u8], page: usize, big: bool) {
    let mut s = sum(&log[..24], (0, 0), big);
    put(log, 24, s.0);
    put(log, 28, s.1);
    for f in log[32..].chunks_exact_mut(24 + page) {
        s = sum(&f[24..], sum(&f[..8], s, big), big);
        put(f, 16, s.0);
        put(f, 20, s.1);
    }
}

/// Every page of `db`, the last with the mark of a commit.
fn log_of(db: &[u8], page: usize, big: bool) -> Vec<u8> {
    let mut log = vec![0; 32];
    put(&mut log, 0, 0x377f_0682 | u32::from(big));
    put(&mut log, 4, 3_007_000);
    put(&mut log, 8, page as u32);
    put(&mut log, 16, 0x1234_5678);
    put(&mut log, 20, 0x9abc_def0);
    let n = db.len() / page;
    for (i, p) in db.chunks(page).enumerate() {
        let mut f = [0; 24];
        put(&mut f, 0, i as u32 + 1);
        put(&mut f, 4, if i + 1 == n { n as u32 } else { 0 });
        put(&mut f, 8, 0x1234_5678);
        put(&mut f, 12, 0x9abc_def0);
        log.extend(f);
        log.extend(p);
    }
    seal(&mut log, page, big);
    log
}

/// The number of rows, if there is nothing wrong.
fn ours(db: &[u8], log: &[u8]) -> Result<u64, String> {
    let t = Temp::new("ours");
    std::fs::write(&t.0, db).unwrap();
    std::fs::write(path(&t, "-wal"), log).unwrap();
    let o = check_file(&t.0)?;
    match o.errors.is_empty() && !o.incomplete {
        true => Ok(o.stats.rows),
        false => Err(format!("{:?} {:?}", o.errors, o.notes)),
    }
}

fn theirs(db: &[u8], log: &[u8]) -> Result<u64, String> {
    let t = Temp::new("theirs");
    std::fs::write(&t.0, db).unwrap();
    std::fs::write(path(&t, "-wal"), log).unwrap();
    let rows = || {
        let c = Connection::open_with_flags(&t.0, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let verdict: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        let rows: i64 = c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))?;
        Ok((verdict, rows as u64))
    };
    match rows().map_err(|e: rusqlite::Error| e.to_string())? {
        (v, rows) if v == "ok" => Ok(rows),
        (v, _) => Err(v),
    }
}

/// Logs without some pages that the file does not have either.
fn lacks_pages(verdict: &Result<u64, String>) -> bool {
    verdict.as_ref().is_err_and(|e| e.starts_with("[] ") && e.contains("the file ends before"))
}

/// Compares many logs; returns how many times each number of rows was seen, and how many errors.
fn agree(db: &[u8], logs: &[(String, Vec<u8>)]) -> ([usize; 4], usize) {
    let results: Vec<_> = logs.par_iter().map(|(what, l)| (what, ours(db, l), theirs(db, l))).collect();
    let bad: Vec<_> = results
        .iter()
        .filter(|(_, a, b)| !lacks_pages(a) && (a.is_err() != b.is_err() || a.is_ok() && a != b))
        .collect();
    assert!(bad.is_empty(), "{} of {}: {:#?}", bad.len(), logs.len(), &bad[..bad.len().min(9)]);
    let mut seen = ([0; 4], 0);
    for (_, a, _) in &results {
        match a {
            Ok(n) => seen.0[*n as usize] += 1,
            Err(_) => seen.1 += 1,
        }
    }
    seen
}

#[test]
fn page_sizes() {
    for page in (9..=16).map(|n| 1usize << n) {
        let (old, new) = versions(page);
        for big in [false, true] {
            let log = log_of(&new, page, big);
            assert_eq!(agree(&old, &[(format!("{page} {big}"), log)]), ([0, 0, 0, 1], 0));
        }
        assert_eq!(agree(&old, &[("none".into(), vec![])]), ([0, 1, 0, 0], 0));
    }
    // What is no size of a page.
    let (old, _) = versions(1024);
    for size in 0..=u16::MAX {
        let ok = size == 1 || size >= 512 && size.is_power_of_two();
        if !ok && (size < 1100 || size % 256 == 0) {
            let mut b = old.clone();
            b[16..18].copy_from_slice(&size.to_be_bytes());
            assert!(ours(&b, &[]).is_err() && theirs(&b, &[]).is_err(), "{size}");
        }
    }
    // Reserved bytes: 480 must remain.
    let (old, _) = versions(512);
    for n in 0..=255 {
        let mut b = old.clone();
        b[20] = n;
        assert_eq!(ours(&b, &[]).is_ok(), theirs(&b, &[]).is_ok(), "{n}");
        let refused = ours(&b, &[]).is_err_and(|e| e.contains("invalid page size"));
        assert_eq!(refused, n > 32, "{n}");
    }
}

/// A damaged log must not make the program take memory for pages that cannot be there.
#[test]
fn far_too_many_pages() {
    let page = 512;
    let (old, new) = versions(page);
    // The pages of the file, and of the log.
    let there = ((old.len() + new.len()) / page) as u32;
    for (pages, refused) in [(there + 1, false), (there + (1 << 20), false), (there + (1 << 20) + 1, true), (!0, true)]
    {
        let mut db = new.clone();
        put(&mut db, 28, pages);
        let mut log = log_of(&db, page, false);
        let last = log.len() - 24 - page;
        put(&mut log, last + 4, pages);
        seal(&mut log, page, false);
        let e = ours(&old, &log).unwrap_err();
        assert_eq!(e.contains(&format!("the write-ahead log says there are {pages} pages")), refused, "{pages}: {e}");
    }
}

#[test]
fn every_byte_of_a_log() {
    let page = 512;
    let (old, new) = versions(page);
    for big in [false, true] {
        let log = log_of(&new, page, big);
        let mut logs = vec![];
        let frames = (log.len() - 32) / (24 + page);
        let fields = (0..32).chain((0..frames).flat_map(|f| (0..28).map(move |i| 32 + f * (24 + page) + i)));
        for at in fields {
            for v in [0, 1, 2, 3, 0x7f, 0x80, 0x82, 0x83, 0xff, log[at] ^ 1, log[at] ^ 0x10] {
                let mut l = log.clone();
                l[at] = v;
                logs.push((format!("byte {at} is {v}"), l.clone()));
                // The same with checksums that fit, in both byte orders.
                for order in [false, true] {
                    seal(&mut l, page, order);
                    logs.push((format!("byte {at} is {v}, sealed {order}"), l.clone()));
                }
            }
        }
        // The sizes of pages in the log only.
        for shift in 0..32 {
            let mut l = log.clone();
            put(&mut l, 8, 1 << shift);
            seal(&mut l, page, big);
            logs.push((format!("page size {}", 1u32 << shift), l));
        }
        for size in [0, 1, 2, 3, 511, 513, 768, 1000, 1023, 1536, 24, 0x8000_0200, 0x0002_0200] {
            let mut l = log.clone();
            put(&mut l, 8, size);
            seal(&mut l, page, big);
            logs.push((format!("page size {size}"), l));
        }
        logs.extend((0..=log.len()).map(|n| (format!("{n} bytes"), log[..n].to_vec())));
        let (rows, errors) = agree(&old, &logs);
        println!("{} logs: {} old, {} new, {errors} refused", logs.len(), rows[1], rows[3]);
        assert!(rows[1] > 1000 && rows[3] > 20 && errors > 5);
    }
}

#[test]
fn several_commits() {
    let page = 512;
    let (old, new) = versions(page);
    let (n, frame) = (new.len() / page, 24 + page);
    let mut logs = vec![];
    // The new pages, and then the old ones, which are fewer: the last commit counts.
    let (first, second) = (log_of(&new, page, false), log_of(&old, page, false));
    let mut both = [&first[..], &second[32..]].concat();
    seal(&mut both, page, false);
    logs.extend((0..=both.len() / 40).map(|i| (format!("{} bytes", i * 40), both[..i * 40].to_vec())));
    logs.push(("both".into(), both.clone()));
    // Commits at any place, with any size.
    for at in 0..n {
        for size in 0..n as u32 + 3 {
            let mut l = first.clone();
            put(&mut l, 32 + at * frame + 4, size);
            seal(&mut l, page, false);
            logs.push((format!("commit of {size} pages at {at}"), l));
        }
        // A page more than once, or not at all.
        for number in 0..n as u32 + 3 {
            let mut l = first.clone();
            put(&mut l, 32 + at * frame, number);
            seal(&mut l, page, false);
            logs.push((format!("frame {at} is page {number}"), l));
        }
    }
    let (rows, errors) = agree(&old, &logs);
    println!("{rows:?} {errors}");
    assert!(rows[1] > 1 && rows[3] > 1 && errors > 1);
}

/// However long the log is, only a commit makes its pages count.
#[test]
fn long_transaction() {
    let page = 512;
    let (old, new) = versions(page);
    let one = log_of(&new, page, false);
    let mut long = one[..32].to_vec();
    while long.len() < 2600 * (24 + page) {
        long.extend(&one[32..]);
        let last = long.len() - (24 + page);
        put(&mut long, last + 4, 0);
    }
    let frames = (long.len() - 32) / (24 + page);
    let mut logs = vec![];
    for commit in [None, Some(frames - 1), Some(frames / 2)] {
        let mut l = long.clone();
        if let Some(c) = commit {
            put(&mut l, 32 + c * (24 + page) + 4, (new.len() / page) as u32);
        }
        seal(&mut l, page, false);
        for n in [1, 999, 1000, 1001, 1024, 2047, frames / 2, frames / 2 + 1, frames - 1, frames] {
            logs.push((format!("{n} of {frames} frames, commit {commit:?}"), l[..32 + n * (24 + page)].to_vec()));
        }
    }
    let (rows, errors) = agree(&old, &logs);
    // With the commit in the middle, four of them are long enough, and with the one at the end, only the whole log.
    assert_eq!((rows[1], rows[3], errors), (25, 5, 0));
}

/// SQLite takes an empty file for an empty database and deletes the log, with all that is in it.
#[test]
fn log_of_an_empty_file() {
    let (_, new) = versions(512);
    let log = log_of(&new, 512, false);
    for db in [&[][..], b"S"] {
        let t = Temp::new("empty");
        std::fs::write(&t.0, db).unwrap();
        std::fs::write(path(&t, "-wal"), &log).unwrap();
        assert!(check_file(&t.0).is_err_and(|e| e.contains("SQLite would delete")));
        assert_eq!(sqlite_verdict(&t.0), Ok(vec![]));
        assert!(!path(&t, "-wal").exists());
        // Without a commit, nothing is lost.
        std::fs::write(path(&t, "-wal"), &log[..600]).unwrap();
        assert_eq!(check_file(&t.0).unwrap().error_count, 0);
    }
}

/// A log that claims to have more pages than there could be memory for.
#[test]
fn too_many_pages() {
    let (old, new) = versions(512);
    for n in [new.len() as u32 / 512 + 1, 100_000, 1 << 21, 0x7fff_fffe, u32::MAX] {
        let mut log = log_of(&new, 512, false);
        let last = log.len() - 512 - 24;
        put(&mut log, last + 4, n);
        seal(&mut log, 512, false);
        // The number in the header is right, and smaller.
        assert_eq!(agree(&old, &[(format!("{n} pages"), log.clone())]), ([0, 0, 0, 1], 0), "{n}");
        put(&mut log, 32 + 24 + 28, n);
        seal(&mut log, 512, false);
        let (ours, theirs) = (ours(&old, &log), theirs(&old, &log));
        assert!(ours.is_err(), "{n}: {ours:?}, SQLite: {theirs:?}");
    }
}

/// Files that end too early, with logs that hold some of the pages.
#[test]
fn missing_pages() {
    for page in [512, 1024] {
        let (old, new) = versions(page);
        let (n, frame) = (new.len() / page, 24 + page);
        let full = log_of(&new, page, false);
        let mut sound = 0;
        for len in (old.len().min(2 * page)..=new.len()).step_by(page / 2) {
            // Any one page is missing in the log, or all after it.
            let without = |i: usize| [&full[..32 + i * frame], &full[32 + (i + 1) * frame..]].concat();
            let mut logs = vec![("complete".into(), full.clone()), ("none".into(), vec![])];
            for i in 1..n - 1 {
                let mut one = without(i);
                seal(&mut one, page, false);
                logs.push((format!("{len} bytes, page {} is not in the log", i + 1), one));
                let mut rest = full[..32 + i * frame].to_vec();
                put(&mut rest, 32 + (i - 1) * frame + 4, n as u32);
                seal(&mut rest, page, false);
                logs.push((format!("{len} bytes, {i} pages in the log"), rest));
            }
            let (rows, _) = agree(&new[..len], &logs);
            sound += rows.iter().sum::<usize>();
        }
        assert!(sound > 10, "{sound}");
    }
}

fn theirs_or_empty(db: &[u8]) -> bool {
    let t = Temp::new("length");
    std::fs::write(&t.0, db).unwrap();
    sqlite_verdict(&t.0) == Ok(vec![])
}

/// Every length of a file.
#[test]
fn every_length() {
    let (_, new) = versions(512);
    let variants: Vec<_> = (0..=new.len()).map(|n| (format!("{n} bytes"), new[..n].to_vec())).collect();
    let verdicts: Vec<_> = variants.par_iter().map(|(_, b)| (b.len(), ours(b, &[]))).collect();
    for (n, v) in verdicts {
        // SQLite may accept the file if only a part of the last page is missing, or report an I/O error.
        let partly = new.len() - 512 < n && n < new.len();
        assert_eq!((v.is_ok(), lacks_pages(&v)), (n < 2 || n == new.len(), partly), "{n} bytes: {v:?}");
        // On Unix, SQLite takes a single byte for an empty file, as it writes one itself on some systems.
        if !partly && (n != 1 || cfg!(unix)) {
            assert_eq!(v.is_ok(), theirs_or_empty(&new[..n]), "{n} bytes");
        }
    }
}

/// SQLite looks for the log and the journal next to the file that a link leads to.
#[cfg(unix)]
#[test]
fn links() {
    use std::os::unix::fs::symlink;
    let (old, new) = versions(512);
    let t = Temp::new("target");
    std::fs::write(&t.0, &old).unwrap();
    std::fs::write(path(&t, "-wal"), log_of(&new, 512, false)).unwrap();
    let dir = std::env::temp_dir().join(format!("parcheck-links-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("real")).unwrap();
    let (first, second, folder) = (dir.join("first.db"), dir.join("real/second.db"), dir.join("folder"));
    symlink(&t.0, &first).unwrap();
    symlink("../first.db", &second).unwrap();
    symlink("real", &folder).unwrap();
    let links = [first, second, folder.join("second.db")];
    for link in &links {
        assert_eq!(check_file(link).unwrap().stats.rows, 3);
        // These belong to nothing.
        for s in ["-wal", "-journal"] {
            let mut p = link.clone().into_os_string();
            p.push(s);
            std::fs::write(p, &crashed("")[1].1).unwrap();
        }
        assert_eq!(check_file(link).unwrap().stats.rows, 3);
    }
    let (db, journal) = &crashed("PRAGMA synchronous = OFF")[1];
    std::fs::remove_file(path(&t, "-wal")).unwrap();
    std::fs::write(&t.0, db).unwrap();
    std::fs::write(path(&t, "-journal"), journal).unwrap();
    for link in &links {
        assert_eq!(check_file(link).unwrap().stats.rows, 500);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// What cannot be read may matter. A folder in place of a file cannot be read by anyone.
#[test]
fn unreadable_files() {
    let (old, _) = versions(512);
    for s in ["-wal", "-journal"] {
        let t = Temp::new("unreadable");
        std::fs::write(&t.0, &old).unwrap();
        assert_eq!(check_file(&t.0).unwrap().error_count, 0);
        std::fs::create_dir(path(&t, s)).unwrap();
        let r = check_file(&t.0);
        std::fs::remove_dir(path(&t, s)).unwrap();
        assert!(r.is_err_and(|e| e.contains("cannot ")), "{s}");
    }
    assert!(check_file(&std::env::temp_dir()).is_err_and(|e| e.contains("not a regular file")));
}

/// Opening a pipe would wait forever.
#[cfg(unix)]
#[test]
fn pipes() {
    let t = Temp::new("pipe");
    assert!(std::process::Command::new("mkfifo").arg(&t.0).status().unwrap().success());
    assert!(check_file(&t.0).is_err_and(|e| e.contains("not a regular file")));
}

/// Copies of a database and its journal in the middle of a transaction, as if the power had failed.
fn crashed(setup: &str) -> Vec<(Vec<u8>, Vec<u8>)> {
    let t = Temp::new("crashed");
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(&format!(
        "PRAGMA page_size = 512; {setup}; CREATE TABLE t(a PRIMARY KEY, b); CREATE INDEX i ON t(b);
         WITH n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 500) INSERT INTO t SELECT x, x * 7 % 501 FROM n;
         PRAGMA cache_size = 2; BEGIN;"
    ))
    .unwrap();
    let steps = [
        "UPDATE t SET b = b + 1000 WHERE a % 3 = 0",
        "DELETE FROM t WHERE a > 200",
        "CREATE TABLE u AS SELECT * FROM t; CREATE INDEX k ON u(b, a)",
        "DROP TABLE t; INSERT INTO u SELECT a, zeroblob(2000) FROM u",
    ];
    let copy = |sql: &&str| {
        c.execute_batch(sql).unwrap();
        (std::fs::read(&t.0).unwrap(), std::fs::read(path(&t, "-journal")).unwrap())
    };
    steps.iter().map(copy).collect()
}

/// Our verdict about a database with this journal, and then SQLite's, which changes both.
fn with_journal(db: &[u8], journal: &[u8], log: Option<&[u8]>) -> (Result<bool, String>, bool) {
    let t = Temp::new("journal");
    std::fs::write(&t.0, db).unwrap();
    std::fs::write(path(&t, "-journal"), journal).unwrap();
    if let Some(log) = log {
        std::fs::write(path(&t, "-wal"), log).unwrap();
    }
    let ours = check_file(&t.0);
    assert!(std::fs::read(&t.0).unwrap() == db && std::fs::read(path(&t, "-journal")).unwrap() == journal);
    if let Ok(o) = &ours {
        assert!(!o.incomplete && !o.changed, "{:?}", o.notes);
    }
    (ours.map(|o| o.error_count == 0), sqlite_verdict(&t.0) == Ok(vec![]))
}

/// A database is checked as SQLite leaves it when it undoes an unfinished transaction.
#[test]
fn unfinished_transactions() {
    let (mut without, mut damaged) = (0, 0);
    for setup in ["PRAGMA synchronous = OFF", "PRAGMA synchronous = FULL", "PRAGMA auto_vacuum = 1"] {
        for (i, (db, journal)) in crashed(setup).iter().enumerate() {
            let what = format!("{setup}, {i}");
            assert_eq!(with_journal(db, journal, None), (Ok(true), true), "{what}");
            // The file alone is another matter.
            let alone = with_journal(db, &[], None);
            assert_eq!(alone.0, Ok(alone.1), "{what}, alone");
            without += u32::from(!alone.1);
            // Damage does not go away if it is in a page that the transaction did not change, or in the journal.
            for at in (0..db.len()).step_by(1777) {
                let mut b = db.clone();
                b[at] ^= 0x55;
                let (ours, theirs) = with_journal(&b, journal, None);
                assert!(
                    ours == Ok(theirs) || ours.is_err() && !theirs,
                    "{what}, byte {at}: {ours:?}, SQLite: {theirs}"
                );
                damaged += u32::from(!theirs);
            }
            for at in (0..journal.len()).step_by(3001) {
                let mut j = journal.clone();
                j[at] ^= 0x55;
                let (ours, theirs) = with_journal(db, &j, None);
                assert!(
                    ours == Ok(theirs) || ours.is_err() && !theirs,
                    "{what}, journal {at}: {ours:?}, SQLite: {theirs}"
                );
                damaged += u32::from(!theirs);
            }
        }
    }
    println!("{without} damaged without the journal, {damaged} damaged");
    assert!(without >= 6 && damaged > 20, "{without}, {damaged}");
    // And with a write-ahead log on top of that.
    let (_, new) = versions(512);
    let log = log_of(&new, 512, false);
    for (db, journal) in crashed("PRAGMA synchronous = OFF") {
        assert_eq!(with_journal(&db, &journal, Some(&log)), (Ok(true), true));
        let part = with_journal(&db, &journal, Some(&log[..32 + 536]));
        assert_eq!(part.0, Ok(part.1));
    }
}

/// Journals of finished transactions, and what is none.
#[test]
fn journals() {
    let (db, journal) = &crashed("PRAGMA synchronous = OFF")[1];
    let undone = |journal: &[u8]| {
        let t = Temp::new("undone");
        std::fs::write(&t.0, db).unwrap();
        std::fs::write(path(&t, "-journal"), journal).unwrap();
        check_file(&t.0).unwrap().notes.iter().any(|n| n.contains("keep both files together"))
    };
    assert!(undone(journal) && !undone(&[]) && !undone(&journal[..511]));
    for i in 0..8 {
        let mut j = journal.clone();
        j[i] ^= 1;
        assert!(!undone(&j), "byte {i}");
    }
    // What is left after a commit with journal_mode = PERSIST.
    assert!(!undone(&[&[0; 28], &journal[28..]].concat()));
    // SQLite would delete a journal next to an empty file.
    let t = Temp::new("empty");
    std::fs::write(&t.0, []).unwrap();
    std::fs::write(path(&t, "-journal"), journal).unwrap();
    assert!(check_file(&t.0).is_err_and(|e| e.contains("make a copy")));
}

/// SQLite does not always write pages that nothing uses.
#[test]
fn unused_pages() {
    let page = 512;
    let (old, _) = versions(page);
    let t = Temp::new("unused");
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(
        "PRAGMA page_size = 512; CREATE TABLE t(a); INSERT INTO t VALUES (1), (2), (3); CREATE TABLE u(a);
         INSERT INTO u VALUES (zeroblob(9000)); DROP TABLE u;",
    )
    .unwrap();
    drop(c);
    let new = std::fs::read(&t.0).unwrap();
    let (frame, full) = (24 + page, log_of(&new, page, false));
    let mut seen = [0; 2];
    for i in old.len() / page..new.len() / page - 1 {
        let mut log = [&full[..32 + i * frame], &full[32 + (i + 1) * frame..]].concat();
        seal(&mut log, page, false);
        let (ours, theirs) = (ours(&old, &log), theirs(&old, &log));
        assert_eq!((ours.is_ok(), ours.is_ok()), (theirs == Ok(3), ours == Ok(3)), "without page {}", i + 1);
        seen[usize::from(ours == Ok(3))] += 1;
    }
    // One of them lists the others.
    assert!(seen[0] <= 1 && seen[1] > 10, "{seen:?}");
}

/// SQLite does not open a log that is a link, and nothing useful can come from a pipe.
#[cfg(unix)]
#[test]
fn odd_logs() {
    let (old, new) = versions(512);
    for suffix in ["-wal", "-journal"] {
        let t = Temp::new("odd");
        std::fs::write(&t.0, &old).unwrap();
        let (log, real) = (path(&t, suffix), path(&t, "-real"));
        std::os::unix::fs::symlink(&real, &log).unwrap();
        // It leads nowhere.
        assert_eq!(check_file(&t.0).unwrap().error_count, 0);
        std::fs::write(&real, log_of(&new, 512, false)).unwrap();
        assert!(check_file(&t.0).is_err_and(|e| e.contains("symbolic link")));
        assert!(sqlite_verdict(&t.0).is_err());
        std::fs::remove_file(&log).unwrap();
        std::fs::remove_file(&real).unwrap();
        assert!(std::process::Command::new("mkfifo").arg(&log).status().unwrap().success());
        assert!(check_file(&t.0).is_err_and(|e| e.contains("not a regular file")));
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        assert!(check_file(&t.0).is_err_and(|e| e.contains("not a regular file")));
        std::fs::remove_dir(&log).unwrap();
    }
}
