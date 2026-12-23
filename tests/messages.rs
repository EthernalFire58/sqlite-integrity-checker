//! What the errors say: the right pages, rows and numbers, and nothing else.
mod common;
use common::*;
use rusqlite::Connection;
use rusqlite::config::DbConfig;
use sqlite_parcheck::check_file;

const PAGE: usize = 512;

fn file(sql: &str) -> Vec<u8> {
    let t = Temp::new("messages");
    let c = Connection::open(&t.0).unwrap();
    c.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
    c.execute_batch(&format!("PRAGMA page_size = {PAGE}; {sql}")).unwrap();
    drop(c);
    std::fs::read(&t.0).unwrap()
}

fn put(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

fn get(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().unwrap())
}

fn errors(b: &[u8]) -> Vec<String> {
    let t = Temp::new("message");
    std::fs::write(&t.0, b).unwrap();
    let errors = check_file(&t.0).unwrap().errors;
    assert_eq!(errors.is_empty(), sqlite_verdict(&t.0) == Ok(vec![]), "{errors:?}");
    errors
}

/// Applies a change and compares the errors, in any order.
fn expect(b: &[u8], change: impl Fn(&mut Vec<u8>), want: &[&str]) {
    let mut b = b.to_vec();
    change(&mut b);
    let mut got = errors(&b);
    got.sort();
    let mut want = want.to_vec();
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn unused_pages() {
    // Pages 2 and 3 are in use, and the following ones are free: a trunk page and its leaves.
    let b = file(
        "CREATE TABLE a(x); CREATE TABLE b(x); CREATE TABLE c(x); INSERT INTO c VALUES (zeroblob(4500)); DROP TABLE c;",
    );
    let pages = (b.len() / PAGE) as u32;
    assert!(errors(&b).is_empty());
    let (trunk, count) = (get(&b, 32), get(&b, 36));
    assert_eq!((count, pages), (9, 12));
    let at = (trunk as usize - 1) * PAGE;
    assert_eq!(get(&b, at + 4), 8);

    expect(&b, |b| put(b, 36, 8), &["freelist: size is 9 but should be 8"]);
    expect(&b, |b| (put(b, 36, 0), put(b, 32, 0)).0, &["pages 4 to 12: never used"]);
    let last = get(&b, at + 8 + 4 * 7);
    let forget = |b: &mut Vec<u8>| {
        put(b, at + 4, 7);
        put(b, 36, 8);
    };
    expect(&b, forget, &[&format!("page {last}: never used")]);
    // Two that are not neighbours.
    let leaves: Vec<u32> = (0..8).map(|i| get(&b, at + 8 + 4 * i)).collect();
    let mut sorted = leaves.clone();
    sorted.sort_unstable();
    let gone = [sorted[1], sorted[4]];
    let two = |b: &mut Vec<u8>| {
        let left: Vec<u32> = leaves.iter().copied().filter(|p| !gone.contains(p)).collect();
        left.iter().enumerate().for_each(|(i, &p)| put(b, at + 8 + 4 * i, p));
        put(b, at + 4, 6);
        put(b, 36, 7);
    };
    expect(&b, two, &gone.map(|p| format!("page {p}: never used")).each_ref().map(String::as_str));

    // The most that fit are usable / 4 - 2 leaves.
    let full = |n: u32| {
        let mut c = b.clone();
        let first = c.len() as u32 / PAGE as u32 + 1;
        c.resize(c.len() + (n as usize - 8) * PAGE, 0);
        (8..n).for_each(|i| put(&mut c, (at + 8 + 4 * i as usize).min(at + PAGE - 4), first + i - 8));
        put(&mut c, at + 4, n);
        put(&mut c, 36, 1 + n);
        let pages = c.len() as u32 / PAGE as u32;
        put(&mut c, 28, pages);
        errors(&c)
    };
    assert_eq!(full(126), [""; 0]);
    assert_eq!(full(127), [format!("freelist: leaf count too big on page {trunk}")]);
    expect(&b, |b| put(b, 64, 1), &["incremental vacuum enabled with a max root page of zero"]);
}

#[test]
fn pointer_map() {
    let b = file(
        "PRAGMA auto_vacuum = INCREMENTAL; CREATE TABLE a(x); CREATE TABLE b(x); CREATE TABLE c(x);
         INSERT INTO b VALUES (zeroblob(1200)); INSERT INTO c VALUES (zeroblob(2000)); DROP TABLE c;",
    );
    assert!(errors(&b).is_empty());
    let pages = b.len() / PAGE;
    // Page 2 is the map; its first entry is that of page 3.
    let kinds: Vec<(u8, u32)> = (0..pages - 2).map(|i| (b[PAGE + 5 * i], get(&b, PAGE + 5 * i + 1))).collect();
    for kind in 1..=4 {
        assert!(kinds.iter().any(|k| k.0 == kind), "{kinds:?}");
    }
    for (i, &(kind, parent)) in kinds.iter().enumerate() {
        let (p, at) = (i + 3, PAGE + 5 * i);
        let want = format!("bad pointer map entry for page {p}: expected ({kind}, {parent}), got (5, {parent})");
        expect(&b, |b| b[at] = 5, &[&want]);
        let want = format!("bad pointer map entry for page {p}: expected ({kind}, {parent}), got ({kind}, 99)");
        expect(&b, |b| put(b, at + 1, 99), &[&want]);
    }
    let root = get(&b, 52);
    expect(&b, |b| put(b, 52, root + 1), &[&format!("max root page ({root}) disagrees with header ({})", root + 1)]);
}

/// Changes the table while the index is hidden from SQLite.
fn behind(n: usize, table: &str, index: &str, change: &str) -> Vec<String> {
    errors(&file(&format!(
        "PRAGMA writable_schema = ON; {table}; {index};
         WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < {n}) INSERT INTO t SELECT x, 'v' || x FROM n;
         CREATE TEMP TABLE k AS SELECT * FROM sqlite_schema WHERE name = 'i'; DELETE FROM sqlite_schema WHERE name = 'i';
         PRAGMA schema_version = 100; {change}; INSERT INTO sqlite_schema SELECT * FROM k; PRAGMA schema_version = 200;"
    )))
}

#[test]
fn index_contents() {
    let index = "CREATE INDEX i ON t(b)";
    for (table, label) in [
        ("CREATE TABLE t(a INTEGER PRIMARY KEY, b)", ["row 7", "row 501"]),
        ("CREATE TABLE t(a INT PRIMARY KEY, b) WITHOUT ROWID", ["row (7)", "row (501)"]),
    ] {
        let run = |change: &str| {
            let mut e = behind(500, table, index, change);
            e.sort();
            e
        };
        assert_eq!(run("SELECT 1"), [""; 0]);
        assert_eq!(
            run("UPDATE t SET b = 'new' WHERE a = 7"),
            ["entry ('v7', 7) in index i matches no row".to_string(), format!("{} missing from index i", label[0])]
        );
        assert_eq!(
            run("DELETE FROM t WHERE a = 7"),
            ["entry ('v7', 7) in index i matches no row", "wrong # of entries in index i: 500 instead of 499"]
        );
        assert_eq!(
            run("INSERT INTO t VALUES (501, 'x')"),
            [format!("{} missing from index i", label[1]), "wrong # of entries in index i: 500 instead of 501".into()]
        );
    }
    // Too many to list.
    let many = behind(120_000, "CREATE TABLE t(a INTEGER PRIMARY KEY, b)", index, "UPDATE t SET b = b || 'x'");
    assert_eq!(many, ["contents of index i differ widely from the table"]);
}

/// Definitions that are not understood leave only the structure to check, but that is checked.
#[test]
fn unknown_definition() {
    let make = |more: &str| {
        file(&format!(
            "PRAGMA writable_schema = ON; CREATE TABLE t(a, b); CREATE INDEX i ON t(a);
             WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 100) INSERT INTO t SELECT x, x FROM n;
             UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a, b' WHERE name = 't'; {more}"
        ))
    };
    let check = |b: &[u8]| {
        let t = Temp::new("unknown");
        std::fs::write(&t.0, b).unwrap();
        check_file(&t.0).unwrap()
    };
    let b = make("");
    let o = check(&b);
    assert!(o.errors.is_empty() && o.incomplete && o.stats.rows == 100, "{:?} {}", o.errors, o.stats.rows);
    // Any page of the table or the index.
    for p in (PAGE..b.len()).step_by(PAGE) {
        let mut c = b.clone();
        c[p] = 7;
        let e = check(&c).errors;
        assert!(e.iter().any(|e| e.ends_with(&format!("page {}: invalid page type 7", p / PAGE + 1))), "{e:?}");
    }
    let o = check(&make("UPDATE sqlite_schema SET rootpage = 99 WHERE name = 'i'"));
    assert_eq!(o.errors, ["i: invalid root page 99"]);
    assert!(o.notes.iter().any(|n| n.starts_with("unused pages were not looked for")), "{:?}", o.notes);
}
