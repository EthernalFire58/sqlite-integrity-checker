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

/// Old programs write names and strings in the character set of their country. Two such names are
/// different for SQLite, and so are two strings. J, Z, Y and p stand for such characters here.
#[test]
fn other_character_sets() {
    let definitions = [
        "CREATE TABLE TJ(a); CREATE TABLE TZ(a); INSERT INTO TJ VALUES (1)",
        "CREATE TABLE TJ(a, J DEFAULT 'Z', Z UNIQUE, Y, UNIQUE (J, Y)); CREATE INDEX p ON TJ(J); INSERT INTO TJ(a) VALUES (1)",
        "CREATE TABLE t(a, bJ, bZ); CREATE INDEX xJ ON t(bJ); CREATE INDEX xZ ON t(bZ); \
         INSERT INTO t VALUES (1, 2, 3), (4, 5, 6)",
        "CREATE TABLE t(a); CREATE VIEW vJ AS SELECT 1; CREATE VIEW vZ AS SELECT 1; \
         CREATE TRIGGER gJ AFTER INSERT ON t BEGIN SELECT 1; END; CREATE TRIGGER gZ AFTER INSERT ON t BEGIN SELECT 1; END",
        "CREATE TABLE t(s CHECK (s IN ('mJnnlich', 'weiblich'))); INSERT INTO t VALUES ('mJnnlich'), ('weiblich')",
        "CREATE TABLE t(s); INSERT INTO t VALUES ('J'), ('Z'), ('x'); CREATE INDEX i ON t(s) WHERE s = 'J'",
        "CREATE TABLE t(s); INSERT INTO t VALUES ('J'), ('Z'), ('x'); CREATE INDEX i ON t(s, s || 'J', s < 'Z')",
        "CREATE TABLE t(s); INSERT INTO t VALUES (1), (2); ALTER TABLE t ADD COLUMN b DEFAULT 'kJsep'; CREATE INDEX i ON t(b)",
        "CREATE TABLE t(s, g AS (s || 'J') UNIQUE); INSERT INTO t VALUES ('J'), ('Z')",
    ];
    // Latin-1, GBK, what looks like the beginning or the end of a character, and the characters that
    // stand for such bytes in this program.
    let sets: [[&[u8]; 4]; 5] = [
        [b"\xe4", b"\xf6", b"\xfc", b"\xdf"],
        [b"\xc4\xe3", b"\xba\xc3", b"\xca\xc0", b"\xbd\xe7"],
        [b"\xc3", b"\xa4", b"\xf0\x9f\x98", b"\xff"],
        [b"\xed\xa0\x80", b"\xed\xb0\x80", b"\xc0\x80", b"\xf4\x90\x80\x80"],
        ["\u{10ffe4}".as_bytes(), b"\xe4", "\u{10fff4}".as_bytes(), "\u{10ff80}".as_bytes()],
    ];
    let mut variants = vec![];
    for sql in definitions {
        for set in &sets {
            // The names get their length first, so that the bytes can be exchanged in the file.
            let letters = *b"JZYp";
            let mut long = sql.to_string();
            for (&letter, bytes) in letters.iter().zip(set) {
                let letter = char::from(letter).to_string();
                long = long.replace(&letter, &letter.repeat(bytes.len()));
            }
            let mut b = file(&long);
            for (&letter, bytes) in letters.iter().zip(set) {
                let run = vec![letter; bytes.len()];
                while let Some(at) = b[100..].windows(run.len()).position(|w| w == run) {
                    b[100 + at..][..run.len()].copy_from_slice(bytes);
                }
            }
            variants.push((format!("{long} {set:x?}"), b.clone()));
            // One of these bytes becomes another one.
            for i in (100..b.len()).filter(|&i| b[i] >= 0x80) {
                for v in [0xe4, 0xf6, 0x80, 0xff, b'x'] {
                    let mut c = b.clone();
                    c[i] = v;
                    variants.push((format!("{long} {set:x?}: byte {i} is {v:x}"), c));
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 45, "{sound}");
}

/// Columns that are computed from others, which are computed from others.
#[test]
fn chains_of_columns() {
    let chain = |n: usize, step: &str| -> String {
        (1..=n).map(|i| format!(", c{i} AS ({})", step.replace('@', &format!("c{}", i - 1)))).collect()
    };
    let time = std::time::Instant::now();
    let mut results = vec![];
    for (n, step) in [
        (5, "@ + 1"),
        (100, "@ + 1"),
        (300, "@ + 1"),
        (999, "@"),
        (1001, "@"),
        (1500, "@"),
        (10, "@ + @"),
        (18, "@ + @"),
        (60, "@ + @"),
        (500, "@ + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1"),
        (5, "hex(@)"),
    ] {
        for index in ["", "; CREATE INDEX i ON t(c1)"] {
            let t = Temp::new("chain");
            let c = Connection::open(&t.0).unwrap();
            c.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
            c.execute_batch(&format!(
                "CREATE TABLE t(c0, c1 AS ({})){index}; INSERT INTO t VALUES (3)",
                step.replace('@', "c0")
            ))
            .unwrap();
            let sql = format!("CREATE TABLE t(c0{} NOT NULL)", chain(n, step));
            c.execute_batch("PRAGMA writable_schema = ON").unwrap();
            c.execute("UPDATE sqlite_schema SET sql = ?1 WHERE name = 't'", [&sql]).unwrap();
            drop(c);
            let o = sqlite_parcheck::check_file(&t.0).unwrap();
            // None of these is damaged, and SQLite cannot read some of them.
            assert_eq!(o.error_count, 0, "{n} {step}: {:?}", o.errors);
            results.push((n, step, o.incomplete));
        }
    }
    let certain = |n, step| results.iter().filter(|r| (r.0, r.1) == (n, step)).all(|r| !r.2);
    assert!(certain(5, "@ + 1") && certain(300, "@ + 1") && certain(10, "@ + @"), "{results:?}");
    assert!(!certain(1001, "@") && !certain(60, "@ + @") && !certain(5, "hex(@)"), "{results:?}");
    assert!(time.elapsed().as_secs() < 60);
    // Columns that depend on themselves: SQLite does not look at them, and we do not know them.
    for (cols, known) in
        [("a AS (b), b", true), ("a AS (b), b AS (1)", true), ("a AS (a), b", false), ("a AS (b), b AS (a)", false)]
    {
        let sql = format!("CREATE TABLE t(x, {cols})");
        let t = Temp::new("loop");
        let b = file(&format!(
            "CREATE TABLE t(x, a, b); INSERT INTO t VALUES (1, 2, 3); UPDATE sqlite_schema SET sql = '{sql}'"
        ));
        std::fs::write(&t.0, b).unwrap();
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        let theirs = sqlite_verdict(&t.0).unwrap().is_empty();
        assert_eq!((o.error_count == 0, o.incomplete), (theirs, !known), "{cols}: {:?}", o.errors);
    }
}

/// A column that is not strict about its values, but whose default is not computed here.
#[test]
fn uncertain_defaults() {
    let mut variants = vec![];
    for ty in ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"] {
        for default in
            ["1", "1.5", "'x'", "'1'", "x'31'", "92233720368547758080", ".23372036854775807", "1e10", "NULL", "-1"]
        {
            for not_null in ["", " NOT NULL"] {
                for strict in ["", " STRICT"] {
                    let sql = format!("CREATE TABLE t(a INT, x {ty} DEFAULT {default}{not_null}){strict}");
                    let file = file(&format!(
                        "CREATE TABLE t(a INT){strict}; INSERT INTO t VALUES (1); UPDATE sqlite_schema SET sql = '{}'",
                        sql.replace('\'', "''")
                    ));
                    variants.push((sql, file));
                }
            }
        }
    }
    let t = Temp::new("defaults");
    let mut seen = [0; 3];
    for (sql, b) in &variants {
        std::fs::write(&t.0, b).unwrap();
        let theirs = sqlite_verdict(&t.0).is_ok_and(|v| v.is_empty());
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        let ours = if o.error_count > 0 { 1 } else { 2 * usize::from(o.incomplete) };
        assert!(ours == 2 || (ours == 0) == theirs, "{sql}: SQLite: {theirs}, here {:?} {:?}", o.errors, o.notes);
        seen[ours] += 1;
    }
    // Sound, damaged, and rounded numbers in STRICT tables, which are not computed here.
    assert_eq!(seen, [164, 40, 36]);
}
