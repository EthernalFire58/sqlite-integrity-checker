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
    joined(template, words, " ", ours);
}

fn joined(template: &str, words: &str, by: &str, ours: impl Fn(&str) -> bool + Sync) {
    let depth = std::env::var("GRAMMAR_DEPTH").map_or(3, |d| d.parse().unwrap());
    let words: Vec<&str> = words.split_whitespace().collect();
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
                    // Here SQLite sees only the first statement.
                    Ok(()) if !sql.contains("BEGIN") && sql.trim_end_matches(';').contains(';') => continue,
                    Ok(()) if sql.ends_with("; ;") => continue,
                    r => r,
                };
                accepted += usize::from(theirs.is_ok());
                let here = ours(&sql);
                // SQLite finds some errors only when it carries the statement out.
                if theirs.is_ok() && !here && c.execute_batch(&format!("BEGIN; {sql}")).is_err() {
                    let _ = c.execute_batch("ROLLBACK");
                    continue;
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

/// Numbers and other small tokens, by the character.
#[test]
fn characters() {
    for template in ["CREATE TABLE t(a x(...))", "CREATE TABLE t(a DEFAULT ...)", "CREATE TABLE t(a CHECK (a <> ...))"]
    {
        joined(template, "0 1 _ . e x + - ' a /", "", table);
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
