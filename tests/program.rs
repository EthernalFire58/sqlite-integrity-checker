//! The command line: exit status and output.
mod common;
use common::*;
use rusqlite::Connection;
use std::process::Command;

/// Runs the program; returns the status, standard output and standard error.
fn run(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_sqlite-parcheck")).args(args).output().unwrap();
    let text = |b| String::from_utf8(b).unwrap();
    (o.status.code().unwrap(), text(o.stdout), text(o.stderr))
}

fn database(name: &str, sql: &str) -> Temp {
    let t = Temp::new(name);
    Connection::open(&t.0).unwrap().execute_batch(sql).unwrap();
    t
}

const TABLE: &str = "CREATE TABLE t(a, b); CREATE INDEX i ON t(b);
    WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 500) INSERT INTO t SELECT x, x FROM n;";

fn missing_rows(name: &str) -> Temp {
    database(
        name,
        &format!(
            "{TABLE} PRAGMA writable_schema = ON; CREATE TEMP TABLE k AS SELECT * FROM sqlite_schema WHERE name = 'i';
             DELETE FROM sqlite_schema WHERE name = 'i'; PRAGMA schema_version = 100;
             DELETE FROM t WHERE a <= 5;
             INSERT INTO sqlite_schema SELECT * FROM k; PRAGMA schema_version = 200;"
        ),
    )
}

#[test]
fn verdicts() {
    let good = database("good", TABLE);
    let bad = missing_rows("bad");
    let part = database(
        "part",
        "PRAGMA writable_schema = ON; INSERT INTO sqlite_schema VALUES
         ('table', 'f', 'f', 0, 'CREATE VIRTUAL TABLE f USING mine(x)');",
    );
    let [g, b, p] = [&good, &bad, &part].map(|t| t.0.to_str().unwrap());

    let (code, out, err) = run(&[g]);
    assert!(code == 0 && err.is_empty(), "{out}{err}");
    assert!(out.starts_with(&format!("{g}: ok (1 tables, 1 indexes, 500 rows, ")), "{out}");
    assert_eq!(run(&["-q", g]), (0, String::new(), String::new()));
    assert_eq!(run(&["--quiet", "--threads", "1", "--", g]).0, 0);

    let (code, out, _) = run(&[b]);
    assert_eq!(code, 1);
    assert!(out.contains(&format!("{b}: wrong # of entries in index i: 500 instead of 495\n")), "{out}");
    assert!(out.contains(": entry (3, 3) in index i matches no row\n"), "{out}");
    assert!(out.ends_with(&format!("{b}: CORRUPT, 6 errors\n")), "{out}");
    let (code, out, _) = run(&["-m2", "-q", b]);
    assert!(code == 1 && out.lines().count() == 4 && out.contains(": ... and 4 more errors\n"), "{out}");
    let (_, out, _) = run(&["--max-errors", "6", b]);
    assert!(out.lines().count() == 7 && !out.contains("more errors"), "{out}");

    let (code, out, _) = run(&["-q", p]);
    assert!(code == 2 && out.contains("note: f: this virtual table was not checked"), "{out}");
    assert!(out.contains(": INCOMPLETE, "), "{out}");
    assert_eq!(run(&["-a", p]).0, 0);
    assert_eq!(run(&["--accept-notes", b]).0, 1);

    // The last page is cut short, but nothing uses it.
    let cut =
        database("cut", &format!("{TABLE} CREATE TABLE u(x); INSERT INTO u VALUES (zeroblob(9999)); DROP TABLE u;"));
    let len = std::fs::metadata(&cut.0).unwrap().len();
    std::fs::File::options().write(true).open(&cut.0).unwrap().set_len(len - 100).unwrap();
    let c = cut.0.to_str().unwrap();
    assert_eq!(run(&["-q", c]), (0, String::new(), String::new()));
    // Here, what is missing could be anything.
    let cut = database("cut", &format!("{TABLE} CREATE TABLE u(x); INSERT INTO u VALUES (zeroblob(200));"));
    let len = std::fs::metadata(&cut.0).unwrap().len();
    std::fs::File::options().write(true).open(&cut.0).unwrap().set_len(len - 100).unwrap();
    let c = cut.0.to_str().unwrap();
    let (code, out, _) = run(&[c]);
    assert!(code == 2 && out.contains(": note: the file ends before the end of page "), "{out}");
    let (code, out, _) = run(&["-a", "-q", c]);
    assert!(code == 2 && out.contains(": note: the file ends before the end of page "), "{out}");

    // The worst of several files counts, in any order.
    assert_eq!([run(&[g, b, g]).0, run(&[b, p]).0, run(&[p, b]).0], [1, 2, 2]);
    let (code, out, err) = run(&["/no/such/file.db", g]);
    assert!(code == 2 && err.starts_with("/no/such/file.db: cannot check: ") && out.contains(": ok"), "{out}{err}");
}

/// `--accept-notes` is for what cannot be checked here, not for what may be damaged.
#[test]
fn accepted_notes() {
    let base = "PRAGMA writable_schema = ON; CREATE TABLE t(a); CREATE INDEX i ON t(a); CREATE VIEW v AS SELECT 1;
        CREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT 1; END; INSERT INTO t VALUES (1);";
    let module = "INSERT INTO sqlite_schema VALUES ('table', 'f', 'f', 0, 'CREATE VIRTUAL TABLE f USING mine(x)');";
    let change = |name: &str, sql: &str| {
        let sql = sql.replace('\'', "''");
        format!("{base} {module} UPDATE sqlite_schema SET sql = '{sql}' WHERE name = '{name}';")
    };
    for (what, sql) in [
        ("virtual table", format!("{base} {module}")),
        ("function", change("t", "CREATE TABLE t(a CHECK (mine(a)))")),
        ("collation", change("i", "CREATE INDEX i ON t(a COLLATE mine)")),
        ("value", change("t", "CREATE TABLE t(a CHECK (exp(a) <> 3))")),
    ] {
        let t = database("accepted", &sql);
        let f = t.0.to_str().unwrap();
        assert_eq!(run(&[f]).0, 2, "{what}");
        let (code, out, _) = run(&["-a", f]);
        assert!(code == 0 && out.contains("note: ") && out.contains("list what could not be checked"), "{what}: {out}");
        assert_eq!(run(&["-a", "-q", f]), (0, String::new(), String::new()), "{what}");
    }
    for (what, sql) in [
        ("table", change("t", "CREATE TABLE t(a, b(((")),
        ("no table", change("t", "")),
        ("index", change("i", "CREATE INDEX i ON t(a")),
        ("view", change("v", "CREATE VIEW v AS SELECT")),
        ("trigger", change("r", "CREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT 1;")),
        ("row value", change("t", "CREATE TABLE t(a CHECK ((1, 2)))")),
        ("virtual table", change("f", "CREATE VIRTUAL TABLE f USING m($a(b)")),
    ] {
        let t = database("refused", &sql);
        assert!(!sqlite_verdict(&t.0).is_ok_and(|e| e.is_empty()), "{what}");
        let f = t.0.to_str().unwrap();
        for args in [&["-a", f][..], &["-a", "-q", f]] {
            let (code, out, _) = run(args);
            assert!(
                code > 0 && (out.contains("CORRUPT") || out.contains("which --accept-notes does not")),
                "{what}: {out}"
            );
        }
    }
}

/// SQLite 3.31 computes what is constant beforehand, and stops with an error at all of these that it knows, though no row
/// needs the value. Newer versions do not, so only the note is looked at here.
#[test]
fn constants_that_fail() {
    for constant in
        ["json_extract('{', '$.a')", "'[' -> 0", "abs(-9223372036854775807 - 1)", "'a' LIKE 'b' ESCAPE 'cd'"]
    {
        for place in ["CHECK (a = 1 OR X)", "CHECK (CASE WHEN a = 1 THEN 1 ELSE X END)", "CHECK (coalesce(a, X))"] {
            let sql = format!("CREATE TABLE t(a {})", place.replace('X', constant)).replace('\'', "''");
            let t = database(
                "constant",
                &format!(
                    "CREATE TABLE t(a); INSERT INTO t VALUES (1), (1); PRAGMA writable_schema = ON;
                    UPDATE sqlite_schema SET sql = '{sql}';"
                ),
            );
            let (code, out, _) = run(&[t.0.to_str().unwrap()]);
            assert!(code == 2 && out.contains("t: SQLite could stop with an error"), "{sql}: {out}");
        }
    }
}

/// Another program writes all the time. With the lock, the result is reliable each time.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn busy_databases() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
    for mode in ["DELETE", "WAL"] {
        let t = database("busy", &format!("PRAGMA journal_mode = {mode}; {TABLE}"));
        let f = t.0.to_str().unwrap();
        let (stop, written) = (AtomicBool::new(false), AtomicU32::new(0));
        std::thread::scope(|s| {
            s.spawn(|| {
                let c = Connection::open(&t.0).unwrap();
                c.busy_timeout(std::time::Duration::from_secs(60)).unwrap();
                c.execute_batch("PRAGMA synchronous = OFF; PRAGMA wal_autocheckpoint = 20").unwrap();
                for i in 0.. {
                    c.execute_batch(&format!(
                        "BEGIN IMMEDIATE; DELETE FROM t WHERE a % 7 = {i} % 7;
                         INSERT INTO t SELECT a + {i}, 'text' || b FROM t LIMIT 300; COMMIT"
                    ))
                    .unwrap();
                    written.fetch_add(1, Relaxed);
                    if stop.load(Relaxed) {
                        break;
                    }
                }
            });
            let start = written.load(Relaxed);
            for n in 0..40 {
                let (code, out, err) = run(&["--lock", f]);
                if code != 0 || !out.contains(": ok (1 tables, 1 indexes, ") {
                    stop.store(true, Relaxed);
                    panic!("{mode}, {n}: {code} {out}{err}");
                }
            }
            stop.store(true, Relaxed);
            let n = written.load(Relaxed) - start;
            println!("{mode}: {n} transactions meanwhile");
            assert!(n > 40, "{n}");
        });
        assert_eq!(sqlite_verdict(&t.0), Ok(vec![]));
    }
}

#[test]
fn options() {
    let (code, out, _) = run(&["--help"]);
    assert!(
        code == 0 && out.contains("Usage: sqlite-parcheck") && out.contains("--accept-notes") && out.contains("--lock")
    );
    assert_eq!(run(&["-h"]).1, out);
    assert_eq!(run(&["-V"]), (0, format!("sqlite-parcheck {}\n", env!("CARGO_PKG_VERSION")), String::new()));
    assert_eq!(run(&["--version"]).0, 0);
    for (args, why) in [
        (&[][..], "no file given"),
        (&["-x", "f"], "unknown option -x"),
        (&["-j"], "-j needs a number"),
        (&["-jx", "f"], "needs a number"),
        (&["-m", "many", "f"], "-m needs a number"),
        (&["-"], "-: cannot check"),
    ] {
        let (code, _, err) = run(args);
        assert!(code == 2 && err.contains(why), "{args:?}: {err}");
    }
    // After "--", everything is a file.
    let names = [
        "-h",
        "--help",
        "-V",
        "--version",
        "-a",
        "-q",
        "-j",
        "--threads",
        "-m",
        "-l",
        "--lock",
        "-j2",
        "-m2",
        "-x",
        "--",
    ];
    let (code, out, err) = run(&[&["--"][..], &names].concat());
    assert!(code == 2 && out.is_empty(), "{out}");
    let files: Vec<_> = err.lines().map(|l| l.split_once(": cannot check: ").unwrap().0).collect();
    assert_eq!(files, names);
}

/// Definitions that go as deep as SQLite allows, and deeper: no crash, and the same verdict.
#[test]
fn depth() {
    let plus = |levels, n| (0..levels).fold("a".to_string(), |e, _| format!("({e}{})", " + 1".repeat(n)));
    let around = |open: &str, n, close: &str| format!("{}a{}", open.repeat(n), close.repeat(n));
    let mut seen = [0; 3];
    for e in [
        plus(1, 998),
        plus(1, 999),
        plus(1, 1000),
        plus(3, 900),
        plus(200, 4),
        plus(200, 900),
        around("(", 200, ")"),
        around("(", 5000, ")"),
        around("abs(", 200, ")"),
        around("abs(", 1000, ")"),
        around("NOT ", 200, ""),
        around("NOT ", 201, ""),
        around("", 999, " COLLATE nocase"),
        around("", 998, " IS NULL"),
        around("", 999, " IS NULL"),
        around("CASE a WHEN 1 THEN ", 200, " END"),
        around("a IN (1, ", 200, ")"),
        around("max(1, ", 200, ")"),
        around("(SELECT ", 100_000, ")"),
    ] {
        for sql in [format!("CREATE TABLE t(a CHECK ({e}))"), format!("CREATE TABLE t(a, b AS ({e}) NOT NULL)")] {
            let t = Temp::new("depth");
            let c = Connection::open(&t.0).unwrap();
            c.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA writable_schema = ON;").unwrap();
            c.execute("UPDATE sqlite_schema SET sql = ?", [&sql]).unwrap();
            drop(c);
            let (code, out, err) = run(&[t.0.to_str().unwrap()]);
            assert!(err.is_empty(), "{err}");
            let theirs = sqlite_verdict(&t.0).is_ok_and(|e| e.is_empty());
            // What is too deep is never called good, and what is not too deep has the same verdict.
            assert!(if theirs { code != 1 } else { code != 0 }, "{}...: {code} {out}", &sql[..60]);
            seen[code as usize] += 1;
        }
    }
    assert!(seen.iter().all(|&n| n > 1), "{seen:?}");
}

/// Whoever reads the output may stop at any time.
#[cfg(unix)]
#[test]
fn closed_output() {
    use std::process::Stdio;
    let bad = missing_rows("closed");
    let good = database("closed-good", TABLE);
    let [b, g] = [&bad, &good].map(|t| t.0.to_str().unwrap());
    for (files, status) in [([b, g], 1), ([g, g], 0)] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sqlite-parcheck"))
            .args(files)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        drop(child.stdout.take());
        let o = child.wait_with_output().unwrap();
        assert_eq!((o.status.code(), o.stderr.len()), (Some(status), 0), "{o:?}");
    }
    if let Ok(full) = std::fs::File::options().write(true).open("/dev/full") {
        let o = Command::new(env!("CARGO_BIN_EXE_sqlite-parcheck")).arg(g).stdout(full).output().unwrap();
        assert!(o.status.code() == Some(2) && String::from_utf8_lossy(&o.stderr).contains("cannot write"), "{o:?}");
    }
}

/// Names from the file cannot pretend to be output of this program.
#[test]
fn names_with_control_characters() {
    let t = database(
        "names",
        "CREATE TABLE \"x\n/data/other.db: ok \x1b[31m\"(a CHECK (a > 1)); PRAGMA ignore_check_constraints = 1;
         INSERT INTO \"x\n/data/other.db: ok \x1b[31m\" VALUES (0)",
    );
    let (code, out, _) = run(&[t.0.to_str().unwrap()]);
    assert_eq!((code, out.lines().count()), (1, 2), "{out}");
    assert!(out.contains("x\\n/data/other.db: ok \\u{1b}[31m") && !out.contains('\x1b'), "{out}");
}

/// No more than 10,000 errors are kept.
#[test]
fn many_errors() {
    let t = database(
        "many",
        "PRAGMA ignore_check_constraints = 1; CREATE TABLE t(a CHECK (a > 0));
         WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 12345) INSERT INTO t SELECT -x FROM n;",
    );
    for (limit, shown) in [("0", 0), ("1", 1), ("9999", 9999), ("10000", 10_000), ("20000", 10_000)] {
        let (code, out, _) = run(&["-m", limit, t.0.to_str().unwrap()]);
        let more = format!("... and {} more errors", 12_345 - shown);
        assert!(
            code == 1 && out.contains(&more) && out.lines().count() == shown + 2,
            "{limit}: {}",
            out.lines().count()
        );
    }
}

/// Any number of threads gives the same verdict.
#[test]
fn threads() {
    let (bad, good) = (missing_rows("threads"), database("threads-good", TABLE));
    let [b, g] = [&bad, &good].map(|t| t.0.to_str().unwrap());
    let one = run(&["-j1", b]);
    for n in ["0", "2", "7", "64", "1000", "99999999"] {
        let o = Command::new(env!("CARGO_BIN_EXE_sqlite-parcheck")).args(["-j", n, b]).output().unwrap();
        let [out, err] = [o.stdout, o.stderr].map(|b| String::from_utf8(b).unwrap());
        // Rust aborts if the last bit of memory is missing when a thread begins, which happens where it is limited.
        let Some(code) = o.status.code() else {
            assert!(
                n.len() > 3 && out.is_empty() && err.contains("failed to allocate an alternative stack"),
                "{n}: {err}"
            );
            continue;
        };
        let result = (code, out, err);
        // Where there is no memory for so many, it must say so.
        if n.len() > 3 && result.2.contains("cannot start") {
            assert_eq!((result.0, result.1.as_str()), (2, ""));
            continue;
        }
        assert_eq!(result, one);
        assert_eq!(run(&["-q", "-j", n, g]), (0, String::new(), String::new()));
    }
}

/// Where memory is limited, it starts fewer threads, unless their number was given.
#[cfg(target_os = "linux")]
#[test]
fn limited_memory() {
    let (bad, good) = (missing_rows("limit"), database("limit-good", TABLE));
    let cores = std::thread::available_parallelism().unwrap().get();
    let default = cores.max((4 * cores).min(64)).to_string();
    let limited = |megabytes: usize, args: &[&str]| {
        let mut c = std::process::Command::new("sh");
        c.args([
            "-c",
            "ulimit -v $0; exec \"$@\"",
            &(megabytes << 10).to_string(),
            env!("CARGO_BIN_EXE_sqlite-parcheck"),
        ]);
        let o = c.args(args).output().unwrap();
        (o.status.code(), String::from_utf8(o.stdout).unwrap(), String::from_utf8(o.stderr).unwrap())
    };
    let [b, g] = [&bad, &good].map(|t| t.0.to_str().unwrap());
    let (mut refused, mut fewer) = (0, 0);
    for megabytes in (20..=8 * default.parse::<usize>().unwrap() + 40).step_by(8) {
        // Never a wrong verdict, whatever happens.
        let (code, ..) = limited(megabytes, &["-q", b]);
        assert!(![Some(0)].contains(&code), "{megabytes} MB: {code:?}");
        let (code, ..) = limited(megabytes, &["-q", g]);
        assert!(![Some(1)].contains(&code), "{megabytes} MB: {code:?}");
        let (given, out, err) = limited(megabytes, &["-j", &default, g]);
        if err.contains("cannot start") {
            assert!([Some(2), None].contains(&given) && out.is_empty(), "{given:?} {out}");
            refused += 1;
            fewer += usize::from(code == Some(0));
        }
    }
    println!("{refused} times refused, {fewer} times with fewer threads");
    // Now and then, the last bit of memory is missing when a thread begins, and it aborts.
    assert!(refused > 5 && fewer > refused / 2, "{refused} {fewer}");
}

/// Columns that double a text again and again: no small file may take all memory.
#[cfg(target_os = "linux")]
#[test]
fn doubled_texts() {
    let doubled = |times: usize, length: usize| {
        let columns: Vec<_> = (0..times)
            .map(|i| format!("g{i} AS ({0} || {0})", if i == 0 { "a".into() } else { format!("g{}", i - 1) }))
            .collect();
        // The last one has 2^times times the length.
        let sql = format!("CREATE TABLE t(a, {}, CHECK (length(g{}) = 7))", columns.join(", "), times - 1);
        database(
            "doubled",
            &format!(
                "CREATE TABLE t(a); INSERT INTO t VALUES (printf('%.*c', {length}, 'x'));
                 PRAGMA writable_schema = 1; UPDATE sqlite_schema SET sql = '{sql}';"
            ),
        )
    };
    // As long as the text is short, the verdict is that of SQLite.
    for length in [3, 100] {
        let t = doubled(10, length);
        assert_eq!(sqlite_verdict(&t.0).unwrap(), ["CHECK constraint failed in t"]);
        let (code, out, _) = run(&[t.0.to_str().unwrap()]);
        assert!(code == 1 && out.contains("CHECK constraint"), "{out}");
    }
    let t = doubled(11, 1_500_000);
    // SQLite is not asked here: it takes gigabytes before it finds that the text is too big.
    let o = Command::new("sh")
        .args(["-c", "ulimit -v 2000000; exec \"$@\"", "sh", env!("CARGO_BIN_EXE_sqlite-parcheck"), "-j2"])
        .arg(&t.0)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(o.status.code() == Some(2) && out.contains("some CHECK constraints were not verified"), "{o:?}");
}

/// The same goes for names of files.
#[cfg(unix)]
#[test]
fn files_with_control_characters() {
    let good = database("newline", TABLE);
    let odd = format!("{}\nother.db: ok\x1b[31m", good.0.display());
    std::fs::copy(&good.0, &odd).unwrap();
    let (code, out, _) = run(&[&odd]);
    std::fs::remove_file(&odd).unwrap();
    assert!(code == 0 && out.lines().count() == 1 && !out.contains('\x1b') && out.contains("\\nother.db"), "{out}");
    let (code, _, err) = run(&[&odd]);
    assert!(code == 2 && err.lines().count() == 1, "{err}");
}

/// Whichever thread finds an error first, the output stays the same.
#[test]
fn stable_output() {
    let t = database(
        "stable",
        "PRAGMA ignore_check_constraints = 1; CREATE TABLE t(a CHECK (a > 0), b CHECK (b > 0));
         WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 15000) INSERT INTO t SELECT -x, -x FROM n;
         CREATE INDEX i ON t(a); CREATE INDEX j ON t(b);",
    );
    let f = t.0.to_str().unwrap();
    let first = run(&["-j1", "-m10000", f]);
    for n in 1..20 {
        assert_eq!(run(&[&format!("--threads={n}"), "--max-errors=10000", f]), first);
    }
}
