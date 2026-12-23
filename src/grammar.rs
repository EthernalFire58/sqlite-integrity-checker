//! All short sequences of words in several places of a definition: each must be accepted here if
//! SQLite accepts it, and refused if SQLite refuses it.

use crate::query;
use crate::schema::{Table, virtual_table};
use crate::value::Encoding;
use rayon::prelude::*;
use rusqlite::Connection;

const BASE: &str = "CREATE TABLE u(a, b, c); CREATE VIEW v AS SELECT 1 AS a, 2 AS b;";

/// Tests of the tests run this thousands of times, and make it shorter.
fn limited(depth: u32) -> u32 {
    std::env::var("GRAMMAR_LIMIT").map_or(depth, |d| depth.min(d.parse().unwrap()))
}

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
    let depth = limited(depth);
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
                let here = ours(&sql);
                let mut theirs = c.prepare(&sql).map(|_| ()).map_err(|e| e.to_string());
                if here && theirs.is_err() {
                    // Some things are refused only when they are created, not when they are read.
                    theirs = read(&sql);
                }
                accepted += usize::from(theirs.is_ok());
                if theirs.is_ok() != here && (here || !never_written(&c, &sql)) {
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
    assert!((accepted > 0 && accepted < total) || limited(4) < 4);
}

/// The type, name and table that belong into the schema with a definition that we accept.
fn names(sql: &str) -> Option<(&'static str, String, String)> {
    if let Some(n) = query::view(sql) {
        return Some(("view", n.clone(), n));
    }
    if let Some(t) = query::trigger(sql) {
        return Some(("trigger", t.name, t.table));
    }
    if let Some(t) = Table::parse(sql, Encoding::Utf8, true) {
        return Some(("table", t.name.clone(), t.name));
    }
    let i = Table::parse("CREATE TABLE u(a, b, c)", Encoding::Utf8, true)?.index(sql, Encoding::Utf8, true)?;
    Some(("index", i.name, i.table))
}

/// Lets SQLite read a definition that we accept, as if it were in a file.
fn read(sql: &str) -> Result<(), String> {
    let (kind, name, table) = names(sql).ok_or("not accepted here")?;
    let run = || {
        let c = Connection::open_in_memory()?;
        c.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false)?;
        // The new object takes the place of one of these, as its root must exist.
        c.execute_batch(&format!("{BASE} CREATE TABLE x1(a); CREATE INDEX x2 ON u(a); PRAGMA writable_schema = ON;"))?;
        c.execute(
            "INSERT INTO sqlite_schema SELECT ?1, ?2, ?3, coalesce((SELECT rootpage FROM sqlite_schema WHERE name = ?4), 0), ?5",
            [kind, &name, &table, if kind == "table" { "x1" } else if kind == "index" { "x2" } else { "" }, sql],
        )?;
        c.execute("DELETE FROM sqlite_schema WHERE name IN ('x1', 'x2')", [])?;
        c.execute_batch("PRAGMA writable_schema = OFF; PRAGMA schema_version = 99;")?;
        c.query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
    };
    run().map_err(|e: rusqlite::Error| e.to_string())
}

/// Whether SQLite reads this but would not have written it, or cannot check such a database itself,
/// so that we may call it unknown.
fn never_written(c: &Connection, sql: &str) -> bool {
    let fails = c.execute_batch(&format!("BEGIN; {sql}")).is_err() || c.prepare("PRAGMA integrity_check").is_err();
    let _ = c.execute_batch("ROLLBACK");
    // Whatever follows a semicolon is ignored, and not stored either.
    fails || !sql.contains("BEGIN") && sql.find(';').is_some_and(|i| i + 1 < sql.len())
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
    let words = "a|1|MATCH|REGEXP|GLOB|LIKE|ESCAPE|NOT|match(a, 1)|match(";
    phrases("CREATE TABLE t(a CHECK (...))", words, 4, table);
    phrases("CREATE INDEX i ON u(a) WHERE ...", words, 4, index);
    phrases("CREATE INDEX i ON u(...)", words, 4, index);
    phrases("CREATE TABLE t(a, b AS (...))", words, 4, table);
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

/// Every word that means something to SQLite, wherever a name or something else may stand.
#[test]
fn every_keyword() {
    const WORDS: &str = "ABORT ACTION ADD AFTER ALL ALTER ALWAYS ANALYZE AND AS ASC ATTACH AUTOINCREMENT BEFORE \
         BEGIN BETWEEN BY CASCADE CASE CAST CHECK COLLATE COLUMN COMMIT CONFLICT CONSTRAINT CREATE \
         CROSS CURRENT CURRENT_DATE CURRENT_TIME CURRENT_TIMESTAMP DATABASE DEFAULT DEFERRABLE \
         DEFERRED DELETE DESC DETACH DISTINCT DO DROP EACH ELSE END ESCAPE EXCEPT EXCLUDE EXCLUSIVE \
         EXISTS EXPLAIN FAIL FILTER FIRST FOLLOWING FOR FOREIGN FROM FULL GENERATED GLOB GROUP \
         GROUPS HAVING IF IGNORE IMMEDIATE IN INDEX INDEXED INITIALLY INNER INSERT INSTEAD \
         INTERSECT INTO IS ISNULL JOIN KEY LAST LEFT LIKE LIMIT MATCH MATERIALIZED NATURAL NO NOT \
         NOTHING NOTNULL NULL NULLS OF OFFSET ON OR ORDER OTHERS OUTER OVER PARTITION PLAN PRAGMA \
         PRECEDING PRIMARY QUERY RAISE RANGE RECURSIVE REFERENCES REGEXP REINDEX RELEASE RENAME \
         REPLACE RESTRICT RETURNING RIGHT ROLLBACK ROW ROWS SAVEPOINT SELECT SET TABLE TEMP \
         TEMPORARY THEN TIES TO TRANSACTION TRIGGER UNBOUNDED UNION UNIQUE UPDATE USING VACUUM \
         VALUES VIEW VIRTUAL WHEN WHERE WINDOW WITH WITHOUT";
    let words: Vec<&str> = WORDS.split_whitespace().collect();
    assert_eq!(words.len(), 147);
    type Ours = fn(&str) -> bool;
    let places: [(&str, Ours); 59] = [
        ("CREATE TABLE ...(a)", table),
        ("CREATE TABLE t(... INT)", table),
        ("CREATE TABLE t(a ...)", table),
        ("CREATE TABLE t(a INT ...)", table),
        ("CREATE TABLE t(a ...(1))", table),
        ("CREATE TABLE t(a, ... (a))", table),
        ("CREATE TABLE t(a) ...", table),
        ("CREATE TABLE t(a COLLATE ...)", table),
        ("CREATE TABLE t(a DEFAULT ...)", table),
        ("CREATE TABLE t(a DEFAULT (...))", table),
        ("CREATE TABLE t(a DEFAULT 1 ...)", table),
        ("CREATE TABLE t(a CONSTRAINT ... UNIQUE)", table),
        ("CREATE TABLE t(a REFERENCES ...)", table),
        ("CREATE TABLE t(a REFERENCES u MATCH ...)", table),
        ("CREATE TABLE t(a UNIQUE ON CONFLICT ...)", table),
        ("CREATE TABLE t(a CHECK (...))", table),
        ("CREATE TABLE t(a CHECK (a ...))", table),
        ("CREATE TABLE t(a CHECK (a ... 1))", table),
        ("CREATE TABLE t(a CHECK (... a))", table),
        ("CREATE TABLE t(a CHECK (...(a)))", table),
        ("CREATE TABLE t(a CHECK (CAST(a AS ...)))", table),
        ("CREATE INDEX ... ON u(a)", index),
        ("CREATE INDEX i ON u(...)", index),
        ("CREATE INDEX i ON u(a ...)", index),
        ("CREATE INDEX i ON u(a) ...", index),
        ("CREATE VIEW ... AS SELECT 1", view),
        ("CREATE VIEW w(...) AS SELECT 1", view),
        ("CREATE VIEW w AS ... SELECT 1", view),
        ("CREATE VIEW w AS SELECT ...", view),
        ("CREATE VIEW w AS SELECT ... .*", view),
        ("CREATE VIEW w AS SELECT ... FROM u", view),
        ("CREATE VIEW w AS SELECT ... .* FROM u", view),
        ("CREATE VIEW w AS SELECT ... .a FROM u", view),
        ("CREATE VIEW w AS SELECT ... * FROM u", view),
        ("CREATE VIEW w AS SELECT a ... FROM u", view),
        ("CREATE VIEW w AS SELECT a AS ... FROM u", view),
        ("CREATE VIEW w AS SELECT * FROM ...", view),
        ("CREATE VIEW w AS SELECT * FROM u ...", view),
        ("CREATE VIEW w AS SELECT * FROM u AS ...", view),
        ("CREATE VIEW w AS SELECT * FROM u ... v", view),
        ("CREATE VIEW w AS SELECT * FROM u, ...(1)", view),
        ("CREATE VIEW w AS SELECT * FROM u JOIN v USING (...)", view),
        ("CREATE VIEW w AS SELECT * FROM u ORDER BY a ...", view),
        ("CREATE VIEW w AS SELECT * FROM u ORDER BY a NULLS ...", view),
        ("CREATE VIEW w AS SELECT 1 ... SELECT 2", view),
        ("CREATE VIEW w AS WITH ... AS (SELECT 1) SELECT 1", view),
        ("CREATE VIEW w AS WITH x AS ... (SELECT 1) SELECT 1", view),
        ("CREATE VIEW w AS SELECT sum(1) ... FROM u", view),
        ("CREATE VIEW w AS SELECT sum(1) OVER ... FROM u", view),
        ("CREATE VIEW w AS SELECT sum(1) OVER (...) FROM u", view),
        ("CREATE VIEW w AS SELECT sum(1) OVER (ORDER BY a ... CURRENT ROW) FROM u", view),
        ("CREATE VIEW w AS SELECT 1 WINDOW ... AS ()", view),
        ("CREATE TRIGGER ... AFTER INSERT ON u BEGIN SELECT 1; END", trigger),
        ("CREATE TRIGGER g ... INSERT ON u BEGIN SELECT 1; END", trigger),
        ("CREATE TRIGGER g AFTER UPDATE OF ... ON u BEGIN SELECT 1; END", trigger),
        ("CREATE TRIGGER g AFTER INSERT ON u ... BEGIN SELECT 1; END", trigger),
        ("CREATE TRIGGER g AFTER INSERT ON u BEGIN INSERT OR ... INTO u VALUES (1, 2, 3); END", trigger),
        ("CREATE TRIGGER g AFTER INSERT ON u BEGIN UPDATE u ... SET a = 1; END", trigger),
        ("CREATE TRIGGER g AFTER INSERT ON u BEGIN SELECT RAISE(..., 'x'); END", trigger),
    ];
    let wrong: Vec<String> = places
        .par_iter()
        .filter_map(|(place, ours)| {
            let one = std::panic::catch_unwind(|| fill(place, words.clone(), "", 1, ours));
            one.is_err().then(|| place.to_string())
        })
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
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
        view,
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
        trigger,
    );
    compare(
        "CREATE TRIGGER g UPDATE ON u ... BEGIN SELECT 1; END",
        "FOR EACH ROW WHEN new old . a 1 ( ) , NOT AFTER",
        trigger,
    );
    compare(
        "CREATE TRIGGER g AFTER UPDATE ON u BEGIN ... END",
        "SELECT 1 ; INSERT OR IGNORE INTO u VALUES ( ) UPDATE SET a = DELETE FROM WHERE new . RAISE , DEFAULT",
        trigger,
    );
}

fn trigger(sql: &str) -> bool {
    // Whether its table exists and suits it is checked elsewhere.
    query::trigger(sql).is_some_and(|t| !t.instead && t.table.eq_ignore_ascii_case("u"))
}

fn index(sql: &str) -> bool {
    let t = Table::parse("CREATE TABLE u(a, b, c)", Encoding::Utf8, true).unwrap();
    t.index(sql, Encoding::Utf8, true).is_some()
}

/// Where the numbers of values must agree, and where nobody looks.
#[test]
fn row_values() {
    let values = "(1, 2)|(1)|1|((1, 2))|(1, 2, 3)|,|(SELECT 1, 2)|(|)|a|+";
    for left in ["(1, 2)", "((1, 2))", "(1)", "1", "+(1, 2)", "(1, 2) COLLATE x", "(SELECT 1, 2)", "(1, 2) NOT"] {
        phrases(&format!("CREATE VIEW w AS SELECT {left} IN (...)"), values, 3, view);
        phrases(&format!("CREATE TABLE t(a, b CHECK ({left} IN (...)))"), values, 3, table);
    }
    phrases("CREATE VIEW w AS VALUES ...", "(1, 2)|(1)|,|((1, 2))|UNION|SELECT 1|SELECT 1, 2|ORDER BY 1|ALL", 4, view);
    phrases("CREATE VIEW w(...) AS SELECT 1", "a|b|,|'a'|c COLLATE x|DESC|rowid", 4, view);
    let step = |s: &str| format!("CREATE TRIGGER g AFTER INSERT ON u BEGIN {s}; END");
    for columns in ["a", "(a)", "(a, b)", "(a, a, b)"] {
        phrases(&step(&format!("UPDATE u SET {columns} = ...")), values, 3, trigger);
    }
    let words = "a|b|,|(|)|=|1|(1, 2)|(a, b)|c = 1|FROM u|WHERE a";
    phrases(&step("UPDATE u SET ..."), words, 4, trigger);
    phrases(&step("INSERT INTO u ..."), "(a, b)|(a)|VALUES|(1)|(1, 2)|,|SELECT 1|DEFAULT|u|AS", 4, trigger);
    let words = "ON CONFLICT|(a)|(a, b)|DO NOTHING|DO UPDATE|SET a = 1|SET (a, b) = (1)|WHERE a|excluded.a|RETURNING a";
    phrases(&step("INSERT INTO u VALUES (1, 2, 3) ..."), words, 4, trigger);
}

/// SQLite replaces some conditions by 0 or 1 while it reads them, and then forgets what was in them.
#[test]
fn forgotten_parts() {
    let words = "nope|length(1, 2)|0|0_0|'x'|a|AND|IS NULL|IS NOT|NULL|IN ()|NOT|COLLATE nocase|(|)";
    phrases("CREATE TABLE t(a CHECK (...))", words, 5, table);
    phrases("CREATE TABLE t(a DEFAULT (...))", words, 4, table);
    phrases("CREATE INDEX i ON u(...)", words, 4, index);
    phrases("CREATE INDEX i ON u(a) WHERE ...", words, 4, index);
}

/// Rows are compared with rows of the same size.
#[test]
fn comparisons_of_rows() {
    let words = "=|IS|IS NOT|<|BETWEEN|AND|(1, 2)|((1, 2))|(1, 2, 3)|1|(SELECT 1, 2)|IN|NOT|OR|(a, a)";
    phrases("CREATE TABLE t(a CHECK ((1, 2) ...))", words, 4, table);
    phrases("CREATE TABLE t(a CHECK (1 ...))", words, 4, table);
    let words = "(1, 2)|((1, 2), 1)|a|1|lower(|CASE|WHEN|THEN|ELSE|END|)|IS NULL|COLLATE nocase|+|IN|=";
    phrases("CREATE TABLE t(a CHECK (...))", words, 4, table);
    phrases("CREATE INDEX i ON u(...)", words, 4, index);
    phrases("CREATE INDEX i ON u(a) WHERE ...", words, 4, index);
    phrases("CREATE TABLE t(a, b AS (...))", words, 4, table);
    let words = "length(1, 2)|(length(1, 2), 1)|(1, 2)|IN (SELECT 1)|IN u|IN ((1, 2))|IN (1)|IN ()|AND|0|IS NULL|(SELECT 1)|EXISTS (SELECT 1)";
    phrases("CREATE TABLE t(a CHECK (...))", words, 4, table);
    phrases("CREATE TABLE t(a DEFAULT (...))", words, 4, table);
}

/// What only aggregate functions can have, and what is refused in the parameters of virtual tables.
#[test]
fn arguments() {
    let words = "DISTINCT|ALL|a|,|ORDER BY a|*|)|FILTER (WHERE a)|OVER ()|OVER w|1|NULL|count(";
    for function in ["lower", "max", "random", "custom"] {
        phrases(&format!("CREATE TABLE t(a CHECK ({function}(... ))"), words, 4, table);
    }
    phrases("CREATE VIEW w AS SELECT max(... FROM u", words, 4, view);
    let words = "m|(|)|,|'a'|\"b\"|'c|#|\u{1}|@|/*|--\n|;|x'1'|0x|:|!|$|IF";
    phrases("CREATE VIRTUAL TABLE w USING ...", words, 4, |sql| virtual_table(sql).is_some());
    phrases("CREATE VIRTUAL TABLE w USING m(...)", words, 4, |sql| virtual_table(sql).is_some());
}

/// Strings are names of columns in some places.
#[test]
fn strings_as_names() {
    let words = "'a'|\"a\"|a|'nope'|COLLATE nocase|COLLATE 'rtrim'|(|)|,|DESC|+|1";
    phrases("CREATE INDEX i ON u(...)", words, 4, index);
    phrases("CREATE TABLE t(a, UNIQUE (...))", words, 4, table);
    phrases("CREATE TABLE t(a, PRIMARY KEY (...))", words, 4, table);
    phrases("CREATE TABLE t(a, PRIMARY KEY (...)) WITHOUT ROWID", words, 4, table);
}

/// Both may accept a definition and mean different things by it. So compare which columns, collations
/// and directions the keys have, too.
#[test]
fn meaning_of_keys() {
    use crate::schema::{Key, KeyPart};
    let words = "'a'|\"a\"|a|b|'nope'|\"nope\"|COLLATE nocase|COLLATE 'rtrim'|(|)|,|DESC|ASC|+|rowid|[c]|WHERE a";
    let words: Vec<&str> = words.split('|').collect();
    let show = |key: &[KeyPart]| -> Vec<(i64, bool, String)> {
        key.iter()
            .map(|k| {
                let col = match &k.key {
                    Key::Col(c) => *c as i64,
                    Key::Expr(_) => -2,
                };
                (col, k.desc, format!("{:?}", k.coll).to_ascii_lowercase())
            })
            .collect()
    };
    let columns = "a TEXT, b COLLATE nocase, c COLLATE rtrim";
    let templates = [
        format!("CREATE TABLE t({columns}); CREATE INDEX i ON t(...)"),
        format!("CREATE TABLE t({columns}); CREATE INDEX i ON t(b, ...)"),
        format!("CREATE TABLE t({columns}, UNIQUE (...))"),
        format!("CREATE TABLE t({columns}, PRIMARY KEY (...))"),
        format!("CREATE TABLE t({columns}, PRIMARY KEY (...)) WITHOUT ROWID"),
        format!("CREATE TABLE t({columns}, PRIMARY KEY (b, ...)) WITHOUT ROWID"),
        format!("CREATE TABLE t({columns}, UNIQUE (...), PRIMARY KEY (c, b, c)) WITHOUT ROWID"),
    ];
    let total: usize = (0..=limited(4)).map(|n| words.len().pow(n)).sum();
    let results: Vec<(usize, Vec<String>)> = templates
        .par_iter()
        .flat_map(|t| (0..total).into_par_iter().chunks(2048).map(move |c| (t, c)))
        .map(|(template, chunk)| {
            let c = Connection::open_in_memory().unwrap();
            let (mut compared, mut wrong) = (0, vec![]);
            for mut i in chunk {
                let (mut n, mut size) = (0, 1);
                while i >= size {
                    i -= size;
                    size *= words.len();
                    n += 1;
                }
                let mut gap = vec![];
                for _ in 0..n {
                    gap.push(words[i % words.len()]);
                    i /= words.len();
                }
                let sql = template.replace("...", &gap.join(" "));
                let ok = c.execute_batch(&sql).is_ok();
                let mut parts = sql.split("; ");
                let t = Table::parse(parts.next().unwrap(), Encoding::Utf8, true);
                let ours = t.and_then(|t| {
                    Some(match parts.next() {
                        Some(index) => vec![show(&t.index(index, Encoding::Utf8, true)?.key)],
                        None => t.constraints.iter().map(|k| show(&k.key)).collect(),
                    })
                });
                if let (true, Some(mut ours)) = (ok, ours) {
                    let list = "SELECT l.seq, x.cid, x.desc, lower(x.coll) FROM pragma_index_list('t') l,
                                pragma_index_xinfo(l.name) x WHERE x.key ORDER BY l.name, x.seqno";
                    let mut theirs: Vec<Vec<(i64, bool, String)>> = vec![];
                    let mut last = -1;
                    let mut q = c.prepare_cached(list).unwrap();
                    let mut rows = q.query([]).unwrap();
                    while let Some(r) = rows.next().unwrap() {
                        let seq: i64 = r.get_unwrap(0);
                        if seq != last {
                            theirs.push(vec![]);
                            last = seq;
                        }
                        theirs.last_mut().unwrap().push((r.get_unwrap(1), r.get_unwrap(2), r.get_unwrap(3)));
                    }
                    ours.sort();
                    theirs.sort();
                    compared += 1;
                    if ours != theirs {
                        wrong.push(format!("{sql}: here {ours:?}, SQLite {theirs:?}"));
                    }
                } else if ok
                    || (template.contains("TABLE t(")
                        && c.is_autocommit()
                        && Table::parse(&sql, Encoding::Utf8, true).is_some())
                {
                    wrong.push(format!("{sql}: accepted by {}", if ok { "SQLite only" } else { "us only" }));
                }
                c.execute_batch("DROP TABLE IF EXISTS t").unwrap();
            }
            (compared, wrong)
        })
        .collect();
    let compared: usize = results.iter().map(|r| r.0).sum();
    let wrong: Vec<_> = results.into_iter().flat_map(|r| r.1).collect();
    println!("keys: {} definitions, {compared} accepted and compared, {} differ", total * templates.len(), wrong.len());
    assert!(wrong.is_empty(), "{} differ: {:#?}", wrong.len(), &wrong[..wrong.len().min(40)]);
    assert!(compared > 4000 || limited(4) < 4);
}

/// The type of columns, their affinity, and what else counts when their values are read.
#[test]
fn meaning_of_columns() {
    use crate::expr::Affinity;
    use crate::schema::Generated;
    let words = "INTEGER|\"INTEGER\"|INT|TEXT|'q'|\"REAL\"|[BLOB]|GENERATED|ALWAYS|\"ALWAYS\"|\"\"|''|AS (1)|NOT NULL|PRIMARY KEY|DESC|UNIQUE|DEFAULT 1|\
                 /**/|COLLATE rtrim|STORED|(1)|ANY|CHAR";
    let words: Vec<&str> = words.split('|').map(str::trim).collect();
    let templates =
        ["CREATE TABLE t(a ..., b INT)", "CREATE TABLE t(a ..., b INT) STRICT", "CREATE TABLE t(a ...) WITHOUT ROWID"];
    let depth = std::env::var("GRAMMAR_DEPTH").map_or(limited(4), |d| d.parse::<u32>().unwrap().max(4));
    let total: usize = (0..=depth).map(|n| words.len().pow(n)).sum();
    let results: Vec<(usize, Vec<String>)> = templates
        .par_iter()
        .flat_map(|t| (0..total).into_par_iter().chunks(2048).map(move |c| (t, c)))
        .map(|(template, chunk)| {
            let c = Connection::open_in_memory().unwrap();
            let (mut compared, mut wrong) = (0, vec![]);
            for mut i in chunk {
                let (mut n, mut size) = (0, 1);
                while i >= size {
                    i -= size;
                    size *= words.len();
                    n += 1;
                }
                let mut gap = vec![];
                for _ in 0..n {
                    gap.push(words[i % words.len()]);
                    i /= words.len();
                }
                let sql = template.replace("...", &gap.join(" "));
                let ours = Table::parse(&sql, Encoding::Utf8, true);
                if c.execute_batch(&sql).is_err() {
                    if ours.is_some() {
                        wrong.push(format!("{sql}: refused by SQLite"));
                    }
                    continue;
                }
                let Some(ours) = ours else {
                    wrong.push(format!("{sql}: refused here"));
                    c.execute_batch("DROP TABLE t").unwrap();
                    continue;
                };
                let theirs: (String, bool, bool, i64, bool) = c
                    .query_row(
                        "SELECT upper(x.type), x.\"notnull\", x.pk, x.hidden,
                                x.pk AND NOT l.wr AND NOT EXISTS (SELECT 1 FROM pragma_index_list('t') WHERE origin = 'pk')
                         FROM pragma_table_xinfo('t') x, pragma_table_list('t') l WHERE x.name = 'a'",
                        [],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .unwrap();
                // SQLite names the affinities of what is selected.
                c.execute_batch("CREATE TABLE z AS SELECT a FROM t").unwrap();
                let affinity: String = c.query_row("SELECT type FROM pragma_table_info('z')", [], |r| r.get(0)).unwrap();
                c.execute_batch("DROP TABLE z; DROP TABLE t").unwrap();
                let a = &ours.cols[0];
                let name = match a.affinity {
                    Affinity::Blob => "",
                    Affinity::Text => "TEXT",
                    Affinity::Numeric => "NUM",
                    Affinity::Integer => "INT",
                    Affinity::Real => "REAL",
                };
                let hidden = match a.generated {
                    Generated::No => 0,
                    Generated::Virtual => 2,
                    Generated::Stored => 3,
                };
                let pk = ours.rowid_alias.is_some() || ours.constraints.iter().any(|k| k.primary);
                // Of a type in quotes with more behind it, nothing else is known here.
                let known = !a.strict_type.is_empty() || n < 2;
                let ty = if known { a.strict_type.clone() } else { theirs.0.clone() };
                let here = (ty, a.not_null, pk, hidden, ours.rowid_alias.is_some());
                compared += 1;
                if here != theirs || name != affinity {
                    wrong.push(format!("{sql}: here {here:?} {name:?}, SQLite {theirs:?} {affinity:?}"));
                }
            }
            (compared, wrong)
        })
        .collect();
    let compared: usize = results.iter().map(|r| r.0).sum();
    let wrong: Vec<_> = results.into_iter().flat_map(|r| r.1).collect();
    println!(
        "columns: {} definitions, {compared} accepted and compared, {} differ",
        total * templates.len(),
        wrong.len()
    );
    assert!(wrong.is_empty(), "{} differ: {:#?}", wrong.len(), &wrong[..wrong.len().min(40)]);
    assert!(compared > 4000 || limited(4) < 4);
}

/// The value of a column in a row that is older than the column. Whatever is computed here must be
/// what SQLite reads.
#[test]
fn defaults() {
    use crate::schema::Default as Value;
    use crate::value::Val;
    use rusqlite::types::ValueRef;
    let words = "-|+|~|5|0|1.5|5.0|1_0|0x10|0x8000000000000000|0x12345678901234567|9223372036854775808|99999999999999999999|9007199254740993|\
                 '12'|' 3.0'|'x'|'0x5'|'0'|'-0'|'-0.0'|0.0|x'3132'|NULL|TRUE|\"true\"|b|CURRENT_TIME|(|)|CAST(|AS TEXT)|AS INT)|AS REAL)|AS BLOB)|\
                 IS NULL|IS NOT NULL|IN ()|NOT IN ()|AND|OR|COLLATE nocase|f(1)|f(1) OVER ()|NOT";
    let mut words: Vec<&str> = words.split('|').map(str::trim).filter(|w| !w.is_empty()).collect();
    words.push("||");
    let depth = std::env::var("GRAMMAR_DEPTH").map_or(limited(3), |d| d.parse().unwrap());
    let total: usize = (0..=depth).map(|n| words.len().pow(n)).sum();
    let types = ["", "TEXT", "INT", "REAL", "NUMERIC", "BLOB"];
    let places: Vec<_> = types
        .iter()
        .flat_map(|t| [(t, "DEFAULT ..."), (t, "DEFAULT (...)")])
        .flat_map(|(t, d)| [("UTF-8", Encoding::Utf8), ("UTF-16le", Encoding::Utf16le)].map(|e| (t, d, e)))
        .collect();
    let results: Vec<(usize, usize, Vec<String>)> = places
        .par_iter()
        .flat_map(|p| (0..total).into_par_iter().chunks(2048).map(move |c| (p, c)))
        .map(|((ty, clause, (name, enc)), chunk)| {
            let c = Connection::open_in_memory().unwrap();
            c.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, false).unwrap();
            c.execute_batch(&format!(
                "PRAGMA encoding = '{name}'; CREATE TABLE t(a); INSERT INTO t VALUES (1); PRAGMA writable_schema = ON"
            ))
            .unwrap();
            let (mut computed, mut unsure, mut wrong) = (0, 0, vec![]);
            for mut i in chunk {
                let (mut n, mut size) = (0, 1);
                while i >= size {
                    i -= size;
                    size *= words.len();
                    n += 1;
                }
                let mut gap = vec![];
                for _ in 0..n {
                    gap.push(words[i % words.len()]);
                    i /= words.len();
                }
                let sql = format!("CREATE TABLE t(a, b {ty} {})", clause.replace("...", &gap.join(" ")));
                let ours = Table::parse(&sql, *enc, true);
                if c.prepare(&sql.replacen(" t(", " n(", 1)).is_err() {
                    if ours.is_some() {
                        wrong.push(format!("{sql}: refused by SQLite"));
                    }
                    continue;
                }
                let Some(ours) = ours else {
                    wrong.push(format!("{sql}: refused here"));
                    continue;
                };
                // More than one column, or none.
                if ours.cols.len() != 2 {
                    continue;
                }
                c.execute("UPDATE sqlite_schema SET sql = ?1", [&sql]).unwrap();
                let version: i64 = c.query_row("PRAGMA schema_version", [], |r| r.get(0)).unwrap();
                c.execute_batch(&format!("PRAGMA schema_version = {}", version + 1)).unwrap();
                let theirs = c.query_row("SELECT b FROM t", [], |r| {
                    Ok(match r.get_ref(0)? {
                        ValueRef::Null => "NULL".to_string(),
                        ValueRef::Integer(i) => format!("{i}"),
                        ValueRef::Real(r) => format!("real {r:?}"),
                        ValueRef::Text(t) => format!("text {:?}", String::from_utf8_lossy(t)),
                        ValueRef::Blob(b) => format!("blob {b:?}"),
                    })
                });
                let theirs = theirs.unwrap_or_else(|e| e.to_string());
                let col = &ours.cols[1];
                let here = match &col.default {
                    Value::Unknown => {
                        unsure += 1;
                        continue;
                    }
                    Value::Value(v) => match v {
                        Val::Null => "NULL".to_string(),
                        Val::Int(i) => format!("{i}"),
                        Val::Real(r) => format!("real {r:?}"),
                        Val::Text(t) => format!("text {:?}", String::from_utf8_lossy(&enc.decode(t))),
                        Val::Blob(b) => format!("blob {b:?}"),
                    },
                };
                computed += 1;
                if here != theirs {
                    wrong.push(format!("{sql} in {name}: here {here}, SQLite {theirs}"));
                }
            }
            (computed, unsure, wrong)
        })
        .collect();
    let computed: usize = results.iter().map(|r| r.0).sum();
    let unsure: usize = results.iter().map(|r| r.1).sum();
    let wrong: Vec<_> = results.into_iter().flat_map(|r| r.2).collect();
    println!(
        "defaults: {} definitions, {computed} values computed, {unsure} uncertain, {} differ",
        total * places.len(),
        wrong.len()
    );
    assert!(wrong.is_empty(), "{} differ: {:#?}", wrong.len(), &wrong[..wrong.len().min(40)]);
    assert!(unsure * 20 < computed || limited(3) < 3);
}

/// How many of everything are too many? What SQLite has no limit for, we must not refuse either.
#[test]
fn numbers() {
    let trigger_of = |s: &str| format!("CREATE TRIGGER g AFTER INSERT ON u BEGIN {s}; END");
    type Ours = fn(&str) -> bool;
    // The definition, what is repeated in its gap, and what separates it. # is the number.
    let shapes: Vec<(String, &str, &str, Ours)> = [
        ("CREATE VIEW w AS SELECT ...", "1", ",", view as Ours),
        ("CREATE VIEW w AS SELECT f(...)", "1", ",", view),
        ("CREATE VIEW w AS SELECT sum(1 ORDER BY ...)", "1", ",", view),
        ("CREATE VIEW w AS SELECT random(ORDER BY ...)", "1", ",", view),
        ("CREATE VIEW w AS SELECT 1 IN (...)", "1", ",", view),
        ("CREATE VIEW w AS SELECT (1, 1) IN (...)", "(1, 1)", ",", view),
        ("CREATE VIEW w AS SELECT (...)", "1", ",", view),
        ("CREATE VIEW w AS SELECT CASE ... END", "WHEN 1 THEN 1", " ", view),
        ("CREATE VIEW w AS SELECT 1 FROM ...", "u", ",", view),
        ("CREATE VIEW w AS SELECT 1 FROM ...", "u", " JOIN ", view),
        ("CREATE VIEW w AS SELECT 1 FROM (...)", "u", ",", view),
        ("CREATE VIEW w AS SELECT 1 GROUP BY ...", "1", ",", view),
        ("CREATE VIEW w AS SELECT 1 ORDER BY ...", "1", ",", view),
        ("CREATE VIEW w AS VALUES (...)", "1", ",", view),
        ("CREATE VIEW w AS VALUES ...", "(1)", ",", view),
        ("CREATE VIEW w AS ...", "SELECT 1", " UNION ALL ", view),
        ("CREATE VIEW w AS SELECT * FROM (...)", "SELECT 1", " EXCEPT ", view),
        ("CREATE VIEW w AS ...", "VALUES (1)", " UNION ", view),
        ("CREATE VIEW w AS SELECT 1 IN (...)", "VALUES (1), (2)", " UNION ", view),
        ("CREATE VIEW w AS WITH ... SELECT 1", "c# AS (SELECT 1)", ",", view),
        ("CREATE VIEW w AS SELECT 1 WINDOW ...", "c# AS (ORDER BY 1)", ",", view),
        ("CREATE VIEW w(...) AS SELECT 1", "c#", ",", view),
        ("CREATE TABLE t(...)", "c#", ",", table),
        ("CREATE TABLE t(a, ...)", "CHECK (1)", ",", table),
        ("CREATE TABLE t(a, ...)", "UNIQUE (a)", ",", table),
        ("CREATE TABLE t(a, UNIQUE (...))", "a", ",", table),
        ("CREATE TABLE t(a, PRIMARY KEY (...))", "a", ",", table),
        ("CREATE TABLE t(a, PRIMARY KEY (...)) WITHOUT ROWID", "a", ",", table),
        ("CREATE TABLE t(a, FOREIGN KEY (a) REFERENCES u(...))", "a", ",", table),
        ("CREATE TABLE t(a CHECK (f(...)))", "1", ",", table),
        ("CREATE TABLE t(a CHECK (max(...)))", "1", ",", table),
        ("CREATE TABLE t(a CHECK (a IN (...)))", "1", ",", table),
        ("CREATE TABLE t(a ...)", "x", " ", table),
        ("CREATE INDEX i ON u(...)", "a", ",", index),
        ("CREATE INDEX i ON u(...)", "a + 1", ",", index),
    ]
    .into_iter()
    .map(|(a, b, c, d)| (a.to_string(), b, c, d))
    .chain(
        [
            ("...", "SELECT 1", "; "),
            ("UPDATE u SET ...", "a = 1", ","),
            ("UPDATE u SET ...", "(a, b) = (1, 2)", ","),
            ("INSERT INTO u VALUES (1) ON CONFLICT DO UPDATE SET ...", "a = 1", ","),
            ("INSERT INTO u VALUES (1) ...", "ON CONFLICT (a) DO NOTHING", " "),
            ("INSERT INTO u(...) VALUES (1)", "a", ","),
            ("INSERT INTO u ...", "SELECT 1", " UNION "),
            ("UPDATE u SET a = 1 FROM ...", "u", ","),
        ]
        .map(|(a, b, c)| (trigger_of(a), b, c, trigger as Ours)),
    )
    .collect();
    let sizes = [
        1, 2, 100, 126, 127, 128, 198, 199, 200, 201, 202, 499, 500, 501, 502, 998, 999, 1000, 1001, 1002, 1998, 1999,
        2000, 2001, 2002, 2003, 5000, 33000,
    ];
    let cases: Vec<_> = shapes.iter().flat_map(|s| sizes.map(|n| (s, n))).collect();
    let results: Vec<_> = cases
        .par_iter()
        .filter_map(|((template, word, by, ours), n)| {
            let c = Connection::open_in_memory().unwrap();
            c.execute_batch(BASE).unwrap();
            let gap: Vec<String> = (0..*n).map(|i| word.replace('#', &i.to_string())).collect();
            let sql = template.replace("...", &gap.join(by));
            // When SQLite reads a file it does not look into the queries of views.
            let theirs = c.execute_batch(&sql).map_err(|e| e.to_string());
            if theirs.as_ref().is_err_and(|e| e.contains("no such function")) {
                return None;
            }
            // How deep the parser may go differs between versions, so we stop early.
            if *n > 250 && word.starts_with("ON CONFLICT") && theirs.is_ok() && !ours(&sql) {
                return None;
            }
            let short = format!("{n} times {word:?} separated by {by:?} in {template}");
            (theirs.is_ok() != ours(&sql)).then(|| format!("{short}: {:.90}", format!("{theirs:?}")))
        })
        .collect();
    assert!(results.is_empty(), "{} of {} differ: {results:#?}", results.len(), cases.len());
}

/// Expressions and queries of great depth: SQLite refuses them at some point, and so must we, and
/// before the stack is full. All threads have `STACK` bytes.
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
                std::thread::scope(|s| {
                    let ours = || (view(&sql), table(&format!("CREATE TABLE t(a CHECK ({e}))")));
                    std::thread::Builder::new().stack_size(crate::STACK).spawn_scoped(s, ours).unwrap().join().unwrap()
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
