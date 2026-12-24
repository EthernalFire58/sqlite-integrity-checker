//! Whatever SQLite reports as corrupt must be reported here too.
mod common;
use common::*;
use rusqlite::Connection;
use rusqlite::config::DbConfig;
use sqlite_parcheck::check_file;

/// Damage that keeps the b-trees valid, made by swapping the schema under SQLite's feet.
fn logical(name: &str, setup: &str, damage: &str, want: &str) {
    let t = Temp::new(name);
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(setup).unwrap();
    c.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
    c.execute_batch("PRAGMA writable_schema=ON").unwrap();
    c.execute_batch(damage).unwrap();
    drop(c);
    let theirs = sqlite_verdict(&t.0);
    assert_ne!(theirs, Ok(vec![]), "{name}: SQLite sees no damage");
    let ours = check_file(&t.0).unwrap().errors;
    assert!(ours.iter().any(|e| e.contains(want)), "{name}: wanted {want:?}\nours: {ours:#?}\nsqlite: {theirs:?}");
}

const ROWS: &str = "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<3000)";

#[test]
fn logical_damage() {
    let t = format!(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT); CREATE INDEX ia ON t(a); CREATE INDEX ip ON t(b) WHERE b > 10; {ROWS} INSERT INTO t SELECT i, 'v'||i, i FROM n;"
    );
    // While the index is hidden from the schema, SQLite does not maintain it.
    let hide = |ix: &str, dml: &str| {
        format!(
            "CREATE TEMP TABLE keep AS SELECT * FROM sqlite_schema WHERE name='{ix}'; DELETE FROM sqlite_schema WHERE name='{ix}'; \
             PRAGMA schema_version=1000; {dml}; INSERT INTO sqlite_schema SELECT * FROM keep; PRAGMA schema_version=2000;"
        )
    };
    logical("missing", &t, &hide("ia", "INSERT INTO t VALUES(5000, 'new', 1)"), "row 5000 missing from index ia");
    logical("extra", &t, &hide("ia", "DELETE FROM t WHERE id=77"), "entry ('v77', 77) in index ia matches no row");
    logical("changed", &t, &hide("ia", "UPDATE t SET a='V77' WHERE id=77"), "row 77 missing from index ia");
    logical("partial", &t, &hide("ip", "UPDATE t SET b=5 WHERE id=77"), "wrong # of entries in index ip");
    // What is stored beside an expression that is not computed here is still compared.
    let t2 = t.replace("ON t(a)", "ON t(hex(a), b)");
    logical("beside", &t2, &hide("ia", "UPDATE t SET b=5 WHERE id=77"), "row 77 missing from index ia");
    logical("beside, extra", &t2, &hide("ia", "DELETE FROM t WHERE id=77"), "matches no row");
    let redefine = |from: &str, to: &str| {
        format!("UPDATE sqlite_schema SET sql=replace(sql, '{from}', '{to}'); PRAGMA schema_version=1000;")
    };
    logical(
        "unique",
        &format!("{t} INSERT INTO t VALUES(9000, 'v5', 1);"),
        &redefine("CREATE INDEX ia", "CREATE UNIQUE INDEX ia"),
        "non-unique entry ('v5')",
    );
    logical(
        "null",
        &format!("{t} INSERT INTO t VALUES(9000, NULL, 1);"),
        &redefine("a TEXT", "a TEXT NOT NULL"),
        "NULL value in t.a (row 9000)",
    );
    logical("check", &t, &redefine("b INT", "b INT CHECK(b<>42)"), "CHECK constraint failed in t (row 42)");
    logical("type", &t, &redefine("b INT", "b TEXT"), "NUMERIC value in t.b");
    logical(
        "strict",
        &format!("{t} INSERT INTO t VALUES(9000, 'x', 'y');"),
        &redefine("b INT)", "b INT) STRICT"),
        "non-INT value in t.b (row 9000)",
    );
    logical(
        "collation",
        &format!("{t} INSERT INTO t VALUES(9000, 'V1', 1);"),
        &redefine("ON t(a)", "ON t(a COLLATE NOCASE)"),
        "out of order",
    );
    logical("renamed", &t, &redefine("INDEX ia", "INDEX ib"), "ia: schema entry does not match");
    logical("leak", &t, "DELETE FROM sqlite_schema WHERE name='ia'; PRAGMA schema_version=1000;", "never used");
}

/// Programs with their own lower() write files that look damaged; the output has to say so, but only
/// where that is possible.
#[test]
fn note_about_letters() {
    let notes = |table: &str, index: &str, set: &str| {
        let t = Temp::new("letters");
        let c = Connection::open(&t.0).unwrap();
        c.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
        c.execute_batch(&format!(
            "PRAGMA ignore_check_constraints = ON; PRAGMA writable_schema = ON; CREATE TABLE t(id INTEGER PRIMARY KEY, {table}); CREATE INDEX i ON t({index});
             INSERT INTO t(id, a) VALUES (1, 'A'), (2, 'b'); CREATE TEMP TABLE k AS SELECT * FROM sqlite_schema WHERE name = 'i';
             DELETE FROM sqlite_schema WHERE name = 'i'; PRAGMA schema_version = 100; UPDATE t SET a = '{set}' WHERE id = 1;
             INSERT INTO sqlite_schema SELECT * FROM k; PRAGMA schema_version = 200;"
        ))
        .unwrap();
        drop(c);
        let o = check_file(&t.0).unwrap();
        assert_eq!(o.error_count > 0, sqlite_verdict(&t.0) != Ok(vec![]), "{:?}", o.errors);
        (o.error_count > 0, o.notes.iter().filter(|n| n.contains("ICU")).count())
    };
    assert_eq!(notes("a", "lower(a)", "z"), (true, 1));
    assert_eq!(notes("a", "id) WHERE (a LIKE 'a'", "z"), (true, 1));
    assert_eq!(notes("a, g AS (upper(a))", "g", "z"), (true, 1));
    assert_eq!(notes("a", "a", "z"), (true, 0));
    assert_eq!(notes("a", "lower(a)", "a"), (false, 0));
    assert_eq!(notes("a CHECK (a = upper(a) OR a = 'b')", "id", "z"), (true, 1));
    assert_eq!(notes("a CHECK (a <> 'z')", "id", "z"), (true, 0));
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

fn seed() -> u64 {
    env("FUZZ_SEED", 0)
}

/// Random bytes are overwritten and both verdicts compared.
fn fuzz(shard: u64, rounds: u64) {
    let bases: Vec<_> = schemas()
        .into_iter()
        .map(|(n, s)| {
            let t = build(n, s, 40 + shard + 100 * seed(), 260);
            let bytes = std::fs::read(&t.0).unwrap();
            assert_eq!(check_file(&t.0).unwrap().error_count, 0, "{n}");
            (n, bytes)
        })
        .collect();
    let (mut caught, mut stricter) = (0, 0);
    let mut missed = vec![];
    for i in 0..rounds {
        let mut r = Rng((shard + 100 * seed()) << 32 | i);
        let (name, base) = &bases[r.below(bases.len())];
        let mut b = base.clone();
        damage(&mut r, &mut b);
        if b == *base {
            continue;
        }
        let t = Temp::new("fuzz");
        std::fs::write(&t.0, &b).unwrap();
        let theirs = sqlite_verdict(&t.0);
        let ours = check_file(&t.0);
        let bad = ours.as_ref().map_or(true, |o| o.error_count > 0 || o.incomplete);
        if theirs != Ok(vec![]) {
            if !bad {
                if let Ok(dir) = std::env::var("FUZZ_KEEP") {
                    std::fs::write(format!("{dir}/{name}-{shard}-{i}.db"), &b).unwrap();
                }
                missed.push(format!(
                    "shard {shard} round {i} ({name}): missed {theirs:?}, notes {:?}",
                    ours.as_ref().unwrap().notes
                ));
            }
            caught += u32::from(bad);
        } else if bad {
            stricter += 1;
            println!("stricter: {name}: {:?}", ours.map(|o| o.errors[..o.errors.len().min(2)].to_vec()));
        }
    }
    println!("shard {shard}: caught {caught}, stricter {stricter}");
    assert!(missed.is_empty(), "{missed:#?}");
    assert!(caught > rounds as u32 / 4);
}

/// Damage to nothing but the text of a definition, by letters and by words.
fn fuzz_sql(shard: u64) {
    let mut bases: Vec<(String, Temp)> =
        schemas().into_iter().map(|(n, s)| (n.to_string(), build(n, s, 60 + shard, 40))).collect();
    let extra = "CREATE TABLE t(id INTEGER PRIMARY KEY AUTOINCREMENT, a VARCHAR(20) COLLATE nocase NOT NULL ON CONFLICT ABORT DEFAULT 'x', \
         b DECIMAL(10, -2) UNIQUE REFERENCES t(id) ON DELETE SET NULL ON UPDATE NO ACTION MATCH FULL DEFERRABLE INITIALLY DEFERRED, \
         c REAL CONSTRAINT k CHECK (c IS NULL OR c BETWEEN -1e99 AND 1e99), d DEFAULT (1 + 2), \
         e INT GENERATED ALWAYS AS (b + 1) STORED, CONSTRAINT p UNIQUE (a, c DESC) ON CONFLICT IGNORE, \
         FOREIGN KEY (a, b) REFERENCES u (x, y) ON DELETE CASCADE, CHECK (a <> 'zz')); \
         CREATE UNIQUE INDEX IF NOT EXISTS i1 ON t(id DESC, a COLLATE BINARY) WHERE c > 1.5 AND a IS NOT NULL;
         CREATE VIEW w(x, y) AS WITH q AS (SELECT DISTINCT a.b, count(*) FILTER (WHERE c > 1) OVER (PARTITION BY d ORDER BY e \
         ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) n FROM t AS a LEFT JOIN u ON a.id = u.x, (VALUES (1, 2)) z WHERE a.b IN \
         (SELECT 1 UNION ALL SELECT 2)) SELECT b, n FROM q GROUP BY 1, 2 HAVING n > 1 ORDER BY 1 DESC LIMIT 5 OFFSET 1;
         CREATE TRIGGER g AFTER UPDATE OF a, b ON t FOR EACH ROW WHEN new.b <> old.b BEGIN \
         INSERT OR IGNORE INTO t(a, b) VALUES (new.a, 1), ('q', 2) ON CONFLICT (b) DO UPDATE SET c = excluded.c + 1 WHERE d; \
         UPDATE t SET a = 1, (b, c) = (SELECT 1, 2) WHERE EXISTS (SELECT 1); DELETE FROM t WHERE id = old.id; \
         SELECT CASE WHEN new.a THEN RAISE(ABORT, 'no') ELSE CAST(1 AS INT) END; END;";
    bases.push(("rich".into(), build("rich", extra, 5, 40)));
    let (mut rejected, mut accepted, mut unsure) = (0, 0, 0);
    let mut problems = vec![];
    for i in 0..env("FUZZ_ROUNDS", 400) {
        let mut r = Rng((shard + 100 * seed()) << 32 | i);
        let (name, base) = &bases[r.below(bases.len())];
        let f = Temp::new("fuzzsql");
        std::fs::copy(&base.0, &f.0).unwrap();
        let c = Connection::open(&f.0).unwrap();
        c.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
        c.execute_batch("PRAGMA synchronous=OFF; PRAGMA writable_schema=ON").unwrap();
        let rows: Vec<(i64, String)> = c
            .prepare("SELECT rowid, sql FROM sqlite_schema WHERE sql IS NOT NULL")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let (id, sql) = &rows[r.below(rows.len())];
        let changed = if r.below(2) == 0 {
            let mut v: Vec<char> = sql.chars().collect();
            let at = r.below(v.len());
            let any = [
                '(', ')', ',', '\'', '"', 'x', '1', ' ', '-', '.', '[', ';', '%', '\u{e9}', '\0', '\u{b}', '+', '/',
                '*', 'e',
            ];
            match r.below(4) {
                0 => drop(v.remove(at)),
                1 => v.insert(at, any[r.below(any.len())]),
                2 => v[at] = any[r.below(any.len())],
                _ => v.truncate(at),
            }
            v.into_iter().collect::<String>()
        } else {
            let mut v: Vec<&str> = sql.split_inclusive([' ', ',', '(', ')']).collect();
            let (a, b) = (r.below(v.len()), r.below(v.len()));
            match r.below(3) {
                0 => drop(v.remove(a)),
                1 => v.insert(a, v[b]),
                _ => v.swap(a, b),
            }
            v.concat()
        };
        c.execute("UPDATE sqlite_schema SET sql = ? WHERE rowid = ?", rusqlite::params![changed, id]).unwrap();
        drop(c);
        let theirs = sqlite_verdict(&f.0);
        let o = check_file(&f.0).unwrap();
        let alarm = o.error_count > 0 || o.incomplete;
        match &theirs {
            Ok(v) if v.is_empty() => {
                accepted += 1;
                unsure += u32::from(o.incomplete);
                if !alarm && let Err(e) = trouble(&f.0) {
                    problems.push(format!("SOUND, BUT {shard}/{i} ({name}): {e}\n    {changed:?}"));
                }
                if o.error_count > 0 && !broken_later(&f.0, &o.errors) {
                    problems.push(format!("FALSE ALARM {shard}/{i} ({name}): {:?}\n    {changed:?}", &o.errors[..1]));
                }
            }
            _ => {
                rejected += 1;
                if !alarm {
                    problems
                        .push(format!("SILENT {shard}/{i} ({name}): {theirs:?} notes={:?}\n    {changed:?}", o.notes));
                }
            }
        }
    }
    println!("sql {shard}: {rejected} rejected by SQLite, {accepted} accepted, {unsure} of those not understood");
    let n = problems.len();
    problems.truncate(25);
    assert!(n == 0, "{n} problems\n{}", problems.join("\n"));
}

/// A damaged log: SQLite ignores everything after the last intact commit, and so must we.
#[test]
fn fuzz_wal() {
    let t = build("walbase", schemas()[5].1, 77, 300);
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA synchronous=OFF").unwrap();
    for i in 0..25 {
        fill(&c, 500 + i, 12, false);
    }
    let wal = |t: &Temp| {
        let mut p = t.0.clone().into_os_string();
        p.push("-wal");
        p
    };
    let (db, log) = (std::fs::read(&t.0).unwrap(), std::fs::read(wal(&t)).unwrap());
    let mut counts = std::collections::BTreeSet::new();
    for i in 0..env("FUZZ_ROUNDS", 400) {
        let mut r = Rng(i + 1_000_000 * seed());
        let mut l = log.clone();
        match r.below(5) {
            0 => l.truncate(r.below(log.len())),
            1 => l[r.below(32)] ^= 1 << r.below(8),
            _ => {
                let at = r.below(l.len());
                l[at] ^= 1 << r.below(8);
            }
        }
        let f = Temp::new("fuzzwal");
        std::fs::write(&f.0, &db).unwrap();
        std::fs::write(wal(&f), &l).unwrap();
        let ours = check_file(&f.0);
        let theirs = sqlite_verdict(&f.0);
        let Ok(ours) = ours else {
            assert_ne!(theirs, Ok(vec![]), "round {i}: {:?}", ours.err());
            continue;
        };
        assert_eq!(theirs, Ok(vec![]), "round {i}");
        assert!(ours.errors.is_empty(), "round {i}: {:?}", ours.errors);
        let rows: i64 = Connection::open(&f.0).unwrap().query_row("SELECT count(*) FROM t", [], |r| r.get(0)).unwrap();
        assert_eq!(ours.stats.rows, rows as u64, "round {i}");
        counts.insert(rows);
    }
    assert!(counts.len() > 5);
}

/// Nonsense in the file header or a truncated file must not cause a panic or a clean verdict.
#[test]
fn fuzz_header() {
    let t = build("header", schemas()[3].1, 78, 300);
    let base = std::fs::read(&t.0).unwrap();
    let mut missed = vec![];
    for i in 0..env("FUZZ_ROUNDS", 400) {
        let mut r = Rng(i + 2_000_000 * seed());
        let mut b = base.clone();
        if r.below(4) == 0 {
            b.truncate(1 + r.below(base.len() - 1));
        } else {
            b[r.below(100)] = r.bits() as u8;
        }
        let f = Temp::new("fuzzheader");
        std::fs::write(&f.0, &b).unwrap();
        let ours = check_file(&f.0);
        let theirs = sqlite_verdict(&f.0);
        if theirs != Ok(vec![]) && ours.is_ok_and(|o| o.error_count == 0 && !o.incomplete) {
            let at: Vec<_> = (0..100).filter(|&k| b.get(k) != base.get(k)).map(|k| (k, b.get(k))).collect();
            missed.push(format!("round {i}: missed {theirs:?} {at:?}"));
        }
    }
    assert!(missed.is_empty(), "{missed:#?}");
}

macro_rules! shards { ($($f:ident $n:literal)*) => { $(#[test] fn $f() { fuzz($n, env("FUZZ_ROUNDS", 400)) })* } }
shards! { fuzz_a 1 fuzz_b 2 fuzz_c 3 fuzz_d 4 }

#[test]
fn fuzz_sql_a() {
    fuzz_sql(1);
}

#[test]
fn fuzz_sql_b() {
    fuzz_sql(2);
}
