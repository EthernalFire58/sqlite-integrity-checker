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
    let t = format!("CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT); CREATE INDEX ia ON t(a); CREATE INDEX ip ON t(b) WHERE b > 10; {ROWS} INSERT INTO t SELECT i, 'v'||i, i FROM n;");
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
    let redefine = |from: &str, to: &str| format!("UPDATE sqlite_schema SET sql=replace(sql, '{from}', '{to}'); PRAGMA schema_version=1000;");
    logical("unique", &format!("{t} INSERT INTO t VALUES(9000, 'v5', 1);"), &redefine("CREATE INDEX ia", "CREATE UNIQUE INDEX ia"), "non-unique entry ('v5')");
    logical("null", &format!("{t} INSERT INTO t VALUES(9000, NULL, 1);"), &redefine("a TEXT", "a TEXT NOT NULL"), "NULL value in t.a (row 9000)");
    logical("check", &t, &redefine("b INT", "b INT CHECK(b<>42)"), "CHECK constraint failed in t (row 42)");
    logical("type", &t, &redefine("b INT", "b TEXT"), "NUMERIC value in t.b");
    logical("strict", &format!("{t} INSERT INTO t VALUES(9000, 'x', 'y');"), &redefine("b INT)", "b INT) STRICT"), "non-INT value in t.b (row 9000)");
    logical("collation", &format!("{t} INSERT INTO t VALUES(9000, 'V1', 1);"), &redefine("ON t(a)", "ON t(a COLLATE NOCASE)"), "out of order");
    logical("renamed", &t, &redefine("INDEX ia", "INDEX ib"), "ia: schema entry does not match");
    logical("leak", &t, "DELETE FROM sqlite_schema WHERE name='ia'; PRAGMA schema_version=1000;", "never used");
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
        let page = match (b[16], b[17]) {
            (0, 1) => 65536,
            (h, l) => usize::from(h) << 8 | usize::from(l),
        };
        for _ in 0..1 + r.below(3) {
            let p = r.below(b.len() / page) * page;
            // Page headers and cell pointers are the interesting part.
            let at = if r.below(2) == 0 { p + r.below(40) } else { p + r.below(page) };
            // The file header decides whether the file is a database at all; tested elsewhere.
            let at = if at < 28 { 100 + at } else { at };
            b[at] = match r.below(4) {
                0 => 0,
                1 => 0xff,
                2 => b[at] ^ 1 << r.below(8),
                _ => r.bits() as u8,
            };
        }
        if b == *base {
            continue;
        }
        let t = Temp::new("fuzz");
        std::fs::write(&t.0, &b).unwrap();
        let theirs = sqlite_verdict(&t.0);
        let ours = check_file(&t.0);
        let bad = ours.as_ref().map_or(true, |o| o.error_count > 0 || o.incomplete);
        if theirs != Ok(vec![]) {
            // A miss is acceptable only if the output says that very object was not verified.
            let known = theirs.as_ref().is_ok_and(|v| {
                v.iter().all(|e| {
                    let words: Vec<_> = e.split(' ').collect();
                    let object = if e.contains("imprecise") { words[1] } else { words[words.len() - 1] };
                    ours.as_ref().is_ok_and(|o| {
                        o.notes.iter().any(|n| n.starts_with(&format!("{object}:")))
                    })
                })
            });
            let known = known || theirs.as_ref().is_ok_and(|v| {
                let nul = |e: &str| e.strip_prefix("TEXT value in ").is_some_and(|c| ours.as_ref().is_ok_and(|o| o.notes.iter().any(|n| n.starts_with(&format!("{c}: text with NUL")))));
                v.iter().all(|e| nul(e) || (name == &"fts" && e.contains("fts5") | e.contains("FTS5")))
            });
            // Not covered, and documented as such: the SQL of views and triggers; custom collations.
            let known = known
                || theirs.as_ref().is_err_and(|e| {
                    let noted = |s: &str| ours.as_ref().is_ok_and(|o| o.notes.iter().any(|n| n.contains(s)));
                    e.contains("schema (vw)") || (e.contains("fts5") && noted("virtual table")) || e.contains("schema (tr)") || (e.contains("unknown function") && noted("condition not understood")) || (e.contains("no such collation") && noted("unknown collation"))
                });
            if !bad && !known {
                if let Ok(dir) = std::env::var("FUZZ_KEEP") {
                    std::fs::write(format!("{dir}/{name}-{shard}-{i}.db"), &b).unwrap();
                }
                missed.push(format!("shard {shard} round {i} ({name}): missed {theirs:?}"));
            }
            if !bad {
                println!("noted only: {name} {theirs:?} notes={:?}", ours.as_ref().unwrap().notes);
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
