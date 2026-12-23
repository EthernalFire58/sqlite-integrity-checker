//! Random table and index definitions, as varied as SQLite accepts. No false alarms allowed,
//! and random damage must be noticed.
mod common;
use common::*;
use rusqlite::Connection;
use rusqlite::types::Value;
use sqlite_parcheck::check_file;

const TYPES: [&str; 32] = [
    "",
    "INT",
    "INTEGER",
    "TEXT",
    "REAL",
    "BLOB",
    "NUMERIC",
    "VARCHAR(10)",
    "DOUBLE PRECISION",
    "BOOLEAN",
    "DATETIME",
    "FLOATING POINT",
    "CHARINT",
    "'12' TEXT",
    "\"INT\" TEXT",
    "X /* CHAR */ Y",
    "[REAL](5)",
    "VAR/**/CHAR(-1, +2)",
    "TEXT -- INT\n",
    "STRING",
    "DECIMAL(10,5)",
    "\"BIG INT\"",
    "UNSIGNED BIG INT",
    "NVARCHAR(100)",
    "CLOB",
    "BLOBTEXT",
    "FLOAT",
    "integer",
    "Date",
    "TINYINT(1)",
    "ANY",
    "'quoted type'",
];
const NAMES: [&str; 14] = [
    "a",
    "b",
    "c",
    "\"d e\"",
    "[f,g]",
    "`h``i`",
    "\"j\"\"k\"",
    "Ünal",
    "_l",
    "\"select\"",
    "key",
    "m1",
    "\"(\"",
    "'n'",
];
const COLLS: [&str; 5] = ["BINARY", "NOCASE", "RTRIM", "nocase", "\"RTRIM\""];
const DEFAULTS: [&str; 22] = [
    "0",
    "1",
    "-1",
    "+5",
    "1.0",
    "1.5",
    "-0.0",
    "1e3",
    "'text'",
    "'12'",
    "' 12.50 '",
    "'1e2'",
    "''",
    "NULL",
    "x'00ff'",
    "TRUE",
    "false",
    "bareword",
    "\"dq\"",
    "(1+2)",
    "0x1F",
    "CURRENT_TIMESTAMP",
];

fn pick<'a>(r: &mut Rng, v: &[&'a str]) -> &'a str {
    v[r.below(v.len())]
}

fn one_in(r: &mut Rng, n: usize) -> bool {
    r.below(n) == 0
}

fn expr(r: &mut Rng, cols: &[&str], depth: usize) -> String {
    let c = pick(r, cols);
    if depth == 0 {
        return match r.below(5) {
            0 => r.below(60).to_string(),
            1 => "'abc'".into(),
            2 => "1.5".into(),
            _ => c.into(),
        };
    }
    let a = expr(r, cols, depth - 1);
    let b = expr(r, cols, depth - 1);
    match r.below(26) {
        0 => format!("{c} IS NOT NULL"),
        1 => format!("{c} IS NULL"),
        2 => format!("{c} NOTNULL"),
        3 => format!("({a}) > ({b})"),
        4 => format!("{c} <= {}", pick(r, &["10", "'m'", "-3.5", "x'41'", "'12'", "NULL"])),
        5 => format!("{c} = {}", pick(r, &["10", "'m'", "7", "''", "'5'", "1.0"])),
        6 => format!("{} < {c}", pick(r, &["10", "'m'", "2.5"])),
        7 => format!("{c} IN (1, 'a', 2.5, NULL)"),
        8 => format!("{c} NOT IN (1, 2, 3)"),
        9 => format!("{c} BETWEEN 5 AND 'z'"),
        10 => format!("({a}) AND ({b})"),
        11 => format!("({a}) OR NOT ({b})"),
        12 => format!("{c} COLLATE NOCASE = 'ABC'"),
        13 => format!("length({c}) > 3"),
        14 => format!("{c} LIKE 'a%'"),
        15 => format!("{c} IS {}", pick(r, &["5", "NOT 5", "'x'", "NOT NULL"])),
        16 => format!("CASE WHEN {a} THEN {b} ELSE {c} END"),
        17 => format!("{}({c}{}) > 'b'", pick(r, &["trim", "ltrim", "rtrim"]), pick(r, &["", ", ' a'", ", 'x1'"])),
        18 => format!("{}({a}, {b}) >= {c}", pick(r, &["min", "max"])),
        19 => format!("instr({c}, {}) > 0", pick(r, &["'a'", "1", "x'41'", "''", "NULL"])),
        20 => format!("replace({c}, {}, 'zz') <> {c}", pick(r, &["'a'", "'1'", "''", "' '"])),
        21 => format!("round({c}{}) < 9", pick(r, &["", ", 1", ", 0", ", 3"])),
        22 => format!("sign({c}) = {}", pick(r, &["1", "-1", "0"])),
        23 => format!("hex({c}) < '5'"),
        24 => format!("{c} < {}", pick(r, &["1e10", "1e22", "2.5e8", "1e-3"])),
        _ => format!("{c} <> {}", pick(r, &["0", "'b '", "1e2"])),
    }
}

fn key(r: &mut Rng, cols: &[&str], exprs: bool) -> String {
    let n = 1 + r.below(3);
    (0..n)
        .map(|_| {
            let mut s =
                if exprs && one_in(r, 7) { format!("({})", expr(r, cols, 1)) } else { pick(r, cols).to_string() };
            if one_in(r, 4) {
                s += &format!(" COLLATE {}", pick(r, &COLLS));
            }
            s + pick(r, &["", "", " ASC", " DESC"])
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn table_sql(r: &mut Rng, name: &str, cols: &[&str]) -> String {
    let conflict = |r: &mut Rng| pick(r, &["", "", "", " ON CONFLICT IGNORE", " ON CONFLICT REPLACE"]);
    let strict = one_in(r, 8);
    let mut pk = false;
    let mut items = vec![];
    for (i, c) in cols.iter().enumerate() {
        let ty = if strict { pick(r, &["INT", "INTEGER", "TEXT", "REAL", "BLOB", "ANY"]) } else { pick(r, &TYPES) };
        let mut s = format!("{c} {ty}");
        for _ in 0..r.below(3) {
            if one_in(r, 4) {
                s += pick(r, &[" CONSTRAINT x", " CONSTRAINT \"y z\""]);
            }
            let more = match r.below(9) {
                0 if !pk => {
                    pk = true;
                    format!(" PRIMARY KEY{}{}", pick(r, &["", " DESC", " ASC"]), conflict(r))
                }
                1 => format!(" NOT NULL{}", conflict(r)),
                2 => format!(" UNIQUE{}", conflict(r)),
                3 => format!(" DEFAULT {}", pick(r, &DEFAULTS)),
                4 => format!(" COLLATE {}", pick(r, &COLLS)),
                5 => format!(" CHECK ({})", expr(r, cols, 1)),
                6 => " REFERENCES p(q) ON DELETE SET NULL ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED".into(),
                7 if i > 0 => format!(
                    "{} AS ({}){}",
                    pick(r, &["", " GENERATED ALWAYS"]),
                    expr(r, &cols[..i], 1),
                    pick(r, &["", " STORED", " VIRTUAL"])
                ),
                _ => " NULL".into(),
            };
            s += &more;
        }
        items.push(s);
    }
    for _ in 0..r.below(3) {
        items.push(match r.below(4) {
            0 if !pk => {
                pk = true;
                format!("PRIMARY KEY ({}){}", key(r, cols, false), conflict(r))
            }
            1 => format!("CHECK ({})", expr(r, cols, 2)),
            2 => format!("FOREIGN KEY ({}) REFERENCES p MATCH FULL", pick(r, cols)),
            _ => format!("CONSTRAINT u UNIQUE ({}){}", key(r, cols, false), conflict(r)),
        });
    }
    let without = pk && one_in(r, 3);
    let options = match (without, strict) {
        (true, true) => " WITHOUT ROWID, STRICT",
        (true, false) => " WITHOUT ROWID",
        (false, true) => " STRICT",
        _ => "",
    };
    let sep = pick(r, &[", ", ",\n  ", " /* c, ( */ , ", " -- x ' (\n, "]);
    format!("CREATE TABLE {name}({}){options}", items.join(sep))
}

fn random_value(r: &mut Rng) -> Value {
    const TEXTS: [&str; 16] =
        ["", "a", "A", "abc", "ABC", "abc ", "b", "12", " 7 ", "1e2", "0x1F", "-5", "é", "zz", "1.50", "Abc  "];
    match r.below(12) {
        0 | 1 => Value::Null,
        2 => Value::Real(r.below(40) as f64 / 4.0),
        3 => Value::Real(r.bits() as f64 / 1e9),
        4 => Value::Blob(vec![r.bits() as u8; r.below(5)]),
        5 => Value::Text("long ".repeat(r.below(900))),
        6..=8 => Value::Text(pick(r, &TEXTS).into()),
        9 => Value::Integer(r.bits() as i64),
        _ => Value::Integer(r.below(60) as i64 - 10),
    }
}

/// Runs statements, ignoring those that SQLite rejects; returns what was accepted.
fn random_db(r: &mut Rng, t: &Temp) -> Vec<String> {
    let c = Connection::open(&t.0).unwrap();
    let mut log = vec![];
    let mut run = |s: String| {
        let ok = c.execute_batch(&s).is_ok();
        if ok {
            log.push(s);
        }
        ok
    };
    run("PRAGMA synchronous=OFF".into());
    run(format!("PRAGMA page_size={}", 512 << r.below(5)));
    run(format!("PRAGMA encoding='{}'", pick(r, &["UTF-8", "UTF-8", "UTF-16le", "UTF-16be"])));
    run(format!("PRAGMA auto_vacuum={}", r.below(3)));
    let mut tables: Vec<(String, Vec<&str>)> = vec![];
    for i in 0..1 + r.below(3) {
        let mut cols = NAMES.to_vec();
        while cols.len() > 2 + i {
            cols.remove(r.below(cols.len()));
        }
        cols.push("z");
        let name = pick(r, &["t", "\"my table\"", "[x,y]", "\"T\"\"q\"", "tbl_1", "Ağaç"]).to_string();
        // Rejected definitions are replaced, so that most databases have several tables.
        for _ in 0..12 {
            if run(table_sql(r, &name, &cols)) {
                tables.push((name, cols));
                break;
            }
        }
    }
    let mut n = 0;
    for step in 0..3 {
        for (name, cols) in &tables {
            for _ in 0..r.below(3) {
                n += 1;
                let filter = if one_in(r, 3) { format!(" WHERE {}", expr(r, cols, 1 + n % 2)) } else { String::new() };
                let unique = pick(r, &["", "", "", "UNIQUE "]);
                run(format!(
                    "CREATE {unique}INDEX {}{n}\" ON {name}({}){filter}",
                    pick(r, &["\"i", "\"on ", "\"i ("]),
                    key(r, cols, true)
                ));
            }
            let quoted: Vec<String> = cols.iter().map(|c| c.to_string()).collect();
            let _ = c.execute_batch("BEGIN");
            for _ in 0..r.below(150) {
                let k = 1 + r.below(quoted.len());
                let marks = vec!["?"; k].join(",");
                let vals: Vec<Value> = (0..k).map(|_| random_value(r)).collect();
                let _ = c.execute(
                    &format!(
                        "INSERT OR {} INTO {name}({}) VALUES({marks})",
                        pick(r, &["IGNORE", "REPLACE"]),
                        quoted[..k].join(",")
                    ),
                    rusqlite::params_from_iter(vals),
                );
                if one_in(r, 4) {
                    let (a, b) = (pick(r, cols), pick(r, cols));
                    let _ = c.execute(
                        &format!("UPDATE OR {} {name} SET {a} = ? WHERE {b} < ?", pick(r, &["IGNORE", "REPLACE"])),
                        [random_value(r), random_value(r)],
                    );
                }
                if one_in(r, 12) {
                    let _ = c.execute(&format!("DELETE FROM {name} WHERE {} = ?", pick(r, cols)), [random_value(r)]);
                }
            }
            let _ = c.execute_batch("COMMIT");
        }
        // Schema changes rewrite the stored SQL or leave short records behind.
        let Some(at) = tables.len().checked_sub(1).map(|n| r.below(n + 1)) else { break };
        let (name, cols) = &mut tables[at];
        match r.below(6) {
            0 | 1 => {
                run(format!(
                    "ALTER TABLE {name} ADD COLUMN new{step} {}{} DEFAULT {}{}",
                    pick(r, &TYPES),
                    pick(r, &["", " NOT NULL", " COLLATE NOCASE"]),
                    pick(r, &DEFAULTS),
                    pick(r, &["", "", " CHECK (z IS NOT 99)"]),
                ));
            }
            2 => {
                let k = r.below(cols.len());
                if cols[k] != "z" && run(format!("ALTER TABLE {name} RENAME COLUMN {} TO \"re named\"", cols[k])) {
                    cols[k] = "\"re named\"";
                }
            }
            3 => {
                let k = r.below(cols.len());
                if cols[k] != "z" && run(format!("ALTER TABLE {name} DROP COLUMN {}", cols[k])) {
                    cols.remove(k);
                }
            }
            4 => {
                let new = format!("\"renamed {step}\"");
                if run(format!("ALTER TABLE {name} RENAME TO {new}")) {
                    *name = new;
                }
            }
            _ => {
                run("VACUUM".into());
            }
        }
    }
    log
}

fn rounds(shard: u64) {
    let (mut tables, mut indexes, mut clean, mut unsure, mut caught) = (0, 0, 0, 0, 0);
    let mut problems = vec![];
    for i in 0..env("SCHEMA_ROUNDS", 150) {
        let mut r = Rng((shard + 100 * env("FUZZ_SEED", 0)) << 32 | i);
        let t = Temp::new("schema");
        let log = random_db(&mut r, &t);
        // Things such as a NOT NULL generated column added later may be broken from the start.
        let theirs = sqlite_verdict(&t.0);
        let o = check_file(&t.0).unwrap();
        tables += o.stats.tables;
        indexes += o.stats.indexes;
        if theirs == Ok(vec![]) {
            clean += 1;
            unsure += u32::from(o.incomplete);
            if o.error_count > 0 {
                let shown: Vec<_> = o.errors.iter().take(3).chain(&o.notes).collect();
                problems.push(format!("FALSE ALARM shard {shard} round {i}: {shown:#?}\n{}", log.join(";\n")));
                continue;
            }
        } else if o.error_count == 0 && !o.incomplete {
            problems.push(format!("MISSED shard {shard} round {i}: {theirs:?}\n{}", log.join(";\n")));
            continue;
        }
        let mut b = std::fs::read(&t.0).unwrap();
        for _ in 0..1 + r.below(2) {
            let at = 100 + r.below(b.len() - 100);
            b[at] = b[at].wrapping_add(1 + r.below(255) as u8);
        }
        std::fs::write(&t.0, &b).unwrap();
        let ours = check_file(&t.0);
        if sqlite_verdict(&t.0) != Ok(vec![]) {
            caught += 1;
            if ours.is_ok_and(|o| o.error_count == 0 && !o.incomplete) {
                problems.push(format!(
                    "MISSED DAMAGE shard {shard} round {i}: {:?}\n{}",
                    sqlite_verdict(&t.0),
                    log.join(";\n")
                ));
            }
        }
    }
    println!(
        "shard {shard}: {clean} sound databases ({unsure} not entirely verified), {tables} tables, {indexes} indexes, {caught} damaged"
    );
    let n = problems.len();
    problems.truncate(4);
    assert!(n == 0, "{n} problems\n{}", problems.join("\n\n"));
    assert!(clean > 0 && caught > 0);
    // Some 30% of them, as there are many blobs and numbers with long fractions, whose text depends on the version, as
    // may what round() makes of them. With few databases, chance alone could exceed the limit.
    assert!(clean < 400 || unsure * 5 < clean * 2, "too much is left unverified");
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

macro_rules! shards { ($($f:ident $n:literal)*) => { $(#[test] fn $f() { rounds($n) })* } }
shards! { schemas_a 1 schemas_b 2 schemas_c 3 schemas_d 4 }
