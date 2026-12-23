//! Databases that SQLite considers sound must be reported as sound.
mod common;
use common::*;
use rusqlite::Connection;
use sqlite_parcheck::check_file;

fn assert_sound(what: &str, t: &Temp) -> Vec<String> {
    assert_eq!(sqlite_verdict(&t.0), Ok(vec![]), "{what}: the test database itself is broken");
    let o = check_file(&t.0).unwrap();
    assert!(o.errors.is_empty(), "{what}: {:#?}", &o.errors[..o.errors.len().min(8)]);
    assert!(!o.changed, "{what}");
    assert_eq!(o.incomplete, !o.notes.is_empty(), "{what}: {:?}", o.notes);
    o.notes
}

#[test]
fn every_schema() {
    for (name, sql) in schemas() {
        for seed in 0..4 {
            let t = build(name, sql, seed * 1000 + 17, 1500);
            let notes = assert_sound(name, &t);
            assert_eq!(!notes.is_empty(), name == "fts", "{name}: {notes:?}");
        }
    }
}

/// Expressions that are not computed here must not cause false alarms, and must be mentioned.
#[test]
fn unknown_values() {
    let indexes = [
        ("ON t(quote(a))", true),
        ("ON t(quote(a), b)", true),
        ("ON t(b, json_array(a, b), c)", true),
        ("ON t(lower(a), quote(b), c)", true),
        ("ON t(b) WHERE quote(a) > '5'", true),
        ("ON t(lower(a), b) WHERE quote(a) > '5'", true),
        ("ON t(g)", true),
        ("ON t(h, b)", false),
        ("ON t(b, c)", false),
        ("ON t(lower(a), b)", false),
    ];
    for (rowid, pk) in [("", "id INTEGER PRIMARY KEY"), ("WITHOUT ROWID", "id TEXT PRIMARY KEY")] {
        for (on, noted) in indexes {
            let t = Temp::new("unknown");
            Connection::open(&t.0)
                .unwrap()
                .execute_batch(&format!(
                    "CREATE TABLE t({pk}, a TEXT, b INT, c REAL, g AS (quote(b)), h AS (quote(a)) STORED) {rowid};
                     CREATE INDEX i {on};
                     WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
                       INSERT INTO t(id, a, b, c) SELECT i, char(60 + i % 60) || i, i * 7 % 100, i / 4.0 FROM n;"
                ))
                .unwrap();
            let notes = assert_sound(on, &t);
            assert_eq!(notes.iter().any(|n| n.starts_with("i: ")), noted, "{on} {rowid}: {notes:?}");
        }
    }
}

#[test]
fn after_vacuum_and_empty() {
    let t = build("vacuum", schemas()[0].1, 5, 800);
    Connection::open(&t.0).unwrap().execute_batch("DELETE FROM t WHERE id % 3; VACUUM; DELETE FROM t").unwrap();
    assert_sound("vacuum", &t);
    let e = Temp::new("empty");
    std::fs::write(&e.0, b"").unwrap();
    assert_eq!(check_file(&e.0).unwrap().error_count, 0);
}

/// Values whose conversion or comparison is easy to get wrong.
#[test]
fn delicate_values() {
    let t = Temp::new("delicate");
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(
        "CREATE TABLE t(k TEXT COLLATE NOCASE PRIMARY KEY, n INT, r REAL) WITHOUT ROWID;
         CREATE INDEX i1 ON t(n); CREATE INDEX i2 ON t(r); CREATE INDEX i3 ON t(k COLLATE BINARY);
         INSERT INTO t VALUES('abc', '1' || char(0) || 'x', -0.0), ('d', 9223372036854775807, 9007199254740993),
           ('e', 9223372036854775808, 1e999), ('f', '0x10', -1e999), ('g', '1e400', 1e-320), ('h', ' 12 ', 0.0),
           ('i', x'00', 123456789012345678), ('', NULL, NULL), ('j', '3500000000000000.2500001', '.1');
         UPDATE t SET k = 'ABC' WHERE k = 'abc'; UPDATE t SET k = upper(k), n = n WHERE k > 'd';
         ALTER TABLE t ADD COLUMN d1 REAL DEFAULT 0.12345678901234567891234;
         ALTER TABLE t ADD COLUMN d2 INT DEFAULT 99999999999999999999;
         ALTER TABLE t ADD COLUMN d3 REAL DEFAULT 1e22;
         ALTER TABLE t ADD COLUMN d4 TEXT DEFAULT 1.50;
         ALTER TABLE t ADD COLUMN d5 INT DEFAULT ' 7.0 ';
         ALTER TABLE t ADD COLUMN d6 DEFAULT x'0102';
         ALTER TABLE t ADD COLUMN d7 NUMERIC DEFAULT '3500000000000000.2500001';
         CREATE INDEX j1 ON t(d1); CREATE INDEX j2 ON t(d2); CREATE INDEX j3 ON t(d3); CREATE INDEX j4 ON t(d4);
         CREATE INDEX j5 ON t(d5, d6); CREATE INDEX j7 ON t(d7); CREATE INDEX j8 ON t(r) WHERE r > 0.12345678901234567891;",
    )
    .unwrap();
    drop(c);
    assert_sound("delicate", &t);
}

#[test]
fn reads_committed_wal_content() {
    let t = build("wal", schemas()[0].1, 9, 600);
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;").unwrap();
    let before = check_file(&t.0).unwrap().stats.rows;
    for seed in 0..5 {
        fill(&c, 100 + seed, 300, false);
    }
    // Uncommitted frames spilled to the log must be ignored.
    c.execute_batch("PRAGMA cache_size=5; BEGIN; UPDATE t SET a = a || 'zz', d = 1;").unwrap();
    let rows: u64 = {
        let c2 = Connection::open(&t.0).unwrap();
        c2.query_row("SELECT (SELECT count(*) FROM t)", [], |r| r.get::<_, i64>(0)).unwrap() as u64
    };
    let o = check_file(&t.0).unwrap();
    assert!(o.errors.is_empty(), "{:?}", o.errors);
    assert_eq!(o.stats.rows, rows);
    assert!(rows > before);
    c.execute_batch("ROLLBACK; PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    fill(&c, 300, 100, false);
    assert_sound("wal restarted", &t);
}

#[test]
fn unusable_files_are_refused() {
    let t = Temp::new("text");
    std::fs::write(
        &t.0,
        "just some text that is long enough to hold a header, but is not a database at all, honestly, really not",
    )
    .unwrap();
    assert!(check_file(&t.0).is_err());
    assert!(check_file(&std::env::temp_dir()).is_err());
    let t = build("hot", schemas()[0].1, 3, 100);
    let mut j = t.0.clone().into_os_string();
    j.push("-journal");
    std::fs::write(&j, [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7, 0, 0]).unwrap();
    assert!(check_file(&t.0).err().unwrap().contains("journal"));
}

/// Databases over 1 GiB skip the page that holds the lock bytes. Slow: run with --ignored.
fn beyond_lock_page(name: &str, pragma: &str) {
    let t = Temp::new(name);
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(&format!(
        "PRAGMA synchronous=OFF; PRAGMA journal_mode=OFF; {pragma}; PRAGMA cache_size=-200000;
         CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b BLOB); CREATE INDEX i ON t(a);
         BEGIN;
         WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<560000)
           INSERT INTO t SELECT i, 'name' || (i * 7919 % 560000), zeroblob(1950) FROM n;
         DELETE FROM t WHERE id % 50 = 0; COMMIT;"
    ))
    .unwrap();
    drop(c);
    assert!(std::fs::metadata(&t.0).unwrap().len() > 1 << 30);
    assert_sound(name, &t);
    // The very pages around the lock page must be covered: orphan one of them.
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch("PRAGMA writable_schema=ON; DELETE FROM sqlite_schema WHERE name='i'").unwrap();
    drop(c);
    assert!(check_file(&t.0).unwrap().errors.iter().any(|e| e.contains("never used")));
}

#[test]
#[ignore = "writes more than 1 GiB"]
fn large_plain() {
    beyond_lock_page("large", "PRAGMA page_size=4096");
}

#[test]
#[ignore = "writes more than 1 GiB"]
fn large_auto_vacuum() {
    beyond_lock_page("largeav", "PRAGMA page_size=1024; PRAGMA auto_vacuum=INCREMENTAL");
}

/// Many checks at once, from threads of rayon with a small stack.
#[test]
fn nested_parallelism() {
    use rayon::prelude::*;
    let t = build("nested", schemas()[0].1, 5, 50);
    let pool = rayon::ThreadPoolBuilder::new().num_threads(8).stack_size(256 << 10).build().unwrap();
    let ok = pool.install(|| (0..5000).into_par_iter().filter(|_| check_file(&t.0).unwrap().errors.is_empty()).count());
    assert_eq!(ok, 5000);
}
