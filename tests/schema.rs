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

/// Names with that of a database, functions and collations: what a definition may refer to.
#[test]
fn references() {
    let base = "CREATE TABLE u(a, b); CREATE TABLE \"main\"(a, b); CREATE VIEW x AS SELECT 1 AS a; \
                CREATE TRIGGER y AFTER INSERT ON u BEGIN SELECT 1; END; CREATE INDEX z ON u(b);";
    let mut variants = vec![];
    for db in ["", "main.", "MAIN.", "\"main\".", "'main'.", "[main] . ", "temp.", "u.", "x.", "main.main.", "."] {
        for table in ["u", "main", "none", "sqlite_schema", "x"] {
            for sql in [
                format!("CREATE VIEW x AS SELECT a FROM {db}{table}"),
                format!("CREATE VIEW x AS SELECT 1 FROM u, {db}{table} AS q"),
                format!("CREATE VIEW x AS SELECT (SELECT 1 FROM {db}{table})"),
                format!("CREATE VIEW x AS SELECT 1 IN {db}{table}"),
                format!("CREATE VIEW x AS SELECT 1 FROM u JOIN u AS v ON 1 IN (SELECT a FROM {db}{table})"),
                format!("CREATE VIEW x AS SELECT 1 FROM u ORDER BY (SELECT a FROM {db}{table})"),
                format!("CREATE VIEW x AS SELECT 1 FROM u LIMIT (SELECT a FROM {db}{table})"),
                format!("CREATE VIEW x AS WITH q AS (SELECT a FROM {db}{table}) SELECT a FROM q"),
                format!("CREATE VIEW x AS SELECT a FROM u UNION SELECT a FROM {db}{table}"),
                format!("CREATE VIEW x AS SELECT {db}{table}.a FROM u"),
                format!("CREATE VIEW {db}x AS SELECT 1 AS a /* {table} */"),
                format!("CREATE TRIGGER y AFTER INSERT ON {db}{table} BEGIN SELECT 1; END"),
                format!("CREATE TRIGGER {db}y AFTER INSERT ON u BEGIN SELECT 1; END -- {table}"),
                format!("CREATE TRIGGER y AFTER INSERT ON u WHEN new.a IN {db}{table} BEGIN SELECT 1; END"),
                format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN SELECT a FROM {db}{table}; END"),
                format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN DELETE FROM {db}{table}; END"),
                format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN INSERT INTO {db}{table} VALUES(1, 2); END"),
                format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN UPDATE {db}{table} SET a = 1; END"),
                format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN UPDATE u SET a = 1 FROM {db}{table}; END"),
                format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN UPDATE u SET a = 1 WHERE a IN {db}{table}; END"),
                format!("CREATE INDEX z ON {db}{table}(b)"),
                format!("CREATE INDEX {db}z ON u(b) -- {table}"),
                format!("CREATE TABLE {db}u(a, b) -- {table}"),
                format!("CREATE TABLE u(a, b, FOREIGN KEY(a) REFERENCES {db}{table}(a))"),
            ] {
                variants.push(sql);
            }
        }
    }
    for call in [
        "none()",
        "none(a)",
        "max(a)",
        "max(a, b)",
        "abs(a)",
        "abs(a, b)",
        "a COLLATE none",
        "a COLLATE nocase",
        "random()",
        "x'0'",
        "?1",
        "count(*)",
    ] {
        for sql in [
            format!("CREATE VIEW x AS SELECT {call} AS a FROM u"),
            format!("CREATE TRIGGER y AFTER INSERT ON u WHEN {call} BEGIN SELECT 1; END"),
            format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN SELECT {call}; END"),
            format!("CREATE TRIGGER y AFTER INSERT ON u BEGIN UPDATE u SET a = {call}; END"),
        ] {
            variants.push(sql);
        }
    }
    let variants: Vec<_> = variants
        .into_iter()
        .map(|sql| {
            let kind = sql.split(' ').nth(1).unwrap().to_ascii_lowercase();
            let name = match kind.as_str() {
                "view" => "x",
                "trigger" => "y",
                "index" => "z",
                _ => "u",
            };
            let new = sql.replace('\'', "''");
            let b = file(&format!("{base} UPDATE sqlite_schema SET sql = '{new}' WHERE name = '{name}'"));
            (sql, b)
        })
        .collect();
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 100 && sound < variants.len() - 100);
}

/// Every kind of value in each column of the schema, for each kind of object.
#[test]
fn rows_of_the_schema() {
    let base = "CREATE TABLE t(a UNIQUE, b); CREATE INDEX i ON t(b); CREATE VIEW v AS SELECT a FROM t; \
                CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END; CREATE TABLE w(k PRIMARY KEY, b) WITHOUT ROWID; \
                INSERT INTO t VALUES (1, 2), (3, 4); INSERT INTO w VALUES (1, 2);";
    let names = ["t", "sqlite_autoindex_t_1", "i", "v", "g", "w"];
    let mut values: Vec<String> = [
        "NULL",
        "0",
        "1",
        "2",
        "3",
        "4",
        "5",
        "6",
        "-1",
        "99",
        "4294967298",
        "2.5",
        "9e99",
        "'2'",
        "x'32'",
        "''",
        "' '",
        "'table'",
        "'TABLE'",
        "'Table '",
        "'index'",
        "'INDEX'",
        "'view'",
        "'trigger'",
        "'T'",
        "'W'",
        "'I'",
        "'other'",
        "'sqlite_autoindex_t_2'",
        "'sqlite_autoindex_T_1'",
        "'sqlite_autoindex_t_01'",
        "'sqlite_autoindex_t_1x'",
        "'sqlite_autoindex_w_1'",
        "'sqlite_autoindex_'",
        "'sqlite_stat1'",
        "'sqlite_sequence'",
        "'sqlite_x'",
        "'sqlite_schema'",
        "'sqlite_master'",
        "x'74'",
        "'t' || char(0)",
        "sql || ';'",
        "'  ' || sql",
        "'/**/' || sql",
        "upper(sql)",
        "replace(sql, 'CREATE', 'create')",
        "substr(sql, 2)",
        "sql || 'x'",
        "sql || char(0)",
        "CAST(sql AS BLOB)",
    ]
    .map(String::from)
    .to_vec();
    values.extend(names.iter().map(|n| format!("'{n}'")));
    let columns = ["type", "name", "tbl_name", "rootpage", "sql"];
    let mut changes: Vec<String> = vec![];
    for name in names {
        for (i, col) in columns.iter().enumerate() {
            for v in &values {
                changes.push(format!("UPDATE sqlite_schema SET {col} = {v} WHERE name = '{name}'"));
                // Two columns at once, where that is most likely to make sense.
                for (other, w) in [
                    (1, "'t'"),
                    (1, "'new'"),
                    (2, "'t'"),
                    (2, "'v'"),
                    (2, "'w'"),
                    (3, "0"),
                    (3, "2"),
                    (4, "NULL"),
                    (4, "''"),
                ] {
                    if other != i {
                        let other = columns[other];
                        changes
                            .push(format!("UPDATE sqlite_schema SET {col} = {v}, {other} = {w} WHERE name = '{name}'"));
                    }
                }
            }
        }
        changes.push(format!("DELETE FROM sqlite_schema WHERE name = '{name}'"));
        for other in names {
            for cols in [
                "type, name, tbl_name, rootpage, sql",
                "type, name, tbl_name, 0, sql",
                "type, name || 1, tbl_name, 0, sql",
                "type, name || 1, tbl_name, rootpage, sql",
                "type, name, tbl_name, rootpage, NULL",
            ] {
                changes
                    .push(format!("INSERT INTO sqlite_schema SELECT {cols} FROM sqlite_schema WHERE name = '{name}'"));
                changes.push(format!("INSERT INTO sqlite_schema SELECT {cols} FROM sqlite_schema WHERE name = '{name}'; DELETE FROM sqlite_schema WHERE name = '{other}'"));
            }
        }
    }
    let variants: Vec<_> = changes.into_iter().map(|c| (c.clone(), file(&format!("{base} {c}")))).collect();
    // SQLite ignores many of these, such as rows of an unknown type, but it never writes them.
    let sound = compare_except(&variants, |errors| !errors.is_empty());
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 100 && sound < variants.len() / 2);
}

/// Each character of some definitions replaced by others, some of them only half of one.
#[test]
fn damaged_characters() {
    let sql = [
        "CREATE TABLE \"t\"(a TEXT DEFAULT 'x' /* c */, [b] INT CHECK (b < 9))",
        "CREATE INDEX i ON t(a, b)",
        "CREATE VIEW v AS SELECT 'y' AS \"q\" FROM t",
    ];
    let mut variants = vec![];
    for (enc, wide) in [("UTF-8", 0), ("UTF-16le", 1), ("UTF-16be", 2)] {
        let b = file(&format!("PRAGMA encoding = '{enc}'; {}; INSERT INTO t VALUES ('x', 1)", sql.join("; ")));
        let text = |s: &str| -> Vec<u8> {
            match wide {
                0 => s.bytes().collect(),
                1 => s.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                _ => s.encode_utf16().flat_map(u16::to_be_bytes).collect(),
            }
        };
        for definition in sql.map(text) {
            let at = b.windows(definition.len()).position(|w| w == definition).unwrap();
            for i in (at..at + definition.len()).step_by(if wide == 0 { 1 } else { 2 }) {
                if wide == 0 {
                    for v in (0..=0x2f).chain([0x3b, 0x5b, 0x60, 0x7f, 0x80, 0xc3, 0xed, 0xef, 0xff]) {
                        let mut c = b.clone();
                        c[i] = v;
                        variants.push((format!("{enc}: byte {i} is {v:#x}"), c));
                    }
                    continue;
                }
                for v in [0u16, 0x27, 0x100, 0xd800, 0xd839, 0xdbff, 0xdc00, 0xdc27, 0xdfff, 0xfeff, 0xfffe, 0xffff] {
                    let mut c = b.clone();
                    c[i..i + 2].copy_from_slice(&if wide == 1 { v.to_le_bytes() } else { v.to_be_bytes() });
                    variants.push((format!("{enc}: character at {i} is {v:#x}"), c));
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 500 && sound < variants.len() * 3 / 4);
}
