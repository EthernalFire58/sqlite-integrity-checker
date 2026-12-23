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

/// Compares many logs; returns how many times each number of rows was seen, and how many errors.
fn agree(db: &[u8], logs: &[(String, Vec<u8>)]) -> ([usize; 4], usize) {
    let results: Vec<_> = logs.par_iter().map(|(what, l)| (what, ours(db, l), theirs(db, l))).collect();
    let bad: Vec<_> = results.iter().filter(|(_, a, b)| a.is_err() != b.is_err() || a.is_ok() && a != b).collect();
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
    // The database itself may still be empty.
    assert_eq!(ours(&[], &first), Ok(3));
}

#[test]
fn journals() {
    let (old, _) = versions(512);
    let t = Temp::new("journal");
    std::fs::write(&t.0, &old).unwrap();
    let magic = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    let refused = |journal: &[u8]| {
        std::fs::write(path(&t, "-journal"), journal).unwrap();
        check_file(&t.0).is_err_and(|e| e.contains("journal"))
    };
    let full = [&magic[..], &[0; 600]].concat();
    assert!(refused(&full) && refused(&magic));
    for i in 0..8 {
        assert!(!refused(&full[..i]), "{i} bytes");
        let mut j = full.clone();
        j[i] ^= 1;
        assert!(!refused(&j), "byte {i}");
    }
    // What is left after a commit with journal_mode = PERSIST.
    assert!(!refused(&[0; 600]));
}
