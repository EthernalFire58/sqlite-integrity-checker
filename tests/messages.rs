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
    // Only on one side.
    let table = "CREATE TABLE t(a INTEGER PRIMARY KEY, b)";
    let widely = "contents of index i differ widely from the table".to_string();
    let count = |entries: u32, rows: u32| format!("wrong # of entries in index i: {entries} instead of {rows}");
    assert_eq!(behind(120_000, table, index, "DELETE FROM t WHERE a > 9"), [widely.clone(), count(120_000, 9)]);
    let more = "WITH RECURSIVE n(x) AS (VALUES (10) UNION ALL SELECT x + 1 FROM n WHERE x < 120000) INSERT INTO t SELECT x, x FROM n";
    assert_eq!(behind(9, table, index, more), [widely, count(9, 120_000)]);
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

/// Everything but the errors: is it complete, and what do the notes say?
fn notes(sql: &str) -> (bool, String) {
    let t = Temp::new("notes");
    std::fs::write(&t.0, file(sql)).unwrap();
    let o = check_file(&t.0).unwrap();
    assert!(o.errors.is_empty(), "{:?}", o.errors);
    (!o.incomplete, o.notes.join("; "))
}

#[test]
fn uncertain_values() {
    let complete = (true, String::new());
    // Text with a NUL where a number belongs. SQLite converts it, so it must become an INT afterwards.
    let nul = |ty: &str| {
        notes(&format!(
            "PRAGMA writable_schema = ON; CREATE TABLE t(a BLOB); INSERT INTO t VALUES (CAST(x'3500' AS TEXT));
             UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a {ty})'"
        ))
    };
    let (ok, text) = nul("INT");
    assert!(!ok && text == "t.a: text with NUL characters was not verified", "{text}");
    assert_eq!([nul("TEXT"), nul("BLOB")], [complete.clone(), complete.clone()]);
    // Virtual columns: how a number is written as text may differ, but not that it is text.
    let virt = |column: &str| notes(&format!("CREATE TABLE t(a, b {column}); INSERT INTO t(a) VALUES (0.1)"));
    assert_eq!(virt("TEXT AS (a * 3) NOT NULL"), complete);
    let (ok, text) = virt("INT AS ((a * 3) || '') NOT NULL");
    assert!(!ok && text == "t: some values of virtual columns were not verified", "{text}");
    let (ok, text) = virt("TEXT AS ((a * 3) || '') NOT NULL");
    assert!(!ok && text == "t: some values of virtual columns were not verified", "{text}");
    // Without restrictions, the value does not matter.
    assert_eq!(virt("INT AS ((a * 3) || '')"), complete);
    let (ok, text) = virt("CHECK ((a * 3) || '' <> 'x')");
    assert!(!ok && text == "t: some CHECK constraints were not verified", "{text}");
    // Indexes on such values, and with such conditions.
    let index =
        |i: &str| notes(&format!("CREATE TABLE t(a, b); INSERT INTO t VALUES (0.1, 1); CREATE INDEX i ON t{i}"));
    assert_eq!(index("(a * 3)"), complete);
    let (ok, text) = index("((a * 3) || '')");
    assert!(!ok && text == "i: values of some expressions were not verified", "{text}");
    assert_eq!(index("(b) WHERE (a * 3) || '' > ''").0, index("(a) WHERE (a * 3) || '' > ''").0);
}

/// Definitions that use what only an application can supply.
#[test]
fn foreign_definitions() {
    let with = |change: &str| {
        notes(&format!(
            "PRAGMA writable_schema = ON; CREATE TABLE t(a CHECK (abs(a))); CREATE INDEX i ON t(a, abs(a));
             INSERT INTO t VALUES (1), (2); UPDATE sqlite_schema SET sql = {change};"
        ))
    };
    assert_eq!(with("sql"), (true, String::new()));
    let (ok, text) = with("replace(sql, 'CHECK (abs', 'CHECK (mine')");
    assert!(!ok && text.contains("t: uses mine(), which is not a function of SQLite"), "{text}");
    let (ok, text) = with("replace(sql, 't(a, abs', 't(a, mine')");
    assert!(!ok && text.contains("i: uses mine(), which is not a function of SQLite"), "{text}");
    let (ok, text) = with("replace(sql, 't(a, abs', 't(a COLLATE mine, abs')");
    assert!(!ok && text.contains("i: uses collation MINE, which SQLite does not have"), "{text}");
    // The collation makes no difference there, and SQLite does not miss it either.
    assert_eq!(with("replace(sql, 't(a, abs(a)', 't(a, abs(a COLLATE mine)')"), (true, String::new()));
    let (ok, text) = with("replace(sql, 't(a, abs(a)', 't(a, a COLLATE mine > 0')");
    assert!(!ok && text.contains("i: uses collation MINE, which SQLite does not have"), "{text}");
}

#[test]
fn root_pages() {
    let change = |name: &str, root: i64| {
        errors(&file(&format!(
            "PRAGMA writable_schema = ON; CREATE TABLE t(a); CREATE INDEX i ON t(a); CREATE VIEW v AS SELECT 1;
             CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END; INSERT INTO t VALUES (1);
             UPDATE sqlite_schema SET rootpage = {root} WHERE name = '{name}';"
        )))
    };
    for name in ["t", "i"] {
        for root in [-1, 1, 4, 1 << 32 | 2] {
            let e = change(name, root);
            assert!(e.contains(&format!("{name}: invalid root page {root}")), "{name} {root}: {e:?}");
        }
    }
    // Triggers and views have none.
    for (name, highest) in [("v", 0), ("g", 3)] {
        for root in -2..=5 {
            let want = match (0..=highest).contains(&root) {
                true => vec![],
                false => vec![format!("{name}: invalid root page {root}")],
            };
            assert_eq!(change(name, root), want, "{name} {root}");
        }
    }
}

/// Entries with more or fewer values than the index has columns, on leaves and above them.
#[test]
fn number_of_values() {
    for rows in [3, 300] {
        for (from, to, values) in [("(a, b)", "(a)", 3), ("(a)", "(a, b)", 2)] {
            let e = errors(&file(&format!(
                "PRAGMA writable_schema = ON; CREATE TABLE t(a, b); CREATE INDEX i ON t{from};
                 WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < {rows}) INSERT INTO t SELECT x, -x FROM n;
                 UPDATE sqlite_schema SET sql = 'CREATE INDEX i ON t{to}' WHERE name = 'i';"
            )));
            let want = format!(": wrong number of values ({values}) in entry");
            assert!(!e.is_empty() && e.iter().all(|e| e.starts_with("i: page ") && e.ends_with(&want)), "{e:?}");
        }
    }
}

/// Rows are counted once, wherever they are stored.
#[test]
fn counts() {
    for (table, rows) in
        [("(a INTEGER PRIMARY KEY, b)", 700), ("(a INT PRIMARY KEY, b) WITHOUT ROWID", 700), ("(a, b UNIQUE)", 5)]
    {
        let t = Temp::new("counts");
        let sql = format!(
            "CREATE TABLE t{table}; CREATE INDEX i ON t(b);
             WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < {rows}) INSERT INTO t SELECT x, 'v' || x FROM n;"
        );
        let b = file(&sql);
        std::fs::write(&t.0, &b).unwrap();
        let o = check_file(&t.0).unwrap();
        assert_eq!((o.errors, o.incomplete, o.changed), (vec![], false, false));
        let indexes = 1 + u64::from(table.contains("UNIQUE"));
        assert_eq!((o.stats.tables, o.stats.indexes, o.stats.rows), (1, indexes, rows), "{table}");
        assert_eq!(o.pages as usize, b.len() / PAGE);
    }
}

/// Virtual tables whose definition is damaged, and some that may only be too new.
#[test]
fn virtual_tables() {
    let with = |rest: &str| {
        let t = Temp::new("virtual");
        let sql = format!("CREATE VIRTUAL TABLE v USING {rest}").replace('\'', "''");
        std::fs::write(
            &t.0,
            file(&format!(
                "PRAGMA writable_schema = ON; CREATE TABLE t(a);
                 INSERT INTO sqlite_schema VALUES ('table', 'v', 'v', 0, '{sql}')"
            )),
        )
        .unwrap();
        let o = check_file(&t.0).unwrap();
        (o.errors.join("; "), o.incomplete, o.notes.join("; "), sqlite_verdict(&t.0) == Ok(vec![]))
    };
    for sound in ["m", "m()", "m(a, b(c), 'd')"] {
        let (errors, incomplete, notes, _) = with(sound);
        assert!(errors.is_empty() && incomplete && notes.contains("this virtual table was not checked"), "{notes}");
        assert!(notes.ends_with("that needs a program with the module m"), "{notes}");
    }
    for module in ["fts3", "FTS4(a)", "fts5(a, b)"] {
        assert!(with(module).2.ends_with("SQLite can do it with PRAGMA integrity_check('v')"), "{module}");
    }
    for bad in ["", "m(", "m(a", "m(a))", "m(a) b", "m(a 'b)", "m(a \"b)"] {
        let (errors, _, _, theirs) = with(bad);
        assert!(errors == "v: invalid schema entry" && !theirs, "{bad}: {errors} {theirs}");
    }
    for unsure in ["m($a(b)", "m($a::b", "m($a::b)"] {
        let (errors, incomplete, notes, _) = with(unsure);
        assert!(errors.is_empty() && incomplete && notes.contains("v: definition not understood"), "{errors} {notes}");
    }
}

/// The last page is cut, after pages that are read together with it.
#[test]
fn cut_page() {
    let b = file(
        "CREATE TABLE t(a); WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 90) INSERT INTO t SELECT zeroblob(400) FROM n",
    );
    let last = (b.len() / PAGE) as u32;
    assert_eq!(b[b.len() - PAGE], 13);
    let t = Temp::new("cut");
    for less in [1, 10, 300] {
        std::fs::write(&t.0, &b[..b.len() - less]).unwrap();
        let o = check_file(&t.0).unwrap();
        let note = format!("the file ends before the end of page {last}; what is missing was taken to be zeros");
        assert_eq!((o.errors, o.notes, o.incomplete), (vec![], vec![note], true));
    }
}
