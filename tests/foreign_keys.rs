//! Foreign keys: `PRAGMA foreign_key_check` decides what is right.
mod common;
use common::*;
use rayon::prelude::*;
use rusqlite::Connection;
use sqlite_parcheck::{Options, Outcome, check_file_with};
use std::collections::BTreeMap;
use std::path::Path;

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn ours(p: &Path) -> Outcome {
    check_file_with(p, Options { foreign_keys: true, ..Options::default() }).unwrap()
}

/// The rows that SQLite lists, by table and what they refer to, with the number of times.
type Rows = BTreeMap<(String, String), BTreeMap<Option<i64>, usize>>;

fn theirs(p: &Path) -> Result<Rows, String> {
    let c = Connection::open(p).unwrap();
    let read = || -> rusqlite::Result<Rows> {
        let mut out = Rows::new();
        let mut s = c.prepare("PRAGMA foreign_key_check")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            *out.entry((r.get(0)?, r.get(2)?)).or_default().entry(r.get(1)?).or_default() += 1;
        }
        Ok(out)
    };
    read().map_err(|e| e.to_string())
}

/// The same from the messages here.
fn listed(o: &Outcome) -> Rows {
    let mut out = Rows::new();
    for e in &o.errors {
        let (table, rest) = e.split_once(": row ").unwrap_or_else(|| panic!("{e}"));
        let (row, to) = rest.rsplit_once(" refers to a row that is missing in ").unwrap_or_else(|| panic!("{e}"));
        // Without rowid, SQLite does not say which one it is.
        let row = if row.starts_with('(') { None } else { Some(row.parse().unwrap()) };
        *out.entry((table.into(), to.into())).or_default().entry(row).or_default() += 1;
    }
    out
}

fn pick(r: &mut Rng, list: &[&str]) -> String {
    list[r.below(list.len())].to_string()
}

fn value(r: &mut Rng) -> String {
    let same = [
        "NULL",
        "0",
        "1",
        "1.0",
        "'1'",
        "'1.0'",
        "' 1 '",
        "'01'",
        "x'31'",
        "-1",
        "2",
        "2.5",
        "'2.5'",
        "'2.50'",
        "1e0",
        "'1e0'",
        "'a'",
        "'A'",
        "'a '",
        "'A  '",
        "'ä'",
        "'Ä'",
        "''",
        "x''",
        "' '",
        "x'61'",
        "-0.0",
        "'-0'",
        "9007199254740993",
        "'9007199254740993'",
        "9007199254740992.0",
        "9223372036854775807",
        "9223372036854775807.0",
        "-9223372036854775808",
        "'9223372036854775808'",
        "1e300",
        "'a' || char(0) || 'b'",
        "'A' || char(0) || 'c'",
        "'a' || char(0) || 'bc'",
        "'\u{1f600}'",
    ];
    // Some of the last ones are not the same for all versions of SQLite.
    let known = if r.below(60) == 0 { same.len() } else { 22 };
    if r.below(3) == 0 { pick(r, &same[..known]) } else { (r.below(12) as i64 - 1).to_string() }
}

const TYPES: [&str; 9] =
    ["", "INTEGER", "INT", "TEXT", "REAL", "NUMERIC", "BLOB", "TEXT COLLATE NOCASE", "COLLATE RTRIM"];

/// Tables that refer to each other and themselves, with keys of all kinds.
fn database(seed: u64) -> (String, Vec<u8>) {
    let mut r = Rng(seed);
    let r = &mut r;
    let mut sql = vec![];
    let mut names = vec![];
    // What suits the keys of the tables so far.
    let mut suitable: Vec<(usize, &str, &str)> = vec![];
    for t in 0..1 + r.below(3) {
        let types: Vec<String> = (0..3).map(|_| pick(r, &TYPES)).collect();
        let [a, b, c] = &types[..] else { unreachable!() };
        let mut without = false;
        let kind = r.below(9);
        let fitting: &[(&str, &str)] = match kind {
            0 => &[("b", ""), ("c", "(a)"), ("a", "(A)")],
            1 | 3 => &[("b", ""), ("c", "(a)"), ("c", "(b)"), ("a", "(b)")],
            2 => &[("c", ""), ("b", "(a)")],
            4 => &[("a, b", ""), ("c, b", "(a, b)"), ("b, a", "(b, a)")],
            5 => &[("a, b", ""), ("b, c", "(a, c)"), ("c, b", "(c, a)")],
            6 => &[("b", "(c)"), ("a, c", "(b, a)"), ("c, b", "(a, b)")],
            7 => &[("b", "(b)"), ("a", "(b)"), ("a, b", "(b, c)"), ("b, c", "(c, b)")],
            _ => &[],
        };
        suitable.extend(fitting.iter().map(|(from, to)| (t, *from, *to)));
        let key = match kind {
            0 => format!("a INTEGER PRIMARY KEY, b {b}, c {c}"),
            1 => format!("a INTEGER PRIMARY KEY, b {b} UNIQUE, c {c}"),
            2 => format!("a {a} PRIMARY KEY, b {b}, c {c}"),
            3 => {
                without = true;
                format!("a {a} PRIMARY KEY, b {b} UNIQUE, c {c}")
            }
            4 => format!("a {a}, b {b}, c {c}, PRIMARY KEY (b, a)"),
            5 => {
                without = true;
                format!("a {a}, b {b}, c {c}, PRIMARY KEY (c, a)")
            }
            6 => format!("a {a}, b {b}, c {c}, UNIQUE (a, b), UNIQUE (c)"),
            7 => format!("a {a}, b {b} AS (a), c {c} AS (a || 'x') STORED, UNIQUE (b), UNIQUE (c, b)"),
            _ => format!("a {a}, b {b}, c {c}"),
        };
        let generated = key.contains(" AS ");
        let mut links = String::new();
        for _ in 0..r.below(3) {
            if !suitable.is_empty() && r.below(6) > 0 {
                let (t, from, to) = suitable[r.below(suitable.len())];
                links += &format!(", FOREIGN KEY ({from}) REFERENCES t{t} {to}");
                continue;
            }
            let to = pick(r, &["t0", "t1", "t2", "T0", "\"t1\"", "gone", "v"]);
            let to = if r.below(20) > 0 { format!("t{}", r.below(3)) } else { to };
            links += &match r.below(8) {
                0 => format!(", FOREIGN KEY (a) REFERENCES {to}"),
                1 => format!(", FOREIGN KEY (b) REFERENCES {to} (a) ON DELETE CASCADE"),
                2 => format!(", FOREIGN KEY (c) REFERENCES {to} (B) DEFERRABLE INITIALLY DEFERRED"),
                3 => format!(", FOREIGN KEY (a, b) REFERENCES {to}"),
                4 => format!(", FOREIGN KEY (c, a) REFERENCES {to} (b, a) MATCH FULL"),
                5 => format!(", FOREIGN KEY (b, c) REFERENCES {to} (a, b)"),
                6 => format!(", FOREIGN KEY (b, b) REFERENCES {to} (c, b)"),
                _ => format!(", FOREIGN KEY (c) REFERENCES {to} (c)"),
            };
        }
        sql.push(format!("CREATE TABLE t{t}({key}{links}){}", if without { " WITHOUT ROWID" } else { "" }));
        names.push((t, generated));
        for i in 0..r.below(3) {
            let key =
                pick(r, &["a", "b", "c", "a, b", "b, a", "c, b", "a COLLATE NOCASE", "b COLLATE BINARY", "a + 1"]);
            let filter = if r.below(6) == 0 { " WHERE a > 0" } else { "" };
            let unique = if r.below(4) > 0 { "UNIQUE " } else { "" };
            sql.push(format!("CREATE {unique}INDEX i{t}_{i} ON t{t}({key}){filter}"));
        }
    }
    sql.push("CREATE VIEW v AS SELECT 1 AS a".into());
    let t = Temp::new("keys");
    let c = Connection::open(&t.0).unwrap();
    let encoding = pick(r, &["UTF-8", "UTF-8", "UTF-16le", "UTF-16be"]);
    c.execute_batch(&format!(
        "PRAGMA encoding = '{encoding}'; PRAGMA foreign_keys = OFF; PRAGMA synchronous = OFF; PRAGMA journal_mode = OFF"
    ))
    .unwrap();
    // Some definitions are not allowed.
    let done: Vec<_> = sql.iter().filter(|s| c.execute_batch(s).is_ok()).cloned().collect();
    c.execute_batch("BEGIN").unwrap();
    for (t, generated) in names {
        for _ in 0..[3, 20, 60][r.below(3)] {
            let (values, columns) = if generated {
                (value(r), "a")
            } else {
                (format!("{}, {}, {}", value(r), value(r), value(r)), "a, b, c")
            };
            let _ = c.execute_batch(&format!("INSERT OR IGNORE INTO t{t}({columns}) VALUES ({values})"));
        }
    }
    c.execute_batch("COMMIT").unwrap();
    // The default counts for rows that were there before.
    if r.below(5) == 0 {
        let _ = c.execute_batch("ALTER TABLE t0 ADD COLUMN d REFERENCES t1");
        let _ = c.execute_batch("ALTER TABLE t1 ADD COLUMN d DEFAULT 5");
    }
    drop(c);
    (format!("seed {seed}, {encoding}: {}", done.join("; ")), std::fs::read(&t.0).unwrap())
}

#[test]
fn same_rows_as_sqlite() {
    let kinds: Vec<usize> = (0..env("SCHEMA_ROUNDS", 100) * 10)
        .into_par_iter()
        .map(|i| {
            let (what, b) = database(env("FUZZ_SEED", 1) << 32 | i);
            let t = Temp::new("same");
            std::fs::write(&t.0, b).unwrap();
            let (o, theirs) = (ours(&t.0), theirs(&t.0));
            let text = || format!("{what}\n  here: {:?} {:?}\n  SQLite: {theirs:?}", o.errors, o.notes);
            assert_eq!(o.error_count, o.foreign_keys, "{}", text());
            let unsuitable = o.errors.iter().any(|e| e.contains(" does not suit "));
            match &theirs {
                // It stops at the first one.
                Err(e) => {
                    assert!(e.contains("foreign key mismatch") && unsuitable, "{}", text());
                    0
                }
                Ok(rows) if o.incomplete => {
                    // What is listed is right, even if it is not all.
                    let all = |(k, found): (_, &BTreeMap<_, usize>)| {
                        found.iter().all(|(row, n)| rows.get(k).and_then(|r| r.get(row)).is_some_and(|m| m >= n))
                    };
                    assert!(!unsuitable && listed(&o).iter().all(all), "{}", text());
                    1
                }
                Ok(rows) => {
                    assert!(!unsuitable && listed(&o) == *rows, "{}", text());
                    if rows.is_empty() { 2 } else { 3 }
                }
            }
        })
        .collect();
    let mut n = [0; 4];
    kinds.iter().for_each(|k| n[*k] += 1);
    println!("{} mismatches, {} not certain, {} without and {} with missing rows", n[0], n[1], n[2], n[3]);
    assert!(n[0] > 100 && n[1] < n[3] && n[2] > 100 && n[3] > 100, "{n:?}");
}

#[test]
fn messages_and_status() {
    let run = |sql: &str, options: &[&str]| {
        let t = Temp::new("status");
        Connection::open(&t.0).unwrap().execute_batch(&format!("PRAGMA foreign_keys = OFF; {sql}")).unwrap();
        let p = std::process::Command::new(env!("CARGO_BIN_EXE_sqlite-parcheck")).args(options).arg(&t.0).output();
        let p = p.unwrap();
        let name = format!("{}: ", t.0.display());
        (p.status.code().unwrap(), String::from_utf8(p.stdout).unwrap().replace(&name, ""))
    };
    let sql = "CREATE TABLE p(a INTEGER PRIMARY KEY, b UNIQUE); INSERT INTO p VALUES (1, 'x'), (2, 'y');
        CREATE TABLE c(k TEXT PRIMARY KEY, a REFERENCES p, b REFERENCES p(b)) WITHOUT ROWID;
        INSERT INTO c VALUES ('one', 1, 'x'), ('two', NULL, NULL), ('three', 3, 'y');";
    let (code, out) = run(sql, &[]);
    assert!(code == 0 && out.starts_with("ok ("), "{out}");
    let (code, out) = run(sql, &["-f"]);
    assert_eq!(
        (code, &out[..]),
        (1, "c: row ('three') refers to a row that is missing in p\nFOREIGN KEYS VIOLATED, 1 error\n")
    );
    let (code, out) = run(&format!("{sql} DELETE FROM c WHERE a = 3"), &["--foreign-keys"]);
    assert!(code == 0 && out.starts_with("ok ("), "{out}");
    let (code, out) = run("CREATE TABLE p(a); CREATE TABLE c(a, b REFERENCES p(a))", &["-f"]);
    let error = "c: the foreign key (b) does not suit p, as there is no PRIMARY KEY or UNIQUE index for the columns it refers to";
    assert_eq!((code, out), (1, format!("{error}\nFOREIGN KEYS VIOLATED, 1 error\n")));
    // Only so many rows are named, always the same ones.
    for (n, more) in [(100, None), (101, Some(1)), (20_000, Some(19_900))] {
        let sql = format!(
            "CREATE TABLE c(a REFERENCES gone); WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {n})
             INSERT INTO c SELECT i FROM n"
        );
        let (code, out) = run(&sql, &["-f", "-m", "1000"]);
        let mut lines: Vec<_> =
            (1..=100).map(|i| format!("c: row {i} refers to a row that is missing in gone")).collect();
        lines.extend(more.map(|n| format!("c: {n} more rows refer to rows that are missing in gone")));
        lines.sort();
        lines.push(format!("FOREIGN KEYS VIOLATED, {} error{}", lines.len(), if lines.len() == 1 { "" } else { "s" }));
        assert_eq!((code, out.lines().map(String::from).collect::<Vec<_>>()), (1, lines));
    }
    // With other damage, it is not only that.
    let (code, out) = run(
        &format!("{sql} PRAGMA writable_schema = 1; UPDATE sqlite_schema SET rootpage = 99 WHERE name = 'c'"),
        &["-f"],
    );
    assert!(code == 1 && out.contains("CORRUPT") && !out.contains(" refers to "), "{out}");
    let (code, out) = run(
        "CREATE TABLE p(a CHECK (a <> 5)); INSERT INTO p VALUES (1); CREATE TABLE c(a REFERENCES q);
        INSERT INTO c VALUES (1); PRAGMA ignore_check_constraints = 1; INSERT INTO p VALUES (5)",
        &["-f"],
    );
    assert!(code == 1 && out.ends_with("CORRUPT, 2 errors\n") && out.contains("missing in q"), "{out}");
}
