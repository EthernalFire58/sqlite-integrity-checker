//! All short sequences of words in several places of a definition: each must be accepted here if
//! SQLite accepts it, and refused if SQLite refuses it.

use crate::query;
use crate::schema::Table;
use crate::value::Encoding;
use rayon::prelude::*;
use rusqlite::Connection;

const BASE: &str = "CREATE TABLE u(a, b, c); CREATE VIEW v AS SELECT 1 AS a, 2 AS b;";

/// Fills the gap in the template with all sequences of up to `GRAMMAR_DEPTH` words.
fn compare(template: &str, words: &str, ours: impl Fn(&str) -> bool + Sync) {
    let depth = std::env::var("GRAMMAR_DEPTH").map_or(3, |d| d.parse().unwrap());
    fill(template, words.split_whitespace().collect(), " ", depth, ours);
}

/// The same with words that belong together, separated by `|`, and with a depth of its own.
fn phrases(template: &str, words: &str, depth: u32, ours: impl Fn(&str) -> bool + Sync) {
    fill(template, words.split('|').collect(), " ", depth, ours);
}

fn fill(template: &str, words: Vec<&str>, by: &str, depth: u32, ours: impl Fn(&str) -> bool + Sync) {
    let total: usize = (0..=depth).map(|n| words.len().pow(n)).sum();
    let results: Vec<_> = (0..total)
        .into_par_iter()
        .chunks(4096)
        .map(|chunk| {
            let c = Connection::open_in_memory().unwrap();
            c.execute_batch(BASE).unwrap();
            let (mut accepted, mut wrong) = (0, vec![]);
            for mut i in chunk {
                let (mut n, mut size) = (0, 1);
                while i >= size {
                    i -= size;
                    size *= words.len();
                    n += 1;
                }
                let gap: Vec<&str> = (0..n)
                    .map(|_| {
                        let w = words[i % words.len()];
                        i /= words.len();
                        w
                    })
                    .collect();
                let sql = template.replace("...", &gap.join(by));
                let theirs = match c.prepare(&sql).map(|_| ()) {
                    // What follows is left open. When SQLite reads a file, this is no error.
                    Err(e) if e.to_string().contains("no such collation sequence") => continue,
                    // Whether the table exists and suits the trigger is checked elsewhere.
                    Err(e) if e.to_string().contains("no such table") => Ok(()),
                    Err(e) if e.to_string().contains("cannot create INSTEAD OF trigger") => Ok(()),
                    // Here an unknown function makes the check incomplete, but is no error.
                    Err(e) if e.to_string().contains("no such function") => continue,
                    // SQLite ignores this name when it reads a file: tests/schema.rs has these cases.
                    Err(e) if sql.contains("ON u .") && e.to_string().contains("cannot reference") => continue,
                    // SQLite ignores whatever follows a semicolon, but never writes any of it.
                    Ok(()) if !sql.contains("BEGIN") && sql.find(';').is_some_and(|i| i + 1 < sql.len()) => continue,
                    r => r,
                };
                accepted += usize::from(theirs.is_ok());
                let here = ours(&sql);
                // SQLite finds some errors only when it carries the statement out.
                if theirs.is_ok() && !here {
                    let fails = c.execute_batch(&format!("BEGIN; {sql}")).is_err();
                    let _ = c.execute_batch("ROLLBACK");
                    if fails {
                        continue;
                    }
                }
                if theirs.is_ok() != here {
                    wrong.push(format!("{sql}: SQLite: {theirs:?}"));
                }
            }
            (accepted, wrong)
        })
        .collect();
    let accepted: usize = results.iter().map(|r| r.0).sum();
    let wrong: Vec<_> = results.into_iter().flat_map(|r| r.1).collect();
    println!("{template}: {total} definitions, {accepted} accepted by SQLite, {} differ", wrong.len());
    let some: Vec<_> = wrong.iter().step_by(1 + wrong.len() / 25).collect();
    assert!(wrong.is_empty(), "{} of {total} differ: {some:#?}", wrong.len());
    assert!(accepted > 0 && accepted < total);
}

fn table(sql: &str) -> bool {
    Table::parse(sql, Encoding::Utf8, true).is_some()
}

#[test]
fn columns() {
    compare(
        "CREATE TABLE t(a, b ..., c)",
        "x ( ) , 1 1_0 - 'q' \"b\" NOT NULL DEFAULT PRIMARY KEY UNIQUE CHECK COLLATE nocase REFERENCES AS STORED DESC \
         AUTOINCREMENT INTEGER ON CONFLICT IGNORE CONSTRAINT GENERATED ALWAYS",
        table,
    );
}

#[test]
fn end_of_table() {
    compare(
        "CREATE TABLE t(a INTEGER, b, ...",
        "a b ( ) , ; UNIQUE PRIMARY KEY FOREIGN REFERENCES CHECK CONSTRAINT x ON CONFLICT REPLACE COLLATE nocase DESC \
         WITHOUT ROWID STRICT AUTOINCREMENT 'b' 1 AS",
        table,
    );
    compare("CREATE TABLE t(a INTEGER PRIMARY KEY, b INT) ...", "WITHOUT ROWID STRICT , ; ( ) x AS 'STRICT' --", table);
}

#[test]
fn references() {
    compare(
        "CREATE TABLE t(a, b REFERENCES u ...)",
        "( ) , a x ON DELETE UPDATE INSERT SET NULL DEFAULT CASCADE RESTRICT NO ACTION MATCH FULL NOT DEFERRABLE INITIALLY \
         DEFERRED IMMEDIATE UNIQUE",
        table,
    );
}

fn view(sql: &str) -> bool {
    query::view(sql).is_some()
}

#[test]
fn joins() {
    phrases("CREATE VIEW w AS SELECT 1 FROM u ... v", "NATURAL|LEFT|RIGHT|FULL|INNER|CROSS|OUTER|JOIN|,", 5, view);
    phrases(
        "CREATE VIEW w AS SELECT 1 FROM u ...",
        "JOIN v|, v|ON 1|USING (a)|( v )|AS x|NATURAL|NOT INDEXED|WHERE 1",
        5,
        view,
    );
}

#[test]
fn windows() {
    let bounds = "UNBOUNDED PRECEDING|1 PRECEDING|CURRENT ROW|1 FOLLOWING|UNBOUNDED FOLLOWING";
    for unit in ["ROWS", "RANGE", "GROUPS"] {
        let template = format!("CREATE VIEW w AS SELECT sum(1) OVER (ORDER BY a {unit} ...) FROM u");
        phrases(&template, &format!("BETWEEN|AND|{bounds}"), 4, view);
    }
    phrases(
        "CREATE VIEW w AS SELECT sum(1) OVER (ORDER BY a ROWS CURRENT ROW ...) FROM u",
        "EXCLUDE|NO|OTHERS|CURRENT|ROW|GROUP|TIES",
        4,
        view,
    );
    phrases("CREATE VIEW w AS SELECT sum(1) OVER (...) FROM u", "x|PARTITION|BY|ORDER|a|,|ROWS|CURRENT ROW", 5, view);
    phrases("CREATE VIEW w AS SELECT count(*) ... FROM u", "FILTER|(|WHERE|1|)|OVER|w|'w'", 6, view);
    phrases("CREATE VIEW w AS SELECT a FROM u window ...", "x|AS|(|)|window|,|filter", 6, view);
    phrases(
        "CREATE VIEW w AS SELECT sum(1) OVER y FROM u WINDOW x AS (...)",
        "ORDER BY a|PARTITION BY a|ROWS CURRENT ROW|), y AS (|x|y|), z AS (|z",
        5,
        view,
    );
}

#[test]
fn queries_inside() {
    phrases("CREATE VIEW w AS SELECT 1 IN (...)", "SELECT|VALUES|WITH q AS|(|)|1|,|a|(SELECT 1)", 4, view);
    phrases("CREATE VIEW w AS SELECT ... FROM u", "DISTINCT|ALL|*|u.*|a|,|x|AS|rowid|ORDER", 4, view);
    phrases("CREATE VIEW w AS SELECT count(...) FROM u", "DISTINCT|*|a|,|ORDER|BY|ALL|DESC", 4, view);
}

/// Which clauses about conflicts agree with each other.
#[test]
fn conflicts() {
    phrases(
        "CREATE TABLE t(a UNIQUE ...)",
        "ON CONFLICT IGNORE|ON CONFLICT REPLACE|, UNIQUE(a)|, b UNIQUE|, UNIQUE(b)|, PRIMARY KEY(a)|, UNIQUE(a, b)",
        5,
        table,
    );
    phrases("CREATE TABLE t(a DEFAULT (...))", "1|'q'|\"b\"|b|true|+|-|(|)|abs|NULL|x'01'|current_date|,", 4, table);
}

/// Everything that is no word, and where it may stand.
#[test]
fn between_words() {
    let odd: Vec<&str> = vec!["/", "*", "-", "\n", "a", ";", " ", "\u{feff}", "\x0b", "\x0c", "'", "\u{a0}"];
    fill("CREATE TABLE t(a ... )", odd.clone(), "", 4, table);
    fill("CREATE TABLE t(a)...", odd, "", 4, table);
    let marks: Vec<&str> = vec!["#", "$", "@", ":", "?", "1", "a", "(", ")", " ", "0", "::"];
    fill("CREATE VIEW w AS SELECT 1...", marks.clone(), "", 4, view);
    fill("CREATE TABLE t(a CHECK (1 + ...))", marks, "", 4, table);
}

/// Numbers and other small tokens, by the character.
#[test]
fn characters() {
    for template in ["CREATE TABLE t(a x(...))", "CREATE TABLE t(a DEFAULT ...)", "CREATE TABLE t(a CHECK (a <> ...))"]
    {
        fill(template, "0 1 _ . e x + - ' a /".split(' ').collect(), "", 3, table);
    }
}

#[test]
fn indexes() {
    let t = Table::parse("CREATE TABLE u(a, b, c)", Encoding::Utf8, true).unwrap();
    compare(
        "CREATE INDEX i ON u(a, ...",
        "a b x ( ) , ; COLLATE nocase ASC DESC WHERE + 1 IS NOT NULL NULLS FIRST LAST 'b' \"b\" AND rowid lower = ON",
        |sql| t.index(sql, Encoding::Utf8, true).is_some(),
    );
    compare("CREATE ... ON u(a)", "UNIQUE INDEX IF NOT EXISTS i . 'j' \"k\" [l] TEMP ON 1 index", |sql| {
        t.index(sql, Encoding::Utf8, true).is_some()
    });
}

#[test]
fn views() {
    compare(
        "CREATE VIEW w AS SELECT a ...",
        "FROM u v a b , ( ) WHERE GROUP ORDER BY HAVING LIMIT OFFSET 1 AS JOIN LEFT NATURAL ON USING UNION ALL SELECT * .",
        |sql| query::view(sql).is_some(),
    );
    compare("CREATE VIEW w ...", "( ) , a b AS SELECT 1 VALUES WITH x IF ; 'q' RECURSIVE . MATERIALIZED", |sql| {
        query::view(sql).is_some()
    });
}

#[test]
fn triggers() {
    compare(
        "CREATE TRIGGER g ... ON u BEGIN SELECT 1; END",
        "BEFORE AFTER INSTEAD OF INSERT UPDATE DELETE a b , ( ) IF main .",
        |sql| query::trigger(sql).is_some(),
    );
    compare(
        "CREATE TRIGGER g UPDATE ON u ... BEGIN SELECT 1; END",
        "FOR EACH ROW WHEN new old . a 1 ( ) , NOT AFTER",
        |sql| query::trigger(sql).is_some(),
    );
    compare(
        "CREATE TRIGGER g AFTER UPDATE ON u BEGIN ... END",
        "SELECT 1 ; INSERT OR IGNORE INTO u VALUES ( ) UPDATE SET a = DELETE FROM WHERE new . RAISE , DEFAULT",
        |sql| query::trigger(sql).is_some(),
    );
}

/// Expressions and queries of great depth: SQLite refuses them at some point, and so must we, and
/// before the stack is full. The program has 8 MiB for each thread, and a library may have 2.
#[test]
fn depth() {
    // What is repeated on the left, the middle, what is repeated on the right.
    let shapes = [
        ("(", "1", ")"),
        ("- ", "1", ""),
        ("NOT ", "1", ""),
        ("", "1", " + 1"),
        ("", "1", " COLLATE nocase"),
        ("", "1", " IS NULL"),
        ("", "1", " NOT NULL"),
        ("", "1", " NOT LIKE 1"),
        ("", "1", " NOT IN (1)"),
        ("", "1", " NOT BETWEEN 1 AND 2"),
        ("", "1", " IS NOT DISTINCT FROM 1"),
        ("", "1", " ->> 1"),
        ("(", "1", " + 1)"),
        ("(1, ", "1", ")"),
        ("1 + (", "1", ")"),
        ("abs(", "1", ")"),
        ("max(1, ", "1", ")"),
        ("CAST(", "1", " AS INT)"),
        ("CASE ", "1", " WHEN 1 THEN 1 END"),
        ("CASE WHEN 1 THEN ", "1", " END"),
        ("CASE WHEN 1 THEN 1 ELSE ", "1", " END"),
        ("1 IN (", "1", ")"),
        ("1 BETWEEN ", "1", " AND 1"),
        ("1 BETWEEN 1 AND (", "1", ")"),
        ("1 LIKE 1 ESCAPE (", "1", ")"),
        ("(SELECT ", "1", ")"),
        ("EXISTS (SELECT ", "1", ")"),
        ("1 IN (SELECT ", "1", ")"),
        ("(SELECT 1 WHERE ", "1", ")"),
        ("(SELECT 1 ORDER BY ", "1", ")"),
        ("(SELECT 1 LIMIT ", "1", ")"),
        ("(SELECT * FROM ", "u", ")"),
        ("(SELECT 1 FROM u JOIN u ON ", "1", ")"),
        ("(WITH x AS ", "(SELECT 1)", " SELECT 1)"),
        ("(VALUES (1, ", "1", "))"),
        ("(SELECT sum(1) OVER (ORDER BY ", "1", "))"),
        ("(SELECT sum(1) FILTER (WHERE ", "1", "))"),
        ("(SELECT sum(1) OVER (ORDER BY 1 ROWS ", "1", " PRECEDING))"),
    ];
    let deep: Vec<(String, usize)> = shapes
        .iter()
        .flat_map(|(a, b, c)| {
            let sizes = [
                1, 2, 10, 90, 124, 125, 126, 249, 250, 251, 332, 333, 334, 498, 499, 500, 501, 997, 998, 999, 1000,
                1001, 3000,
            ];
            sizes.map(|n| (format!("{}{b}{}", a.repeat(n), c.repeat(n)), n))
        })
        // Chains inside of parentheses: neither is long, but both together are.
        .chain(
            [(1, 999), (1, 1000), (2, 499), (2, 500), (3, 900), (200, 4), (200, 5), (200, 900)]
                .map(|(levels, n)| ((0..levels).fold("1".to_string(), |e, _| format!("({e}{})", "+1".repeat(n))), 1)),
        )
        .chain(
            [(1, 998), (1, 999), (1, 1000), (100, 900)].map(|(levels, n)| {
                ((0..levels).fold("1".to_string(), |e, _| format!("abs({e}{})", "+1".repeat(n))), 1)
            }),
        )
        .collect();
    let results: Vec<_> = deep
        .par_iter()
        .map(|(e, n)| {
            let c = Connection::open_in_memory().unwrap();
            c.execute_batch(BASE).unwrap();
            let sql = format!("CREATE VIEW w AS SELECT {e}");
            let theirs = c.prepare(&sql).map(|_| ()).map_err(|e| e.to_string());
            let run = || {
                // With room for debug builds.
                let size = if cfg!(debug_assertions) { 32 } else { 2 } << 20;
                std::thread::scope(|s| {
                    let ours = || (view(&sql), table(&format!("CREATE TABLE t(a CHECK ({e}))")));
                    std::thread::Builder::new().stack_size(size).spawn_scoped(s, ours).unwrap().join().unwrap()
                })
            };
            let (view, table) = run();
            let short: String = e.chars().take(60).collect();
            assert!(theirs.is_ok() || !view && !table, "{short}, {n} times: {theirs:?}");
            assert!(theirs.is_err() || view || *n > 80, "{short}, {n} times: refused only here");
            (view, theirs.is_ok())
        })
        .collect();
    let count = |x| results.iter().filter(|r| **r == x).count();
    println!(
        "{} both accept, {} both refuse, {} only SQLite",
        count((true, true)),
        count((false, false)),
        count((false, true))
    );
}
