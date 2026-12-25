//! Definitions and values in all combinations of a kind: the verdict must be that of SQLite each
//! time. The files are made by exchanging definitions behind SQLite's back.
mod common;
use common::*;
use rayon::prelude::*;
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

/// Texts in the schema that differ from what SQLite writes, by as little as one bit. Its check overlooks many of them, so
/// what it does with the database later decides.
#[test]
fn exact_texts_of_the_schema() {
    let base = "CREATE TABLE t(a UNIQUE, b); CREATE INDEX i ON T(b); CREATE VIEW v AS SELECT a FROM t; CREATE TABLE z(a);
                CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END; CREATE TRIGGER h AFTER INSERT ON T BEGIN SELECT 1; END;
                CREATE TABLE w(k PRIMARY KEY, b) WITHOUT ROWID; INSERT INTO t VALUES (1, 2), (3, 4); INSERT INTO w VALUES (1, 2);
                CREATE VIRTUAL TABLE r USING rtree(id, a, b); INSERT INTO r VALUES (1, 2, 3);";
    let names = ["t", "sqlite_autoindex_t_1", "i", "v", "g", "h", "w", "r", "r_node"];
    let values = [
        "@",
        "upper(@)",
        "CAST(@ AS BLOB)",
        "@ || char(0)",
        "@ || char(0) || 'x'",
        "'z'",
        "'Z'",
        "NULL",
        "substr(@, 2)",
    ];
    let (mut same, mut stricter, mut wrong) = (0, 0, vec![]);
    for enc in ["UTF-8", "UTF-16le"] {
        for name in names {
            for col in ["type", "name", "tbl_name", "sql"] {
                let words = [
                    "replace(@, 'CREATE', 'cREATE')",
                    "replace(@, 'CREATE', 'CReATE')",
                    "replace(@, 'CREATE', 'CReate')",
                    "replace(@, 'CREATE', 'CREaTE')",
                    "replace(@, 'CREATE', 'CREATe')",
                    "replace(@, ' TABLE', ' table')",
                    "' ' || @",
                    "'/**/' || @",
                    "@ || ' '",
                    "@ || ';'",
                ];
                for v in if col == "sql" { &words[..] } else { &values } {
                    let change =
                        format!("UPDATE sqlite_schema SET {col} = {} WHERE name = '{name}'", v.replace('@', col));
                    let what = format!("{enc}: {change}");
                    let t = Temp::new("exact");
                    std::fs::write(&t.0, file(&format!("PRAGMA encoding = '{enc}'; {base} {change}"))).unwrap();
                    let ours = sqlite_parcheck::check_file(&t.0).unwrap();
                    let theirs = sqlite_verdict(&t.0);
                    if ours.error_count == 0 && !ours.incomplete {
                        assert_eq!(theirs, Ok(vec![]), "{what}: nothing was found");
                        assert!(survives(&t.0), "{what}: SQLite breaks it later, but nothing was found");
                        same += 1;
                    } else if theirs != Ok(vec![]) {
                        assert!(ours.error_count > 0, "{what}: {theirs:?}, here: {:?}", ours.notes);
                    } else if ours.error_count > 0 {
                        // These never come from SQLite, and with some of them, it goes wrong in UTF-16 only.
                        let known = name.starts_with("sqlite_autoindex") && col == "name" && v.starts_with(['@', 'C']);
                        if !known && survives(&t.0) {
                            wrong.push(format!("{what}: only here: {:?}", ours.errors));
                        }
                        stricter += 1;
                    }
                }
            }
        }
    }
    println!("{same} sound, {stricter} with damage that SQLite overlooks");
    assert!(wrong.is_empty(), "{wrong:#?}");
    assert!(same > 50 && stricter > 100);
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
    let sound = compare_except(&variants, |errors| !errors.is_empty());
    // SQLite ignores many of these, such as rows of an unknown type, but sooner or later, each does harm.
    let (sums, harmless): (Vec<_>, Vec<_>) = variants
        .par_iter()
        .chain([("unchanged".to_string(), file(base))].par_iter())
        .filter_map(|(what, b)| {
            let t = Temp::new("harmless");
            std::fs::write(&t.0, b).unwrap();
            let errors = sqlite_parcheck::check_file(&t.0).ok()?.errors;
            if sqlite_verdict(&t.0) != Ok(vec![]) {
                return None;
            }
            // Those without errors show that this is no matter of course.
            let fine = survives(&t.0);
            Some(((!errors.is_empty(), fine), (!errors.is_empty() && fine).then(|| format!("{what}: {errors:?}"))))
        })
        .unzip();
    let harmless: Vec<_> = harmless.into_iter().flatten().collect();
    let count = |v| sums.iter().filter(|s| **s == v).count();
    println!(
        "{} do harm later, {} sound ones do not, {} do",
        count((true, false)),
        count((false, true)),
        count((false, false))
    );
    assert!(harmless.is_empty(), "{harmless:#?}");
    // The three are a view of a table that does not exist, as after DROP TABLE.
    assert!(count((true, false)) > 100 && count((false, true)) > 100 && count((false, false)) == 3);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 100 && sound < variants.len() / 2);
}

/// SQLite's check overlooks surplus values in the indexes of tables WITHOUT ROWID, but VACUUM then calls them malformed.
#[test]
fn surplus_values_without_rowid() {
    let mut found = 0;
    for (index, table) in [("b", ""), ("b, c", ""), ("b", ", UNIQUE (c, a)")] {
        // With another order of texts, the key has to be there a second time. The definition says otherwise.
        let make = |change: &str| {
            file(&format!(
                "CREATE TABLE t(a TEXT COLLATE NOCASE PRIMARY KEY, b, c{table}) WITHOUT ROWID;
                 CREATE INDEX i ON t({index}, a COLLATE BINARY); INSERT INTO t VALUES ('x', 1, 2), ('y', 2, 3); {change}"
            ))
        };
        let t = Temp::new("surplus");
        for (change, fine) in
            [("", true), ("UPDATE sqlite_schema SET sql = replace(sql, 'BINARY', 'NOCASE') WHERE name = 'i'", false)]
        {
            std::fs::write(&t.0, make(change)).unwrap();
            assert_eq!(sqlite_verdict(&t.0), Ok(vec![]));
            assert_eq!(trouble(&t.0).is_ok(), fine, "{index} {table}: {:?}", trouble(&t.0));
            std::fs::write(&t.0, make(change)).unwrap();
            let o = sqlite_parcheck::check_file(&t.0).unwrap();
            assert_eq!(o.errors.iter().any(|e| e.contains("wrong number of values")), !fine, "{:?}", o.errors);
            assert!(!fine || o.error_count == 0, "{:?}", o.errors);
            found += usize::from(!fine);
        }
    }
    assert_eq!(found, 3);
}

/// If all columns are in the key, SQLite cannot copy rows with one value too many. If not, it ignores that.
#[test]
fn surplus_values_in_keys() {
    let columns = [
        ("a, b, PRIMARY KEY (a)", "a, PRIMARY KEY (a)", false),
        ("a, b, c, PRIMARY KEY (b, a)", "a, b, PRIMARY KEY (b, a)", false),
        ("a, b, c, d AS (a), PRIMARY KEY (b, a)", "a, b, d AS (a), PRIMARY KEY (b, a)", false),
        ("a, b, c, PRIMARY KEY (a)", "a, b, PRIMARY KEY (a)", true),
        ("a, b, PRIMARY KEY (b, a)", "a, b, PRIMARY KEY (b, a)", true),
        // Twice in the key.
        ("a, b, PRIMARY KEY (a, a COLLATE NOCASE)", "a, PRIMARY KEY (a, a COLLATE NOCASE)", false),
    ];
    let t = Temp::new("keys");
    for (before, after, fine) in columns {
        let names = if before.contains("c,") { "a, b, c" } else { "a, b" };
        for rows in [1, 2, 300] {
            let b = file(&format!(
                "CREATE TABLE t({before}) WITHOUT ROWID; WITH n(a, b, c) AS (SELECT 1, 2, 3 UNION ALL
                 SELECT a + 1, b, c FROM n WHERE a < {rows}) INSERT INTO t({names}) SELECT {names} FROM n;
                 UPDATE sqlite_schema SET sql = 'CREATE TABLE t({after}) WITHOUT ROWID'"
            ));
            std::fs::write(&t.0, &b).unwrap();
            assert_eq!(sqlite_verdict(&t.0), Ok(vec![]));
            let copy = format!("CREATE TABLE x({after}) WITHOUT ROWID; INSERT INTO x SELECT * FROM t");
            let copy = Connection::open(&t.0).unwrap().execute_batch(&copy);
            assert_eq!(copy.is_ok(), fine, "{after}, {rows}: {copy:?}");
            std::fs::write(&t.0, &b).unwrap();
            // With such an order, VACUUM fails too.
            assert!(trouble(&t.0).is_ok() || !fine, "{after}, {rows}: {:?}", trouble(&t.0));
            std::fs::write(&t.0, &b).unwrap();
            let o = sqlite_parcheck::check_file(&t.0).unwrap();
            assert_eq!(o.errors.iter().any(|e| e.contains("too many values")), !fine, "{after}: {:?}", o.errors);
            assert!(!fine || o.error_count == 0, "{:?}", o.errors);
        }
    }
}

/// AUTOINCREMENT needs a table for its last numbers. SQLite's check does not look for it, but nothing can be added.
#[test]
fn table_of_the_last_numbers() {
    let base = "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a); INSERT INTO t(a) VALUES ('x'), ('y'); \
                CREATE TABLE u(a); INSERT INTO u VALUES (1);";
    let other = |sql: &str| format!("UPDATE sqlite_schema SET sql = '{sql}' WHERE name = 'sqlite_sequence'");
    let list: [(String, bool); 15] = [
        (String::new(), true),
        ("DELETE FROM sqlite_sequence".into(), true),
        ("INSERT INTO sqlite_sequence VALUES ('t', 1), ('t', 'x'), (NULL, NULL), ('gone', 7)".into(), true),
        (other("CREATE TABLE sqlite_sequence(name,seq)"), true),
        (other("CREATE TABLE sqlite_sequence(NAME TEXT, b INT)"), true),
        (other("CREATE TABLE SQLITE_sequence(name,seq)"), false),
        (other("CREATE TABLE sqlite_sequence(name\u{c}seq)"), false),
        (other("CREATE TABLE sqlite_sequence(name)"), false),
        (other("CREATE TABLE sqlite_sequence(name,seq,x)"), false),
        (other("CREATE TABLE sqlite_sequencf(name,seq)"), false),
        ("DELETE FROM sqlite_schema WHERE name = 'sqlite_sequence'".into(), false),
        (
            "UPDATE sqlite_schema SET name = 'other', tbl_name = 'other', sql = 'CREATE TABLE other(name,seq)' \
          WHERE name = 'sqlite_sequence'"
                .into(),
            false,
        ),
        // Without AUTOINCREMENT, nobody needs it.
        (
            "DELETE FROM sqlite_schema WHERE name = 'sqlite_sequence'; UPDATE sqlite_schema \
          SET sql = 'CREATE TABLE t(id INTEGER PRIMARY KEY, a)' WHERE name = 't'"
                .into(),
            true,
        ),
        ("UPDATE sqlite_schema SET sql = replace(sql, 'CREATE', 'create') WHERE name = 'sqlite_sequence'".into(), true),
        (
            "UPDATE sqlite_schema SET sql = 'CREATE TABLE sqlite_sequence(name)' WHERE name = 'sqlite_sequence'; \
          UPDATE sqlite_schema SET sql = 'CREATE TABLE t(id INTEGER PRIMARY KEY, a)' WHERE name = 't'"
                .into(),
            true,
        ),
    ];
    for (change, fine) in list {
        let b = file(&format!("{base} {change}"));
        let t = Temp::new("sequence");
        std::fs::write(&t.0, &b).unwrap();
        let add = Connection::open(&t.0).unwrap().execute("INSERT INTO t(a) VALUES (1)", []);
        assert_eq!(add.is_ok(), fine, "{change}: {add:?}");
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        let found = o.errors.iter().any(|e| e.starts_with("t: AUTOINCREMENT needs"));
        assert_eq!(found, !fine, "{change}: {:?}", o.errors);
        // Without its definition, the page of the table belongs to nobody.
        assert!(!fine || o.errors.iter().all(|e| e == "page 3: never used"), "{change}: {:?}", o.errors);
    }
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
        (5, "unistr_quote(@)"),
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
    assert!(!certain(1001, "@") && !certain(60, "@ + @") && !certain(5, "unistr_quote(@)"), "{results:?}");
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
    assert_eq!(seen, [172, 42, 26]);
}

/// The columns of the schema have types as well, but SQLite never writes anything else there. So the
/// rows are made in another table, whose page then becomes the first page.
#[test]
fn types_in_the_schema() {
    let base = "CREATE TABLE t(a UNIQUE, b); CREATE INDEX i ON t(b); CREATE VIEW v AS SELECT a FROM t; \
                CREATE TRIGGER g AFTER INSERT ON t BEGIN SELECT 1; END; INSERT INTO t VALUES (1, 2), (3, 4);";
    let values = [
        "NULL",
        "0",
        "1",
        "2",
        "3",
        "4",
        "-1",
        "2.0",
        "2.5",
        "9e999",
        "'2'",
        "' 3 '",
        "'4x'",
        "'2.0'",
        "''",
        "x''",
        "x'32'",
        "x'74'",
        "'t'",
        "'table'",
        "'T'",
        "CAST(@ AS BLOB)",
        "CAST(@ AS INT)",
        "'x' || @ || char(0)",
        "CAST(@ AS REAL)",
        "@",
    ];
    let mut variants = vec![];
    for row in 1..=5 {
        for col in ["type", "name", "tbl_name", "rootpage", "sql"] {
            for v in values {
                for enc in ["UTF-8", "UTF-16le"] {
                    let v = v.replace('@', col);
                    let t = Temp::new("types");
                    let c = Connection::open(&t.0).unwrap();
                    c.execute_batch(&format!(
                        "PRAGMA encoding = '{enc}'; PRAGMA page_size = 4096; {base} CREATE TABLE s(type, name, tbl_name, rootpage, sql);
                         INSERT INTO s SELECT * FROM sqlite_schema WHERE name <> 's';
                         UPDATE s SET {col} = {v} WHERE rowid = {row};"
                    ))
                    .unwrap();
                    drop(c);
                    let mut b = std::fs::read(&t.0).unwrap();
                    let page = b.split_off(b.len() - 4096);
                    assert_eq!(page[0], 13);
                    let end = 8 + 2 * usize::from(page[4]);
                    b[108 + 10..4096].copy_from_slice(
                        &page[18..].iter().chain(&[0; 100]).take(4096 - 118).copied().collect::<Vec<_>>(),
                    );
                    b[100..100 + end].copy_from_slice(&page[..end]);
                    b[100 + end..4096].copy_from_slice(&page[100 + end..]);
                    b[31] -= 1;
                    variants.push((format!("{enc}: {col} of row {row} is {v}"), b));
                }
            }
        }
    }
    // The name of an automatic index as a blob does no harm in UTF-8, but in UTF-16.
    let index = ["sqlite_autoindex_t_1: schema entry does not match its definition".to_string()];
    let sound = compare_except(&variants, |errors| errors == index);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 100, "{sound}");
}

/// Tables without rowid whose key has another type than its values, or has a column twice.
#[test]
fn keys_of_tables() {
    let swapped = |before: &str, rows: &str, after: &str| {
        let sql = format!(
            "CREATE TABLE t({before}) WITHOUT ROWID; INSERT INTO t VALUES {rows}; \
             UPDATE sqlite_schema SET sql = 'CREATE TABLE t({after}) WITHOUT ROWID'"
        );
        (sql.clone(), file(&sql))
    };
    let mut variants = vec![];
    let near: Vec<i64> =
        [1i64 << 53, 1 << 54, i64::MAX - 1024, -(1 << 53), 5].iter().flat_map(|&n| n - 3..=n + 3).collect();
    for pair in near.windows(2).chain(near.windows(3)) {
        let rows: Vec<_> = pair.iter().map(|n| format!("({n}, 0)")).collect();
        for order in ["", " DESC"] {
            for kind in ["REAL", "NUMERIC", "TEXT", "", "DOUBLE"] {
                let key = format!("b, PRIMARY KEY (a{order})");
                variants.push(swapped(&format!("a INT, {key}"), &rows.join(", "), &format!("a {kind}, {key}")));
            }
        }
    }
    let texts = ["'a'", "'A'", "'b'", "1", "NULL"];
    let row = |i: usize| format!("({}, {}, {})", texts[i % 5], texts[i / 5 % 5], i / 25);
    for i in 0..50 {
        for j in i + 1..50 {
            let rows = format!("{}, {}", row(i), row(j));
            if rows.contains("NULL") {
                continue;
            }
            for key in ["a, a COLLATE nocase, d", "a COLLATE nocase, a, d"] {
                variants.push(swapped("a, x, d, PRIMARY KEY (a, x, d)", &rows, &format!("a, d, PRIMARY KEY ({key})")));
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 100 && sound + 100 < variants.len(), "{sound}");
}

/// Expressions at which SQLite stops with an error, for some rows, for all, or even for none. As it
/// says nothing about the database then, this program must not call it sound.
#[test]
fn failing_expressions() {
    let least = "-9223372036854775807 - 1";
    let exprs = [
        "a + 1",
        "upper(a)",
        "abs(5)",
        "abs(a)",
        "json_extract(a, '$.x')",
        "a ->> '$.x'",
        "a -> 'x'",
        "date(a)",
        "strftime('%Y', a, 'localtime')",
        "timediff(a, a)",
        "coalesce(1, date('now'))",
        "printf('%s', a)",
        "a LIKE 'x' ESCAPE 'yy'",
        "unistr(a)",
        "zeroblob(a)",
        "CASE WHEN a = 1 THEN 1 ELSE abs(@) END",
        "coalesce(a, 1, abs(@))",
        "iif(a = 1, 1, abs(@))",
        "a = 1 OR abs(@)",
        "a IN (1, abs(@))",
        "a IN (1, 2, abs(@))",
        "a IN (1, 2, abs(a))",
        "a IN (@, abs(a))",
        "a IN (abs(a), @)",
        "a || (1, 2)",
        "coalesce(1, (1, 2))",
        "a IN (1, (1, 2))",
        "(a, 1) = (1, 1)",
        "abs(@)",
        "nullif(abs(@), 1)",
        "max(1, abs(@))",
        "1 BETWEEN 2 AND abs(@)",
        "typeof(abs(@))",
        "json('{bad')",
        "json_extract(a, 'x')",
        "json_extract('{\"x\": 1}', a)",
        "'{bad' ->> 'x'",
        "a ->> 0",
        "json_valid(a)",
        "json_valid('{bad')",
        "min(a, abs(@))",
        "max(a, 1, abs(a))",
        "trim(abs(@))",
        "instr(a, abs(@))",
        "hex(abs(@)) || a",
        "replace(a, 'x', abs(@))",
        "round(abs(@)) + a",
        "sign(abs(@)) OR a",
    ];
    let tables = [
        "b AS (@)",
        "b TEXT AS (@)",
        "b INT AS (@) NOT NULL",
        "b AS (@), c TEXT AS (b)",
        "b AS (@), c AS (b), d REAL AS (c)",
        "b, CHECK (@)",
        "b, CHECK (1 OR @)",
        "b, CHECK (@ OR 1)",
        "b TEXT AS (@) STORED",
        "b TEXT AS (@), CHECK (b OR 1)",
    ];
    let indexes = ["(@)", "(a) WHERE @", "(a, @)", "(a) WHERE a AND @"];
    let rows = [
        "",
        "(1)",
        "(NULL)",
        "('{bad')",
        "(-9223372036854775807 - 1)",
        "('{\"x\": 1}'), (2)",
        "('\\zz')",
        "('abc'), (3), (NULL)",
        "('now')",
    ];
    let mut variants = vec![];
    for e in exprs.map(|e| e.replace('@', least)) {
        for r in rows {
            let insert = if r.is_empty() { String::new() } else { format!("INSERT INTO t VALUES {r};") };
            let mut add = |setup: &str, name: &str, sql: String| {
                let change = sql.replace('\'', "''");
                let b =
                    file(&format!("{setup}; {insert} UPDATE sqlite_schema SET sql = '{change}' WHERE name = '{name}'"));
                variants.push((format!("{sql}; {insert}"), b));
            };
            for t in tables {
                add("CREATE TABLE t(a)", "t", format!("CREATE TABLE t(a, {})", t.replace('@', &e)));
            }
            for i in indexes {
                let sql = format!("CREATE INDEX i ON t{}", i.replace('@', &e));
                add("CREATE TABLE t(a); CREATE INDEX i ON t(a)", "i", sql);
            }
        }
    }
    let results: Vec<(bool, bool, Option<String>)> = variants
        .par_iter()
        .map(|(what, b)| {
            let t = Temp::new("failing");
            std::fs::write(&t.0, b).unwrap();
            let theirs = sqlite_verdict(&t.0);
            let o = sqlite_parcheck::check_file(&t.0).unwrap();
            let (sound, fine) = (o.error_count == 0 && !o.incomplete, theirs == Ok(vec![]));
            let wrong = if fine { o.error_count > 0 } else { sound };
            (
                sound,
                theirs.is_err(),
                wrong.then(|| format!("{what}: SQLite: {theirs:?}, here: {:?} {:?}", o.errors, o.notes)),
            )
        })
        .collect();
    let wrong: Vec<_> = results.iter().filter_map(|r| r.2.as_ref()).collect();
    assert!(wrong.is_empty(), "{} of {}: {:#?}", wrong.len(), variants.len(), &wrong[..wrong.len().min(20)]);
    let (sound, stopped) = (results.iter().filter(|r| r.0).count(), results.iter().filter(|r| r.1).count());
    println!("{} variants, {sound} of them sound, and SQLite stops at {stopped}", variants.len());
    assert!(sound > 200 && stopped > 200, "{sound} {stopped}");
}

/// What is said about a file, which must not contradict SQLite: `None` if it could not be verified.
fn verdict(what: &str, b: &[u8]) -> Option<bool> {
    let t = Temp::new("verdict");
    std::fs::write(&t.0, b).unwrap();
    let theirs = sqlite_verdict(&t.0);
    let o = sqlite_parcheck::check_file(&t.0).unwrap();
    let ours = if o.error_count > 0 { Some(false) } else { (!o.incomplete).then_some(true) };
    let agree = ours.is_none_or(|ours| ours == (theirs == Ok(vec![])));
    assert!(agree, "{what}: SQLite: {theirs:?}, here: {:?} {:?}", o.errors, o.notes);
    ours
}

/// Characters of every length in the definitions of databases in every encoding. In half of the files, the
/// definition has got another character than the data.
#[test]
fn characters_in_definitions() {
    let chars = [
        0x7f, 0x80, 0xe9, 0xff, 0x100, 0x15f, 0x7ff, 0x800, 0x20ac, 0xd7ff, 0xe000, 0xfffd, 0xfffe, 0xffff, 0x1_0000,
        0x1_f600, 0x3_ffff, 0x4_0000, 0xf_ffff, 0x10_0000, 0x10_ff7f, 0x10_ff80, 0x10_ffe4, 0x10_ffff,
    ]
    .map(|c| char::from_u32(c).unwrap());
    let definitions = [
        (
            "CREATE TABLE t(a); INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN b DEFAULT 'x@y'; CREATE INDEX i ON t(b)",
            "t",
        ),
        ("CREATE TABLE t(a); INSERT INTO t VALUES ('@'), ('x'); CREATE INDEX i ON t(a) WHERE a = '@'", "i"),
        ("CREATE TABLE t(a); INSERT INTO t VALUES ('@'), ('x'); CREATE INDEX i ON t(a || '@')", "i"),
        ("CREATE TABLE t(a CHECK (a <> '@')); INSERT INTO t VALUES ('x')", "t"),
        ("CREATE TABLE t(a CHECK (a = '@')); INSERT INTO t VALUES ('@')", "t"),
    ];
    let mut variants = vec![];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (sql, name) in definitions {
            for (i, c) in chars.iter().enumerate() {
                for other in [*c, chars[(i + 1) % chars.len()], '\u{fffd}'] {
                    let change =
                        format!("UPDATE sqlite_schema SET sql = replace(sql, '{c}', '{other}') WHERE name = '{name}'");
                    let sql = format!("PRAGMA encoding = '{encoding}'; {}; {change}", sql.replace('@', &c.to_string()));
                    variants.push((sql.escape_debug().to_string(), file(&sql)));
                }
            }
        }
    }
    let seen: Vec<_> = variants.par_iter().map(|(what, b)| verdict(what, b)).collect();
    let count = |v| seen.iter().filter(|s| **s == v).count();
    println!("{} sound, {} damaged, {} not verified", count(Some(true)), count(Some(false)), count(None));
    assert!(count(Some(true)) > 400 && count(Some(false)) > 300);
    // The version of SQLite decides what becomes of these two characters, but only in UTF-16.
    let depends = |sql: &str| sql.contains("UTF-16") && ["\\u{fffe}", "\\u{ffff}"].iter().any(|c| sql.contains(c));
    let wrong: Vec<_> = variants.iter().zip(&seen).filter(|(v, s)| s.is_none() && !depends(&v.0)).collect();
    assert!(wrong.is_empty() && count(None) > 30, "{:?}", wrong.first().map(|w| &w.0.0));
}

/// Defaults of columns that were added later. The index has the value of one default, and the definition
/// has got another one.
#[test]
fn defaults_of_added_columns() {
    let defaults = [
        "0",
        "-0",
        "1",
        "+1",
        "-1",
        "(- +1)",
        "(+ -1)",
        "1.0",
        "1e0",
        "1.5",
        "-1.5",
        "9223372036854775807",
        "9223372036854775808",
        "-9223372036854775807",
        "-9223372036854775808",
        "-9223372036854775809",
        "1e18",
        "1e19",
        "0x10",
        "-0x10",
        "0x7fffffffffffffff",
        "0xffffffffffffffff",
        "-0x8000000000000000",
        "1_000",
        "1000",
        "'1'",
        "'-1'",
        "'+1'",
        "'0x10'",
        "' 1 '",
        "'1e0'",
        "x'31'",
        "NULL",
        "true",
        "false",
        "''",
        "(1)",
        "(-1)",
    ];
    let mut pairs = vec![];
    for ty in ["", "INT", "REAL", "TEXT", "BLOB", "NUMERIC"] {
        for a in defaults {
            pairs.extend(defaults.map(|b| (ty, a, b)));
        }
    }
    let seen: Vec<_> = pairs
        .par_iter()
        .map(|(ty, a, b)| {
            let sql = format!(
                "CREATE TABLE t(a); INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN b {ty} DEFAULT {a};
                 CREATE INDEX i ON t(b); UPDATE sqlite_schema SET sql = '{}' WHERE name = 't'",
                format!("CREATE TABLE t(a, b {ty} DEFAULT {b})").replace('\'', "''")
            );
            (verdict(&sql, &file(&sql)), a == b)
        })
        .collect();
    let count = |v| seen.iter().filter(|s| s.0 == v).count();
    println!("{} sound, {} damaged, {} not verified", count(Some(true)), count(Some(false)), count(None));
    assert!(seen.iter().all(|s| !s.1 || s.0 != Some(false)));
    // Those are numbers that are large, or that become text with a fraction: the result depends on the version.
    assert_eq!(count(None), 17 * defaults.len());
    assert!(count(Some(true)) > 500 && count(Some(false)) > 4000);
}

/// Definitions that must be understood completely, each with rows that suit them.
#[test]
fn understood_definitions() {
    let list = [
        ("a CHECK (rowid > 0)", ""),
        ("a CHECK (_rowid_ + oid > 0 OR a = 5)", ""),
        ("rowid CHECK (rowid = 1)", ""),
        ("a CHECK (a = 1 OR round(a) = 7)", ""),
        ("a, FOREIGN KEY (a DESC) REFERENCES t(a)", ""),
        ("a, generated always CHECK (generated IS NULL)", ""),
        ("a generated always, always generated", ""),
        ("a generated always NOT NULL", ""),
        ("a, FOREIGN KEY (a ASC) REFERENCES t(a ASC)", ""),
        ("a, FOREIGN KEY (a COLLATE nocase) REFERENCES t(a COLLATE nocase DESC)", ""),
    ];
    for (columns, options) in list {
        let sql = format!(
            "CREATE TABLE t(a); INSERT INTO t VALUES (1); CREATE INDEX i ON t(a);
             UPDATE sqlite_schema SET sql = 'CREATE TABLE t({columns}){options}' WHERE name = 't'"
        );
        let sql = if columns.starts_with("rowid") {
            sql.replace("ON t(a)", "ON t(rowid)").replace("t(a);", "t(rowid);")
        } else {
            sql
        };
        assert_eq!(verdict(&sql, &file(&sql)), Some(true), "{sql}");
    }
    // A number as text does not belong into a column of a numeric type, as ALWAYS is one on its own.
    for (column, sound) in [
        ("generated always", false),
        ("generated generated always", true),
        ("a always", false),
        ("a generated always", true),
        ("a int generated always", false),
        ("a text generated always", true),
        ("a generated", false),
    ] {
        let sql = format!(
            "CREATE TABLE t(a); INSERT INTO t VALUES ('5'); UPDATE sqlite_schema SET sql = 'CREATE TABLE t({column})'"
        );
        assert_eq!(verdict(&sql, &file(&sql)), Some(sound), "{sql}");
    }
}

/// What depends on a value that is not computed here must neither be called wrong nor right.
#[test]
fn uncertain_columns() {
    for columns in
        ["g AS (unicode(a)), h AS (g)", "g AS (a), h AS (unicode(g) + a)", "f AS (unicode(a)), g AS (f), h AS (a + g)"]
    {
        for index in ["(h)", "(a) WHERE h > 1", "(g, h) WHERE a > 1", "(a) WHERE h > 1 AND a < 3", "(a, h) WHERE g > 1"]
        {
            let sql = format!(
                "CREATE TABLE t(a, {columns}); INSERT INTO t VALUES (1), (2.25), (3), (NULL), ('x'); CREATE INDEX i ON t{index}"
            );
            assert_eq!(verdict(&sql, &file(&sql)), None, "{sql}");
        }
    }
}

/// Every pair of expressions: the values are those of the first one, and the definition has the second one.
#[test]
fn computed_functions() {
    let text = [
        "trim(b)",
        "ltrim(b)",
        "rtrim(b, ' b')",
        "trim(b, a)",
        "replace(b, 'b', a)",
        "replace(b, ' ', '')",
        "instr(b, 'b')",
        "instr(b, a)",
        "hex(b)",
        "hex(a)",
        "max(b COLLATE NOCASE, 'X')",
    ];
    let number = [
        "round(a)",
        "round(a, 1)",
        "round(b)",
        "min(a, 2)",
        "max(a, b)",
        "min(b, 'c', a)",
        "sign(a)",
        "sign(b)",
        "hex(b) < '7'",
        "a < 1e10",
        "a <= 1e10",
        "a < 1e22",
        "a > 2.5e8",
    ];
    let json = [
        "json_extract(b, '$.x')",
        "json_extract(b, '$.y')",
        "json_extract(b, '$.y[1]')",
        "json_extract(b, '$[2]')",
        "json_extract(b, '$')",
        "b ->> 'x'",
        "b -> 'x'",
        "b ->> '$.y[2]'",
        "b -> 'y'",
        "b -> 0",
        "json_valid(b)",
        "json(b)",
        "json_type(b)",
        "json_type(b, '$.y')",
        "json_array_length(b)",
        "json_array_length(b, '$.y')",
    ];
    let fraction = &json[2];
    let documents =
        r#"(1, '{"x": 1, "y": [1, 2.5, "z"]}'), (2, '{"x": "1", "y": null}'), (3, '[1, 2, 3]'), (4, '7'), (5, '{}')"#;
    let numbers = "(1, 'x'), (-2.5, x'6162'), (3, NULL), (NULL, 'b'), ('12', x''), (1e10, '7.5'), (0, '')";
    let mixed = "(1, 'x'), (-2.5, ' ab '), (3, NULL), ('12', x'6162'), (1e10, ''), (0, 'É')";
    let both = [&text[..], &number].concat();
    let times = [
        "date(a)",
        "datetime(a) IS a",
        "strftime('%Y', a)",
        "date(a, '+1 month')",
        "time(a, '+90 minutes')",
        "julianday(a)",
        "unixepoch(a)",
        "date(b, 'unixepoch')",
        "strftime('%s', b, 'unixepoch', 'start of year')",
        "quote(a)",
        "printf('%05d', b)",
        "concat(a, '-', b)",
        "concat_ws('/', a, b, 7)",
        "unicode(a)",
        "octet_length(a)",
        "char(65, b % 50 + 60)",
        "unhex(a)",
        "ceil(b / 1000.0)",
        "floor(b / 1000.0)",
        "mod(b, 7)",
        "sqrt(b)",
    ];
    // Only some values of the last one are computed here: blobs and numbers with a fraction as text are not.
    let groups: [(&str, &[&str], bool); 5] = [
        ("(1, 'x'), ('b', ' ab '), (3, NULL), (NULL, 'b,b'), ('12', '3bb12'), (7, ''), (0, 'É')", &text, true),
        (numbers, &number, true),
        (documents, &json, true),
        (
            "('2024-02-29', 1), ('2023-12-31 23:59:58', 86400), ('12:30', 1700000000), ('ab', 0), (NULL, 77)",
            &times,
            true,
        ),
        (mixed, &both, false),
    ];
    let mut variants = vec![];
    for (rows, exprs, certain) in groups {
        for encoding in ["UTF-8", "UTF-16le"] {
            for (first, second) in exprs.iter().flat_map(|e| exprs.iter().map(move |f| (e, f))) {
                for (table, index) in [
                    ("a, b", "(@)"),
                    ("a, b", "(a) WHERE @"),
                    ("a, b, g AS (@)", "(g, a)"),
                    ("a, b, g TEXT AS (@)", "(g)"),
                    ("a, b, g INT AS (@) STORED", "(a) WHERE g"),
                ] {
                    let sql = |e: &str| {
                        [
                            format!("CREATE TABLE t({})", table.replace('@', e)),
                            format!("CREATE INDEX i ON t{}", index.replace('@', e)),
                        ]
                    };
                    let [t, i] = sql(first);
                    let [t2, i2] = sql(second).map(|s| s.replace('\'', "''"));
                    variants.push((
                        // A number with a fraction would become text here.
                        certain
                            && !(table.contains("TEXT") && second.starts_with(['j', 'c', 'f', 'm', 's']) && exprs.len() == times.len())
                            && !(table.contains("TEXT") && (rows == numbers || [first, second].contains(&fraction))),
                        first == second,
                        format!(
                            "PRAGMA encoding = '{encoding}'; {t}; {i}; INSERT INTO t(a, b) VALUES {rows};
                             UPDATE sqlite_schema SET sql = '{t2}' WHERE name = 't'; UPDATE sqlite_schema SET sql = '{i2}' WHERE name = 'i'"
                        ),
                    ));
                }
                if first == second {
                    // Rows that were there before the condition.
                    let sql = format!("CREATE TABLE t(a, b, CHECK ({first}))").replace('\'', "''");
                    variants.push((
                        certain,
                        false,
                        format!(
                            "PRAGMA encoding = '{encoding}'; CREATE TABLE t(a, b); INSERT INTO t VALUES {rows};
                             UPDATE sqlite_schema SET sql = '{sql}'"
                        ),
                    ));
                }
            }
        }
    }
    let seen: Vec<_> =
        variants.par_iter().map(|(certain, same, sql)| (*certain, *same, verdict(sql, &file(sql)), sql)).collect();
    let count = |v| seen.iter().filter(|s| s.2 == v).count();
    println!("{} sound, {} damaged, {} not verified", count(Some(true)), count(Some(false)), count(None));
    let unsure: Vec<_> = seen.iter().filter(|s| s.0 && s.2.is_none()).map(|s| s.3).take(3).collect();
    assert!(unsure.is_empty(), "{unsure:#?}");
    assert!(seen.iter().all(|s| !s.1 || s.2 != Some(false)));
    assert!(count(Some(true)) > 500 && count(Some(false)) > 3000);
}

/// Text in UTF-16 that ends in the middle of a character.
#[test]
fn halves_of_characters() {
    let texts = ["6100", "610062", "61", "00d8", "3dd8", "3dd800de", "3dd800", "00dc", "3dd86100", "6100d8"];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for text in texts {
            for index in ["a", "a || 'x'", "'x' || a", "a || a", "upper(a)", "length(a)", "a < 'b'", "a LIKE 'a%'"] {
                let sql = format!(
                    "PRAGMA encoding = '{encoding}'; CREATE TABLE t(a);
                     INSERT INTO t VALUES (CAST(x'{text}' AS TEXT)); CREATE INDEX i ON t({index})"
                );
                verdict(&sql, &file(&sql));
            }
        }
    }
}

/// Long texts are only read where they matter: a number does not belong into a numeric column as text.
#[test]
fn long_texts_and_types() {
    let mut variants = vec![];
    for length in [5, 998, 999, 1000, 1001, 3000] {
        for text in [format!("{:01$}", 7, length), format!("{:01$}", 7, length - 1) + "x", " ".repeat(length)] {
            for ty in ["", "INT", "REAL", "NUMERIC", "TEXT", "BLOB", "ANY"] {
                for strict in ["", " STRICT"] {
                    // The type that leaves the text as it is.
                    let first = if strict.is_empty() { "" } else { "ANY" };
                    for rest in ["", " NOT NULL", " CHECK (b > 0)", ", c AS (b || 'x')", ", c INT AS (b) NOT NULL"] {
                        let sql =
                            format!("CREATE TABLE t(a INT, b {ty}{rest}){strict}").replace("c INT AS", "c TEXT AS");
                        let b = file(&format!(
                            "CREATE TABLE t(a INT, b {first}){strict}; INSERT INTO t VALUES (1, '{text}');
                             UPDATE sqlite_schema SET sql = '{}'",
                            sql.replace('\'', "''")
                        ));
                        variants.push((format!("{sql}: {length} {:?}", &text[text.len() - 3..]), b));
                    }
                }
            }
        }
    }
    let seen: Vec<_> = variants.par_iter().map(|(what, b)| verdict(what, b)).collect();
    let count = |v| seen.iter().filter(|s| **s == v).count();
    println!("{} sound, {} damaged, {} not verified", count(Some(true)), count(Some(false)), count(None));
    assert!(count(Some(true)) > 200 && count(Some(false)) > 200);
}

/// Two databases with something of everything, and each of their bits changed. SQLite's check overlooks many of these
/// changes, so it has to use what is called sound here: it reads everything, adds rows, renames, drops, and so on.
#[test]
fn every_bit() {
    let bases = [
        "PRAGMA page_size = 512; CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a UNIQUE, b);
         CREATE INDEX i ON t(b); CREATE VIEW v AS SELECT a FROM t; CREATE TABLE w(k PRIMARY KEY, b) WITHOUT ROWID;
         CREATE TRIGGER g AFTER UPDATE ON t BEGIN SELECT 1; END; CREATE VIRTUAL TABLE r USING rtree(id, x, y);
         INSERT INTO t(a, b) VALUES ('x', 2), (3.5, 'four'), (NULL, x'05'); INSERT INTO w VALUES (1, 2), ('k', NULL);
         INSERT INTO r VALUES (1, 2, 3), (2, -5, 0.5);",
        "PRAGMA page_size = 1024; PRAGMA encoding = 'UTF-16le'; PRAGMA auto_vacuum = 1;
         CREATE TABLE p(x INT NOT NULL CHECK (x < 99), y TEXT DEFAULT 'q', z AS (x + 1) STORED, PRIMARY KEY (y, x DESC));
         CREATE INDEX j ON p(z, y COLLATE NOCASE) WHERE x > 1; CREATE UNIQUE INDEX e ON p(x * 2);
         CREATE TABLE gone(x); INSERT INTO gone VALUES (zeroblob(3000)); INSERT INTO p(x, y) VALUES (1, 'a'), (2, 'B');
         INSERT INTO p(x, y) VALUES (3, printf('%.*c', 700, 'c')); DROP TABLE gone;
         CREATE TABLE s(n INTEGER PRIMARY KEY, m ANY, o INT REFERENCES s(n)) STRICT;
         INSERT INTO s VALUES (5, zeroblob(1500), 5), (6, NULL, 5);",
    ];
    let number = |name: &str, default: usize| std::env::var(name).map_or(default, |v| v.parse().unwrap());
    // SQLite never writes a name as a BLOB. With some of them, it goes wrong in UTF-16 only.
    let blobs = |p: &std::path::Path| {
        let sql = "SELECT count(*) FROM sqlite_schema WHERE 'blob' IN (typeof(type), typeof(name), typeof(tbl_name))";
        Connection::open(p).unwrap().query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() > 0
    };
    // All of them take a quarter of an hour.
    let (step, first) = (number("BIT_STEP", 41), number("FUZZ_SEED", 0));
    for base in bases {
        let b = file(base);
        let bits: Vec<usize> = (first % step..8 * b.len()).step_by(step).collect();
        let results: Vec<_> = bits
            .par_iter()
            .map(|&bit| {
                let t = Temp::new("bit");
                let (mut b, at) = (b.clone(), bit / 8);
                b[at] ^= 1 << (bit % 8);
                std::fs::write(&t.0, &b).unwrap();
                let ours = sqlite_parcheck::check_file(&t.0);
                let errors = ours.as_ref().map_or(0, |o| o.error_count);
                let sound = ours.as_ref().is_ok_and(|o| o.error_count == 0 && !o.incomplete);
                let theirs = sqlite_verdict(&t.0);
                let breaks = || [what_breaks(&t.0), trouble(&t.0).err().into_iter().collect()].concat();
                let problem = match (sound, theirs == Ok(vec![])) {
                    (true, false) => Some(format!("missed: {theirs:?}")),
                    // A file for a later version of SQLite can only be read. And views and triggers may use what does
                    // not exist.
                    (true, true) => breaks().into_iter().find(|p| {
                        let unknown =
                            p.contains("error in view v: ") || p.contains("error in trigger g: no such column");
                        // VACUUM fails like this, too, for sound databases that SQLite made with
                        // SQLITE_DBCONFIG_LEGACY_FILE_FORMAT, if they have generated columns and DESC.
                        let legacy = (44..48).contains(&at) && p.contains("has 2 columns but 3 values were supplied");
                        !(unknown || legacy || at == 18 && p.contains("readonly"))
                    }),
                    (false, true) if errors > 0 && !blobs(&t.0) && breaks().is_empty() => {
                        Some(format!("only here: {:?}", ours.unwrap().errors))
                    }
                    _ => None,
                };
                let around = String::from_utf8_lossy(&b[at.saturating_sub(9)..(at + 9).min(b.len())]).into_owned();
                (sound, problem.map(|p| format!("byte {at}, bit {}, {around:?}: {p}", bit % 8)))
            })
            .collect();
        let problems: Vec<_> = results.iter().filter_map(|r| r.1.as_ref()).collect();
        println!("{} changes, {} of them sound", results.len(), results.iter().filter(|r| r.0).count());
        assert!(problems.is_empty(), "{} problems: {:#?}", problems.len(), &problems[..problems.len().min(400)]);
    }
}
