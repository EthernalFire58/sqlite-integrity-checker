#![allow(dead_code)]
pub mod fts3;

use rayon::prelude::*;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Small deterministic generator, so that failures can be reproduced.
pub struct Rng(pub u64);

impl Rng {
    pub fn bits(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.bits() % n as u64) as usize
    }
}

pub struct Temp(pub PathBuf);

impl Temp {
    pub fn new(name: &str) -> Temp {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let t = Temp(std::env::temp_dir().join(format!("parcheck-{}-{n}-{name}.db", std::process::id())));
        t.remove();
        t
    }
    fn remove(&self) {
        for s in ["", "-wal", "-shm", "-journal"] {
            let mut p = self.0.clone().into_os_string();
            p.push(s);
            let _ = std::fs::remove_file(p);
        }
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Moves one or two of the numbers that describe the b-tree page at `p` a little, or right to where
/// something else begins or ends, as mistakes at boundaries are the easiest to make and to miss.
fn shift_field(r: &mut Rng, b: &mut [u8], p: usize, usable: usize) -> bool {
    let get = |b: &[u8], (at, n): (usize, usize)| b[at..at + n].iter().fold(0, |x, &y| x << 8 | usize::from(y));
    let h = if p == 0 { 100 } else { p };
    if p + usable > b.len() || ![2, 5, 10, 13].contains(&b[h]) {
        return false;
    }
    let inner = b[h] < 10;
    // Offset and size of each number.
    let mut fields = vec![(h + 1, 2), (h + 1, 2), (h + 3, 2), (h + 5, 2), (h + 5, 2), (h + 7, 1), (h + 7, 1)];
    let first = h + if inner { 12 } else { 8 };
    let cells = get(b, (h + 3, 2)).min((p + usable - first) / 2);
    let content = get(b, (h + 5, 2));
    for i in [0, 1, cells / 2, cells.saturating_sub(1)] {
        let ptr = (first + 2 * i, 2);
        let at = p + get(b, ptr);
        if i < cells && at + 12 <= p + usable {
            // The pointer, the child page if there is one, and the sizes at the start of the cell.
            let sizes = at + if inner { 4 } else { 0 };
            fields.extend([ptr, ptr, (if inner { at } else { sizes }, if inner { 4 } else { 1 })]);
            fields.extend((sizes..sizes + 5).map(|k| (k, 1)));
        }
    }
    let mut free = get(b, (h + 1, 2));
    for _ in 0..3 {
        if free == 0 || free + 4 > usable {
            break;
        }
        fields.extend([(p + free, 2), (p + free + 2, 2), (p + free + 2, 2)]);
        free = get(b, (p + free, 2));
    }
    if inner {
        fields.push((h + 8, 4));
    }
    let small = r.below(11) as i64 - 5;
    let one = fields[r.below(fields.len())];
    let old = get(b, one) as i64;
    let set = |b: &mut [u8], (at, n): (usize, usize), v: i64| {
        let v = v.clamp(0, (1 << (8 * n)) - 1);
        b[at..at + n].copy_from_slice(&v.to_be_bytes()[8 - n..]);
    };
    match r.below(6) {
        0 | 1 => set(b, one, old + small),
        2 => set(b, one, usable as i64 + small),
        3 => set(b, one, content as i64 + small),
        4 => set(b, one, get(b, fields[r.below(fields.len())]) as i64 + small),
        // Two that may make up for each other.
        _ => {
            set(b, one, old + small);
            let other = fields[r.below(fields.len())];
            let old = get(b, other) as i64;
            set(b, other, if r.below(2) == 0 { old - small } else { old + small });
        }
    }
    true
}

/// Overwrites a few bytes.
pub fn damage(r: &mut Rng, b: &mut [u8]) {
    let page = match (b[16], b[17]) {
        (0, 1) => 65536,
        (h, l) => usize::from(h) << 8 | usize::from(l),
    };
    let usable = page - usize::from(b[20]);
    for _ in 0..1 + r.below(3) {
        let p = r.below((b.len() / page).max(1)) * page;
        if r.below(3) == 0 && shift_field(r, b, p, usable) {
            continue;
        }
        // Page headers and cell pointers are the interesting part.
        let at = if r.below(2) == 0 { p + r.below(40) } else { p + r.below(page) };
        // The file header decides whether the file is a database at all; tested elsewhere.
        let at = if at < 28 { 100 + at } else { at } % b.len();
        b[at] = match r.below(4) {
            0 => 0,
            1 => 0xff,
            2 => b[at] ^ 1 << r.below(8),
            _ => r.bits() as u8,
        };
    }
}

/// Replaces a few letters in a definition, keeping its length.
pub fn damage_sql(r: &mut Rng, b: &mut [u8]) {
    let starts: Vec<usize> =
        (0..b.len().saturating_sub(7)).filter(|&i| b[i..i + 7].eq_ignore_ascii_case(b"CREATE ")).collect();
    if starts.is_empty() {
        return damage(r, b);
    }
    for _ in 0..1 + r.below(2) {
        let at = starts[r.below(starts.len())] + 7 + r.below(200);
        let from = starts[r.below(starts.len())] + r.below(200);
        let n = 1 + r.below(3);
        if at.max(from) + n >= b.len() || !b[at..at + n].iter().all(|c| (b' '..127).contains(c)) {
            continue;
        }
        if r.below(2) == 0 {
            let with = b" (),.;'\"=<>*+-01aeinot_\0/";
            b[at] = with[r.below(with.len())];
        } else {
            b.copy_within(from..from + n, at);
        }
    }
}

/// SQLite's own verdict. `Err` when it cannot even read the schema.
/// Opened for writing because SQLite ignores CHECK constraints in read-only databases.
pub fn sqlite_verdict(p: &Path) -> Result<Vec<String>, String> {
    let run = || -> rusqlite::Result<Vec<String>> {
        let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let mut s = c.prepare("PRAGMA integrity_check")?;
        s.query_map([], |r| r.get::<_, String>(0))?.collect()
    };
    match run() {
        Ok(v) if v == ["ok"] => Ok(vec![]),
        Ok(v) => Ok(v),
        Err(e) => Err(e.to_string()),
    }
}

/// What goes wrong when SQLite really uses a database: it reads every row, compares every index with its table, and
/// writes everything anew. Its check could overlook something that it stumbles over later. Definitions that it reads but
/// would not accept again, and files that must not be written, are not damage.
pub fn trouble(p: &Path) -> Result<(), String> {
    let c = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(|e| e.to_string())?;
    let run = |sql: &str| -> Result<usize, (Option<ErrorCode>, String)> {
        let go = || -> rusqlite::Result<usize> {
            let mut s = c.prepare(sql)?;
            let n = s.column_count();
            let mut rows = s.query([])?;
            let mut count = 0;
            while let Some(r) = rows.next()? {
                (0..n).try_for_each(|i| r.get_ref(i).map(|_| ()))?;
                count += 1;
            }
            Ok(count)
        };
        go().map_err(|e| (e.sqlite_error_code(), format!("{sql}: {e}")))
    };
    let write = |sql: &str| match run(sql) {
        Err((Some(ErrorCode::Unknown | ErrorCode::ReadOnly), _)) => Ok(0),
        r => r,
    };
    // Without names that are not UTF-8, which cannot be used here.
    let mut list = c
        .prepare(
            "SELECT type, name, tbl_name, sql LIKE '%where%' OR sql LIKE 'create%virtual%' FROM sqlite_schema
             WHERE type IN ('table', 'index')",
        )
        .map_err(|e| e.to_string())?;
    let list: Vec<(String, String, String, Option<bool>)> = list
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .map_err(|e| e.to_string())?
        .filter(|r| {
            !matches!(
                r,
                Err(rusqlite::Error::Utf8Error(..)
                    | rusqlite::Error::FromSqlConversionFailure(..)
                    | rusqlite::Error::InvalidColumnType(..))
            )
        })
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let quote = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    for (kind, name, table, partial) in &list {
        let table = quote(table);
        let rows = match run(&format!("SELECT * FROM {table} NOT INDEXED")) {
            // A virtual table can need functions or other tables that are not there, or have nothing to read.
            Err((Some(ErrorCode::Unknown), _)) if kind == "table" && *partial == Some(true) => continue,
            r => r.map_err(|e| e.1)?,
        };
        if kind == "index" && *partial != Some(true) {
            let n = run(&format!("SELECT 1 FROM {table} INDEXED BY {}", quote(name))).map_err(|e| e.1)?;
            if n != rows {
                return Err(format!("{name}: {n} entries for {rows} rows"));
            }
        }
    }
    // Whether rows can be added. Only damage counts: values may be missing, or not allowed. Without triggers, as SQLite
    // 3.55.0 writes beyond its memory in one of its own tests, delete4, when a trigger changes a table that is being read.
    // In a connection of its own, as going back to a savepoint confuses SQLite if an old version wrote the file.
    let other = Connection::open_with_flags(p, OpenFlags::SQLITE_OPEN_READ_WRITE).map_err(|e| e.to_string())?;
    other
        .set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)
        .map_err(|e| e.to_string())?;
    // A missing table for a foreign key would be an error before anything else.
    other.execute_batch("PRAGMA foreign_keys = 0").map_err(|e| e.to_string())?;
    for name in list.iter().filter(|t| t.0 == "table").map(|t| quote(&t.1)) {
        let r = other.execute_batch(&format!("BEGIN; INSERT INTO {name} DEFAULT VALUES"));
        // A conflict may have ended it already.
        if !other.is_autocommit() {
            other.execute_batch("ROLLBACK").map_err(|e| e.to_string())?;
        }
        if let Err(e) = r
            && matches!(e.sqlite_error_code(), Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase))
        {
            return Err(format!("no row can be added to {name}: {e}"));
        }
    }
    drop(other);
    // It drops sqlite_sequence where no table needs it.
    let everything = "SELECT count(*) FROM sqlite_schema WHERE name <> 'sqlite_sequence'";
    let everything = || c.query_row(everything, [], |r| r.get::<_, i64>(0)).unwrap_or(-1);
    let before = everything();
    write("VACUUM").map_err(|e| e.1)?;
    if everything() < before {
        return Err("something is lost after VACUUM".into());
    }
    // Used together with another database. The other encodings are for UTF-16.
    let encoding: String = c.query_row("PRAGMA encoding", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    let both = Connection::open_in_memory().map_err(|e| e.to_string())?;
    both.execute_batch(&format!("PRAGMA encoding = '{encoding}'; CREATE TABLE t(a)")).map_err(|e| e.to_string())?;
    let r = both
        .execute("ATTACH ? AS other", [p.to_str().unwrap_or_default()])
        .and_then(|_| both.query_row("SELECT count(*) FROM other.sqlite_schema", [], |r| r.get::<_, i64>(0)));
    // A view or trigger that names the database, as in main.t, only works where the database has that name.
    if let Err(e) = r.map_err(|e| e.to_string())
        && !e.contains(" cannot reference objects in database ")
    {
        return Err(format!("ATTACH: {e}"));
    }
    // Not before it, as this repairs what VACUUM would stumble over.
    write("REINDEX").map_err(|e| e.1)?;
    match run("PRAGMA integrity_check").map_err(|e| e.1)? {
        1 => Ok(()),
        n => Err(format!("{n} errors after VACUUM")),
    }
}

/// Whether SQLite can do VACUUM without losing a table, rename the tables, and drop everything one by one, or only the
/// tables and views.
/// Its check overlooks changed types and names in the schema, but then rows remain that belong to nothing, and it cannot
/// open the database any more.
pub fn survives(original: &Path) -> bool {
    what_breaks(original).is_empty()
}

pub fn what_breaks(original: &Path) -> Vec<String> {
    let tables = "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type <> 'shadow' \
                  AND name NOT LIKE 'sqlite~_%' ESCAPE '~' ORDER BY name";
    let drops = [
        (
            "INDEX",
            "SELECT i.name FROM pragma_table_list t, pragma_index_list(t.name) i WHERE t.schema = 'main' AND i.origin = 'c'",
        ),
        ("TRIGGER", "SELECT CAST(name AS TEXT) FROM sqlite_schema WHERE CAST(type AS TEXT) LIKE 'trigger%'"),
        ("VIEW", "SELECT name FROM pragma_table_list WHERE schema = 'main' AND type = 'view'"),
        ("TABLE", tables),
    ];
    let attempt = |other: &str, drops: &[(&str, &str)]| -> rusqlite::Result<bool> {
        let t = Temp::new("survives");
        std::fs::copy(original, &t.0).unwrap();
        let list = |sql: &str| -> rusqlite::Result<Vec<String>> {
            Connection::open(&t.0)?.prepare(sql)?.query_map([], |r| r.get(0))?.collect()
        };
        let run = |sql: &str| {
            Connection::open(&t.0)?.execute_batch(&format!("PRAGMA foreign_keys = 0; PRAGMA synchronous = 0; {sql}"))
        };
        if other == "RENAME" {
            for name in list(&tables.replace("type <> 'shadow'", "type = 'table'"))? {
                let name = name.replace('"', "\"\"");
                run(&format!("ALTER TABLE \"{name}\" RENAME TO \"new {name}\""))?;
            }
            return Ok(list("PRAGMA integrity_check")? == ["ok"]);
        }
        if other == "VACUUM" {
            let everything = "SELECT lower(printf('%s', name)) FROM sqlite_schema ORDER BY 1";
            let before = (list(tables)?, list(everything)?);
            run("VACUUM")?;
            return Ok((list(tables)?, list(everything)?) == before && list("PRAGMA integrity_check")? == ["ok"]);
        }
        for (kind, sql) in drops {
            for name in list(sql)? {
                run(&format!("DROP {kind} \"{}\"", name.replace('"', "\"\"")))?;
            }
            if list("PRAGMA integrity_check")? != ["ok"] || !list(sql)?.is_empty() {
                return Ok(false);
            }
        }
        Ok(list("SELECT 'x' FROM sqlite_schema WHERE CAST(name AS TEXT) NOT LIKE 'sqlite~_%' ESCAPE '~'")?.is_empty())
    };
    let ways = [("VACUUM", &drops[..0]), ("RENAME", &drops[..0]), ("DROP", &drops), ("DROP TABLE", &drops[2..])];
    let result = |(way, d): &(&str, &[(&str, &str)])| match attempt(way, d) {
        Ok(true) => None,
        Ok(false) => Some(format!("{way}: not what it was")),
        Err(e) => Some(format!("{way}: {e}")),
    };
    ways.iter().filter_map(result).collect()
}

/// Whether these errors are only about the texts of the schema, and SQLite, which does not see them, really fails later.
pub fn broken_later(p: &Path, errors: &[String]) -> bool {
    // Each error needs its own proof.
    let any = |texts: &[&str]| errors.iter().any(|e| texts.iter().any(|t| e.ends_with(t)));
    let encoding = ["which is not a text encoding"];
    let rows = ["sqlite_sequence(name,seq), which is missing"];
    let rename = ["so that no table can be renamed"];
    let other = ["schema entry does not match its definition", "VACUUM would drop it"];
    let words = ["has first words, but no entry in its table _idx"];
    let known = [&encoding[..], &rows, &rename, &other, &words].concat();
    let attached = || {
        let c = Connection::open_in_memory().unwrap();
        // A database without tables has no encoding yet.
        c.execute_batch("PRAGMA encoding = 'UTF-8'; CREATE TABLE t(a)").unwrap();
        c.execute("ATTACH ? AS other", [p.to_str().unwrap()])
            .and_then(|_| c.execute_batch("SELECT * FROM other.sqlite_schema"))
    };
    !errors.is_empty()
        && errors.iter().all(|e| known.iter().any(|t| e.ends_with(t)))
        && (!any(&encoding) || attached().is_err_and(|e| e.to_string().contains("same text encoding")))
        && (!any(&rows) || trouble(p).is_err_and(|e| e.starts_with("no row can be added")))
        && (!any(&rename) || what_breaks(p).iter().any(|e| e == "RENAME: no such column: name"))
        && (!any(&other) || !survives(p))
        && (!any(&words) || !can_be_emptied(p))
}

/// Whether SQLite can delete everything in the full-text indexes with a content of their own.
fn can_be_emptied(p: &Path) -> bool {
    let c = Connection::open(p).unwrap();
    let mut s =
        c.prepare("SELECT name FROM sqlite_schema WHERE sql LIKE '%using fts5%' AND sql NOT LIKE '%content%'").unwrap();
    let names: Vec<String> = s.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    let sql = |n: &String| format!("DELETE FROM \"{}\"", n.replace('"', "\"\""));
    names.iter().all(|n| c.execute(&sql(n), []).is_ok())
}

pub fn schemas() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "plain",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a); CREATE INDEX i2 ON t(b, c DESC); CREATE INDEX i3 ON t(d);",
        ),
        (
            "utf16le",
            "PRAGMA encoding='UTF-16le'; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a COLLATE NOCASE); CREATE INDEX i2 ON t(a COLLATE rtrim, b); CREATE INDEX i3 ON t(a) WHERE a > 'm';",
        ),
        (
            "utf16be",
            "PRAGMA encoding='UTF-16be'; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a); CREATE INDEX i2 ON t(a COLLATE NOCASE DESC, d);",
        ),
        (
            "autovacuum",
            "PRAGMA auto_vacuum=FULL; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a); CREATE INDEX i2 ON t(d);",
        ),
        (
            "incremental",
            "PRAGMA auto_vacuum=INCREMENTAL; PRAGMA page_size=512; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(b);",
        ),
        (
            "tiny_pages",
            "PRAGMA page_size=512; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a, d); CREATE INDEX i2 ON t(c);",
        ),
        (
            "huge_pages",
            "PRAGMA page_size=65536; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a, d);",
        ),
        (
            "without_rowid",
            "CREATE TABLE t(id INTEGER, a TEXT COLLATE NOCASE, b INT, c REAL, d, PRIMARY KEY(a DESC, id)) WITHOUT ROWID; CREATE INDEX i1 ON t(b); CREATE INDEX i2 ON t(a, c); CREATE INDEX i3 ON t(a COLLATE BINARY, d DESC); CREATE UNIQUE INDEX i4 ON t(id);",
        ),
        (
            "without_rowid_int",
            "CREATE TABLE t(a TEXT, id INTEGER PRIMARY KEY DESC, b INT, c REAL, d, UNIQUE(b, id)) WITHOUT ROWID; CREATE INDEX i1 ON t(d);",
        ),
        (
            "autoindex",
            "CREATE TABLE t(id INT PRIMARY KEY, a TEXT, b INT, c REAL, d, UNIQUE(a, id), UNIQUE(id COLLATE NOCASE), UNIQUE(d, c, b, id));",
        ),
        (
            "partial",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a) WHERE b IS NOT NULL; CREATE INDEX i2 ON t(b) WHERE b > 100 AND a <> 'x'; CREATE UNIQUE INDEX i3 ON t(id) WHERE d IS NULL OR c < 0.5; CREATE INDEX i4 ON t(c) WHERE b IN (1, 2, 3) OR NOT b BETWEEN 5 AND 500; CREATE INDEX i5 ON t(a) WHERE length(a) > 4; CREATE INDEX i6 ON t(d) WHERE c >= 3 AND b;",
        ),
        (
            "expression",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT COLLATE NOCASE, b INT, c REAL, d); CREATE INDEX i1 ON t(lower(a), b); CREATE INDEX i2 ON t(b + 1); CREATE INDEX i3 ON t(a || 'x', c) WHERE b % 2; CREATE UNIQUE INDEX i4 ON t(abs(id));",
        ),
        (
            "generated",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, v AS (upper(a)), b INT, s TEXT AS (a || b) STORED, c REAL, d, w INT AS (b * 2) VIRTUAL NOT NULL ON CONFLICT IGNORE); CREATE INDEX i1 ON t(s); CREATE INDEX i2 ON t(v); CREATE INDEX i3 ON t(d, c, w);",
        ),
        (
            "strict",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d ANY, e BLOB) STRICT; CREATE INDEX i1 ON t(c); CREATE INDEX i2 ON t(d);",
        ),
        (
            "constraints",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT CHECK(a IS NULL OR a <> 'forbidden'), b INT CHECK (b < 100000), c REAL, d, CONSTRAINT q CHECK (length(a) < 100000 OR a IS NULL)); CREATE INDEX i1 ON t(b, a);",
        ),
        (
            "legacy_desc",
            "PRAGMA legacy_file_format=1; CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a DESC); CREATE INDEX i2 ON t(b DESC, d);",
        ),
        (
            "fts",
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d); CREATE INDEX i1 ON t(a); CREATE VIRTUAL TABLE f USING fts5(x, y); INSERT INTO f VALUES('hello world', 'some text'), ('more', 'words'); CREATE VIEW vw AS SELECT a FROM t; CREATE TRIGGER tr AFTER INSERT ON t WHEN new.b = -12345 BEGIN DELETE FROM t WHERE id = 1; END;",
        ),
        (
            "odd_names",
            "CREATE TABLE \"we ird, (t\"\"\"([a,b] TEXT, `c)` INT, 'q' REAL, id INTEGER PRIMARY KEY); CREATE INDEX \"x y\" ON \"we ird, (t\"\"\"([a,b], `c)` DESC); INSERT INTO \"we ird, (t\"\"\" VALUES('a', 1, 2.0, 1), ('b', NULL, 3.5, 2); CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b INT, c REAL, d) -- a comment\n;",
        ),
    ]
}

fn value(r: &mut Rng) -> rusqlite::types::Value {
    use rusqlite::types::Value::*;
    match r.below(8) {
        0 => Null,
        1 => Integer(r.below(1000) as i64 - 300),
        2 => Integer(r.bits() as i64),
        3 => Real(r.below(100_000) as f64 / 7.0),
        4 => Real(r.below(50) as f64),
        5 => Blob((0..r.below(40)).map(|_| r.bits() as u8).collect()),
        _ => Text(text(r)),
    }
}

fn text(r: &mut Rng) -> String {
    let len = match r.below(60) {
        0 => 6000,
        1 => 700,
        _ => r.below(24),
    };
    let pool: Vec<char> = "aAbBcCxyzZ  019_éğ漢😀".chars().collect();
    let mut s: String = (0..len).map(|_| pool[r.below(pool.len())]).collect();
    if r.below(5) == 0 {
        s.push_str("  ");
    }
    s
}

/// Inserts, updates and deletes, leaving free pages and fragmented b-trees behind.
pub fn fill(c: &Connection, seed: u64, rows: usize, strict: bool) {
    use rusqlite::types::Value::*;
    let mut r = Rng(seed);
    c.execute_batch("BEGIN").unwrap();
    for i in 0..rows {
        let id = Integer(if i % 97 == 0 { r.bits() as i64 } else { r.below(rows * 4) as i64 });
        let a = if r.below(9) == 0 && !strict { value(&mut r) } else { Text(text(&mut r)) };
        let b = match r.below(6) {
            0 if !strict => value(&mut r),
            1 => Null,
            _ => Integer(r.below(1000) as i64),
        };
        let real = match r.below(4) {
            0 => Null,
            1 => Real(r.below(20) as f64),
            _ => Real(r.bits() as f64 / 1e15),
        };
        let _ = c.execute(
            "INSERT OR IGNORE INTO t(id, a, b, c, d) VALUES(?,?,?,?,?)",
            rusqlite::params![id, a, b, real, value(&mut r)],
        );
        if i % 5 == 4 {
            let k = r.below(rows * 4) as i64;
            let _ = c.execute("DELETE FROM t WHERE id BETWEEN ? AND ? + 3", [k, k]);
            let _ = c.execute(
                "UPDATE OR IGNORE t SET a = ?, d = ? WHERE id > ? AND id < ? + 9",
                rusqlite::params![Text(text(&mut r)), value(&mut r), k, k],
            );
        }
    }
    c.execute_batch("COMMIT").unwrap();
}

pub fn build(name: &str, sql: &str, seed: u64, rows: usize) -> Temp {
    let t = Temp::new(name);
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch("PRAGMA synchronous=OFF").unwrap();
    if sql.starts_with("PRAGMA legacy") {
        c.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_LEGACY_FILE_FORMAT, true).unwrap();
    }
    c.execute_batch(sql).unwrap();
    fill(&c, seed, rows, name == "strict");
    c.execute_batch(
        "ALTER TABLE t ADD COLUMN n1 TEXT DEFAULT 7; ALTER TABLE t ADD COLUMN n2 INT DEFAULT '12' NOT NULL; \
         ALTER TABLE t ADD COLUMN n3 REAL DEFAULT -3; CREATE INDEX late ON t(n1, n2, n3);",
    )
    .unwrap();
    fill(&c, seed + 1, rows / 5, name == "strict");
    drop(c);
    t
}

/// The verdicts on some variants of a file; counts those that are sound for both.
pub fn compare(variants: &[(String, Vec<u8>)]) -> usize {
    // SQLite overlooks these, although its documentation rules them out.
    compare_except(variants, |errors| !errors.is_empty() && errors.iter().all(|e| e.contains("reserved serial type")))
}

/// The same, but some errors may be found that SQLite does not report.
pub fn compare_except(variants: &[(String, Vec<u8>)], allowed: impl Fn(&[String]) -> bool + Sync) -> usize {
    let results: Vec<_> = variants
        .par_iter()
        .map(|(what, b)| {
            let t = Temp::new("variant");
            std::fs::write(&t.0, b).unwrap();
            let ours = sqlite_parcheck::check_file(&t.0).map(|o| (o.error_count == 0 && !o.incomplete, o.errors));
            let theirs = sqlite_verdict(&t.0);
            let ok = ours.as_ref().is_ok_and(|o| o.0);
            let stricter = ours.as_ref().is_ok_and(|o| !o.0 && (allowed(&o.1) || broken_later(&t.0, &o.1)));
            let different = ok != (theirs == Ok(vec![])) && !stricter;
            (ok, different.then(|| format!("{what}: SQLite: {theirs:?}, here: {ours:?}")))
        })
        .collect();
    let wrong: Vec<_> = results.iter().filter_map(|r| r.1.as_ref()).collect();
    assert!(wrong.is_empty(), "{} of {} differ: {:#?}", wrong.len(), variants.len(), &wrong[..wrong.len().min(12)]);
    results.iter().filter(|r| r.0).count()
}
