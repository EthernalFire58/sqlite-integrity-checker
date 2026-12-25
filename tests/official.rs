//! Compares the verdict with SQLite's on databases that the SQLite developers made to test SQLite:
//! an independent collection, most of it damaged on purpose. See tests/sqlite_suite/run.sh.
mod common;
use common::*;
use rayon::prelude::*;
use rusqlite::Connection;
use sqlite_parcheck::check_file;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The suite moves the page that SQLite sets aside for locks from 1 GiB to 64 KiB, so that small
/// files have one. To a normal SQLite that is a page that nothing uses.
fn moved_lock_page(file: &[u8], errors: &[String]) -> bool {
    let size = match u32::from(u16::from_be_bytes([file[16], file[17]])) {
        1 => 65536,
        n => n,
    };
    *errors == [format!("page {}: never used", 65536 / size + 1)]
}

fn compare(name: &str, path: &Path, bytes: &[u8]) -> Result<&'static str, String> {
    let ours = check_file(path);
    // SQLite may write to the file, so it has to be the second.
    let theirs = sqlite_verdict(path);
    let sound = theirs == Ok(vec![]);
    match ours {
        Err(_) if !sound => Ok("damaged, here: could not be checked at all"),
        Ok(o) if !sound && o.error_count > 0 => Ok("damaged for both"),
        Ok(o) if !sound && o.incomplete => Ok("damaged, here: could not be checked completely"),
        Ok(o) if sound && o.error_count == 0 && !o.incomplete => match trouble(path) {
            Ok(()) => Ok("sound for both"),
            Err(e) => Err(format!("{name}: sound for both, but {e}")),
        },
        Ok(o) if sound && o.error_count == 0 && o.notes.iter().any(|n| n.contains("virtual table")) => {
            Ok("sound, here: virtual tables not checked")
        }
        Ok(o) if sound && o.error_count == 0 => Ok("sound, here: could not be checked completely"),
        Ok(o) if sound && damaged_words(path, &o.errors) => Ok("sound, but a full-text search does not work"),
        // SQLite does not use these parts now. Those who made the files say in their names that they are damaged.
        Ok(o)
            if sound
                && ["fts3corrupt", "fts3fuzz"].iter().any(|n| name.contains(n))
                && of_old_index(path, &o.errors) =>
        {
            Ok("sound, but an index was damaged on purpose")
        }
        Ok(o) if sound && broken_later(path, &o.errors) => Ok("sound, but it breaks later"),
        Ok(o) if sound && moved_lock_page(bytes, &o.errors) => Ok("sound, but with a lock page elsewhere"),
        o => Err(format!("{name}\n  here: {:?}\n  SQLite: {theirs:?}", o.map(|o| (o.errors, o.notes)))),
    }
}

/// The FTS3 and FTS4 tables that all of these errors are about.
fn old_indexes(path: &Path, errors: &[String]) -> Option<BTreeSet<String>> {
    let c = Connection::open(path).unwrap();
    let is = "SELECT count(*) FROM sqlite_schema WHERE name = ? AND lower(sql) LIKE 'create virtual table%using fts_%'
              AND lower(sql) NOT LIKE '%using fts5%'";
    let mut is = c.prepare(is).unwrap();
    let mut name = |e: &String| {
        let name = e.split_once(": ")?.0;
        let simple = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        (simple && is.query_row([name], |r| r.get::<_, i64>(0)).unwrap() == 1).then(|| name.to_string())
    };
    errors.iter().map(&mut name).collect()
}

fn of_old_index(path: &Path, errors: &[String]) -> bool {
    old_indexes(path, errors).is_some_and(|n| !n.is_empty())
}

/// Whether SQLite shows that all full-text indexes with errors are damaged, although its check says otherwise.
fn damaged_words(path: &Path, errors: &[String]) -> bool {
    old_indexes(path, errors).is_some_and(|n| !n.is_empty() && n.iter().all(|n| fts3::unusable(path, n).is_some()))
}

type Wal = Option<Vec<u8>>;

/// Calls `f` with the name and content of every database.
fn every_database(f: impl Fn(&str, &[u8], Wal) + Sync) {
    let dirs = std::env::var("SQLITE_CORPUS").expect("SQLITE_CORPUS must list directories");
    let mut files: Vec<PathBuf> = std::env::split_paths(&dirs)
        .flat_map(|d| std::fs::read_dir(&d).unwrap_or_else(|e| panic!("{}: {e}", d.display())))
        .map(|f| f.unwrap().path())
        .filter(|f| f.extension().is_some_and(|e| e == "db") && f.is_file())
        .collect();
    files.sort();
    // SQLite's collections of damaged files keep them in a table.
    let (packed, single): (Vec<_>, Vec<_>) =
        files.into_iter().partition(|f| f.file_name().unwrap().to_string_lossy().starts_with("fuzzdata"));
    for p in &packed {
        let c = Connection::open(p).unwrap();
        let mut q = c.prepare("SELECT dbid, dbcontent FROM db WHERE dbcontent IS NOT NULL").unwrap();
        let all: Vec<(i64, Vec<u8>)> =
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<_, _>>().unwrap();
        all.par_iter().for_each(|(id, b)| f(&format!("{} {id}", p.display()), b, None));
    }
    single.par_iter().for_each(|p| {
        let wal = p.with_extension("db-wal");
        f(&p.display().to_string(), &std::fs::read(p).unwrap(), std::fs::read(wal).ok());
    });
}

fn write(bytes: &[u8], wal: Wal) -> Temp {
    let t = Temp::new("official");
    std::fs::write(&t.0, bytes).unwrap();
    if let Some(w) = wal {
        std::fs::write(t.0.with_extension("db-wal"), w).unwrap();
    }
    t
}

fn finish(what: &str, kinds: &BTreeMap<&str, u32>, mut wrong: Vec<String>) {
    println!("{what}:");
    for (k, n) in kinds {
        println!("{n:7}  {k}");
    }
    let n = wrong.len();
    wrong.truncate(std::env::var("SHOW").map_or(20, |n| n.parse().unwrap()));
    assert!(n == 0, "{n} differ\n{}", wrong.join("\n"));
    assert!(kinds.get("damaged for both") > Some(&500), "too few files");
}

#[test]
#[ignore = "needs the files that tests/sqlite_suite/run.sh collects"]
fn same_verdict_as_sqlite() {
    let result = Mutex::new((BTreeMap::new(), vec![]));
    every_database(|name, bytes, wal| {
        let r = compare(name, &write(bytes, wal).0, bytes);
        let mut all = result.lock().unwrap();
        match r {
            Ok(kind) => *all.0.entry(kind).or_default() += 1,
            Err(e) => all.1.push(e),
        }
    });
    let (kinds, wrong) = result.into_inner().unwrap();
    finish("unchanged", &kinds, wrong);
}

/// The sound ones of these databases once more, but with a few bytes overwritten.
#[test]
#[ignore = "needs the files that tests/sqlite_suite/run.sh collects"]
fn same_verdict_after_damage() {
    let result = Mutex::new((BTreeMap::new(), vec![]));
    let env = |name: &str, default: u64| std::env::var(name).map_or(default, |v| v.parse().unwrap());
    let (seed, rounds) = (env("FUZZ_SEED", 0), env("DAMAGE_ROUNDS", 3));
    every_database(|name, bytes, wal| {
        // With a WAL file, much of the damage would be to pages that are not in use.
        if wal.is_some() || bytes.len() < 512 {
            return;
        }
        let o = check_file(&write(bytes, None).0);
        if !o.is_ok_and(|o| o.error_count == 0 && !o.incomplete) {
            return;
        }
        for i in 0..rounds {
            // Without the directory, so that the same seed does the same everywhere.
            let hash = name
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .bytes()
                .fold(seed << 8 | i, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
            let mut b = bytes.to_vec();
            if i % 2 == 0 {
                damage(&mut Rng(hash), &mut b)
            } else {
                damage_sql(&mut Rng(hash), &mut b)
            }
            let t = write(&b, None);
            let ours = check_file(&t.0);
            let theirs = sqlite_verdict(&t.0);
            let alarm = ours.as_ref().map_or(true, |o| o.error_count > 0 || o.incomplete);
            let mut all = result.lock().unwrap();
            let kind = match (theirs == Ok(vec![]), alarm) {
                (false, true) if ours.as_ref().is_ok_and(|o| o.error_count == 0) => {
                    "damaged, here: could not be checked completely"
                }
                (false, true) => "damaged for both",
                (true, false) => {
                    if let Err(e) = trouble(&t.0) {
                        if let Ok(dir) = std::env::var("FUZZ_KEEP") {
                            let file = Path::new(name).file_name().unwrap().display();
                            std::fs::write(format!("{dir}/{seed}-{i}-{file}"), &b).unwrap();
                        }
                        all.1.push(format!("{name} seed {seed} round {i}: sound for both, but {e}"));
                    }
                    "no harm for both"
                }
                (true, true) => {
                    if let (Ok(o), true) = (&ours, rounds > 3) {
                        println!(
                            "only here: {name} seed {seed} round {i}: {:?}",
                            o.errors.iter().chain(&o.notes).next()
                        );
                    }
                    "damaged only here"
                }
                (false, false) => {
                    let notes = ours.map(|o| o.notes);
                    if let Ok(dir) = std::env::var("FUZZ_KEEP") {
                        let file = Path::new(name).file_name().unwrap().display();
                        std::fs::write(format!("{dir}/{seed}-{i}-{file}"), &b).unwrap();
                    }
                    all.1.push(format!("{name} seed {seed} round {i}: missed {theirs:?}, notes {notes:?}"));
                    continue;
                }
            };
            *all.0.entry(kind).or_default() += 1;
        }
    });
    let (kinds, wrong) = result.into_inner().unwrap();
    finish("damaged", &kinds, wrong);
}
