//! Definitions and values in all combinations of a kind: the verdict must be that of SQLite each
//! time. The files are made by exchanging definitions behind SQLite's back.
mod common;
use common::*;
use rusqlite::Connection;
use rusqlite::config::DbConfig;

/// The content of a database after the statements, which may change the schema itself.
fn file(sql: &str) -> Vec<u8> {
    let t = Temp::new("schema");
    let c = Connection::open(&t.0).unwrap();
    c.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
    c.execute_batch(&format!("PRAGMA page_size = 512; PRAGMA synchronous = OFF; PRAGMA writable_schema = ON; {sql}"))
        .unwrap_or_else(|e| panic!("{e}: {sql}"));
    drop(c);
    std::fs::read(&t.0).unwrap()
}

/// Every kind of value under every declared type.
#[test]
fn values_and_types() {
    let values = [
        "NULL",
        "1",
        "-1",
        "0",
        "1.5",
        "1.0",
        "1e300",
        "9007199254740993",
        "''",
        "'a'",
        "'12'",
        "' 12 '",
        "'1.5'",
        "'1e3'",
        "'0x10'",
        "'1 2'",
        "x''",
        "x'3132'",
        "'\u{e9}'",
    ];
    let mut variants = vec![];
    for (declared, strict) in ["", "INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY", "NUMERIC", "VARCHAR(5)", "DOUBLE"]
        .iter()
        .flat_map(|t| [(t, ""), (t, "STRICT"), (t, "WITHOUT ROWID"), (t, "WITHOUT ROWID, STRICT")])
    {
        for not_null in ["", "NOT NULL"] {
            for computed in [false, true] {
                // `STRICT` needs known types, so that a column without any stands in at first.
                let (first, then) = if computed {
                    (String::new(), format!(", g {declared} AS (x) {not_null}"))
                } else {
                    (format!(" {declared} {not_null}"), String::new())
                };
                let any = if computed && strict.contains("STRICT") { " ANY" } else { "" };
                let rowid = if strict.contains("WITHOUT") { "WITHOUT ROWID" } else { "" };
                for v in values {
                    let sql = format!(
                        "CREATE TABLE t(k INTEGER PRIMARY KEY, x) {rowid}; INSERT INTO t VALUES (1, {v});
                         UPDATE sqlite_schema SET sql = 'CREATE TABLE t(k INTEGER PRIMARY KEY, x{any}{first}{then}) {strict}'"
                    );
                    variants.push((format!("{first}{then} {strict}: {v}"), file(&sql)));
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > variants.len() / 4 && sound < variants.len() * 3 / 4);
}

fn permutations(n: usize) -> Vec<Vec<usize>> {
    if n == 0 {
        return vec![vec![]];
    }
    let less = permutations(n - 1);
    less.iter()
        .flat_map(|p| {
            (0..n).map(|i| {
                let mut p = p.clone();
                p.insert(i, n - 1);
                p
            })
        })
        .collect()
}

/// Tables come before their indexes and triggers, but anything else can be in any order.
#[test]
fn order_of_definitions() {
    let definitions = [
        "CREATE TABLE t(a UNIQUE, b);",
        "CREATE INDEX i ON t(b);",
        "CREATE VIEW v AS SELECT a FROM t;",
        "CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END;",
        "CREATE TRIGGER h INSTEAD OF INSERT ON v BEGIN SELECT 1; END;",
    ];
    let mut variants = vec![];
    // The table comes with an automatic index, so there are six entries.
    for p in permutations(definitions.len() + 1) {
        let order: String =
            p.iter().map(|i| format!("INSERT INTO sqlite_schema SELECT * FROM k WHERE rowid = {}; ", i + 1)).collect();
        let sql = format!(
            "{} CREATE TEMP TABLE k AS SELECT * FROM sqlite_schema; DELETE FROM sqlite_schema; {order}",
            definitions.concat()
        );
        variants.push((format!("{p:?}"), file(&sql)));
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 10 && sound < variants.len() / 2);
}

/// Each definition under the name of each other one, and on each other one.
#[test]
fn names_and_targets() {
    let make = |kind: usize, name: &str, on: &str| match kind {
        0 => ("table", format!("CREATE TABLE {name}(a, b)")),
        1 => ("table", format!("CREATE TABLE {name}(a PRIMARY KEY, b) WITHOUT ROWID")),
        2 => ("index", format!("CREATE INDEX {name} ON {on}(b)")),
        3 => ("view", format!("CREATE VIEW {name} AS SELECT 1 AS b")),
        4 => ("trigger", format!("CREATE TRIGGER {name} AFTER INSERT ON {on} BEGIN SELECT 1; END")),
        5 => ("trigger", format!("CREATE TRIGGER {name} INSTEAD OF INSERT ON {on} BEGIN SELECT 1; END")),
        _ => ("table", format!("CREATE VIRTUAL TABLE {name} USING fts5(b)")),
    };
    let start = [
        (0, "t0", ""),
        (1, "t1", ""),
        (2, "i0", "t0"),
        (2, "i1", "t1"),
        (3, "v0", ""),
        (4, "g0", "t0"),
        (5, "h0", "v0"),
    ];
    let base: String = start.iter().map(|&(k, n, on)| make(k, n, on).1 + ";").collect();
    let mut variants = vec![];
    for &(kind, old, on) in &start {
        for name in start.iter().map(|s| s.1).chain(["T0", "I0", "V0", "other", "sqlite_x"]) {
            for on in [on, "t0", "t1", "v0", "T1", "i0", "sqlite_schema", "none"] {
                let (_, sql) = make(kind, name, on);
                let table = if matches!(kind, 0 | 1 | 3) { name } else { on };
                for (label, table) in [("", table), (", other tbl_name", "t0")] {
                    let sql = format!(
                        "{base} UPDATE sqlite_schema SET name = '{name}', tbl_name = '{table}', sql = '{sql}' WHERE name = '{old}'"
                    );
                    variants.push((format!("{old} becomes {sql:?}{label}"), file(&sql)));
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 20 && sound < variants.len() / 2);
}
