//! Full-text indexes of the older kinds, FTS3 and FTS4: SQLite's own check decides what is right.
mod common;
use common::fts3::unusable;
use common::*;
use rayon::prelude::*;
use rusqlite::types::Value;
use rusqlite::{Connection, params, params_from_iter};

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Every option that changes what is stored.
fn options(r: &mut Rng) -> String {
    let pick = |r: &mut Rng, list: &[&str]| list[r.below(list.len())].to_string();
    let tokenizer = [
        "tokenize=simple",
        "tokenize=porter",
        "tokenize=simple 'xy' ' xi'",
        "tokenize=unicode61",
        "tokenize=unicode61 \"remove_diacritics=0\"",
        "tokenize=unicode61 \"remove_diacritics=2\" \"tokenchars=_-\" 'separators=x'",
    ];
    let mut o = vec![pick(r, &["a, b", "a", "a, b, c", "\"x y\", [b], 'c' text"])];
    if r.below(2) == 0 {
        o.push(pick(r, &tokenizer));
    }
    if r.below(4) == 0 {
        return format!("fts3({})", o.join(", "));
    }
    match r.below(6) {
        0 => o.push("content=''".into()),
        1 | 2 => o.push("content=\"texts\"".into()),
        _ => {}
    }
    if r.below(3) == 0 {
        o.push(pick(r, &["prefix=1", "prefix='2,3'", "prefix='1,2,7'", "prefix='3,1'"]));
    }
    for (one_in, option) in
        [(3, "order=desc"), (5, "order=ASC"), (4, "matchinfo=fts3"), (3, "languageid=lid"), (5, "notindexed=b")]
    {
        if r.below(one_in) == 0 && (!option.starts_with("not") || o[0].contains('b')) {
            o.push(option.into());
        }
    }
    format!("fts4({})", o.join(", "))
}

fn words(r: &mut Rng, common: usize) -> String {
    const PARTS: [&str; 16] =
        ["a", "be", "xi", "Zo", "ing", "ed", "na", "é", "Ü", "中", "7", "tional", "\u{301}", "sses", "qu", "_"];
    let n = if r.below(40) == 0 { 600 } else { r.below(12) };
    let mut out = String::new();
    for _ in 0..n {
        for _ in 0..1 + r.below(common) {
            out.push_str(PARTS[r.below(PARTS.len())]);
        }
        out.push_str([" ", " ", ", ", "-", "."][r.below(5)]);
        if r.below(400) == 0 {
            out.push('\0');
        }
    }
    out
}

/// The columns, with quotes, and without the number of the language.
fn column_names(c: &Connection) -> Vec<String> {
    let names = c.prepare("SELECT * FROM f").unwrap();
    names.column_names().map(|n| format!("\"{n}\"")).collect()
}

/// A database with one full-text index `f`, after a random history.
fn index(seed: u64) -> (String, Vec<u8>) {
    let mut r = Rng(seed);
    let r = &mut r;
    let t = Temp::new("fts3");
    let c = Connection::open(&t.0).unwrap();
    let encoding = ["UTF-8", "UTF-8", "UTF-16le", "UTF-16be"][r.below(4)];
    // The size of the leaves depends on it.
    let page = [512, 512, 1024, 4096][r.below(4)];
    c.execute_batch(&format!(
        "PRAGMA encoding = '{encoding}'; PRAGMA page_size = {page}; PRAGMA synchronous = OFF; PRAGMA journal_mode = OFF"
    ))
    .unwrap();
    let options = options(r);
    let sql = format!("CREATE VIRTUAL TABLE f USING {options}");
    let must = |r: rusqlite::Result<()>, what: &str| r.unwrap_or_else(|e| panic!("{sql}, seed {seed}, {what}: {e}"));
    must(c.execute_batch(&sql), "creation");
    let names = column_names(&c);
    let (outside, nowhere) = (options.contains("texts"), options.contains("content=''"));
    let languages = options.contains("languageid");
    let mut all = names.clone();
    if languages {
        all.push("lid".into());
    }
    if outside {
        must(c.execute_batch(&format!("CREATE TABLE texts(number INTEGER PRIMARY KEY, {})", all.join(", "))), "texts");
    }
    let (rows, common) = ([0, 1, 5, 40, 200][r.below(5)], 1 + r.below(4));
    let marks = vec!["?"; all.len()].join(", ");
    if options.starts_with("fts4") && r.below(3) == 0 {
        must(c.execute(&format!("INSERT INTO f(f) VALUES ('automerge={}')", r.below(17)), []).map(|_| ()), "automerge");
    }
    c.execute_batch("BEGIN").unwrap();
    let again = r.below(2) == 0;
    for i in 0..rows {
        let id = match r.below(30) {
            0 => r.bits() as i64,
            1..6 if again && !nowhere => r.below(i + 1) as i64 * 2,
            _ => (i * 2) as i64,
        };
        let mut values: Vec<Value> = (0..names.len())
            .map(|_| match r.below(20) {
                0 => Value::Null,
                1 => (r.bits() as i64 >> r.below(64)).into(),
                2 => (r.below(1000) as f64 / 8.0).into(),
                // Half a character is not the same for every version of SQLite.
                3 => Some(words(r, common).into_bytes()).filter(|b| b.len() % 2 == 0).map_or(Value::Null, Value::Blob),
                _ => words(r, common).into(),
            })
            .collect();
        if languages {
            values.push([0, 0, 1, 2, 5, 0x7fff_ffff][r.below(6)].into());
        }
        let row: Vec<_> = std::iter::once(Value::from(id)).chain(values).collect();
        if outside {
            // The index needs the old text to forget it.
            must(c.execute("DELETE FROM f WHERE docid = ?", [id]).map(|_| ()), "forget");
            let sql = format!("INSERT OR REPLACE INTO texts VALUES (?, {marks})");
            must(c.execute(&sql, params_from_iter(&row)).map(|_| ()), "text");
        }
        let how = if nowhere || outside { "INSERT" } else { "INSERT OR REPLACE" };
        let sql = format!("{how} INTO f(docid, {}) VALUES (?, {marks})", all.join(", "));
        must(c.execute(&sql, params_from_iter(&row)).map(|_| ()), "insert");
        let other = r.below(i + 1) as i64 * 2;
        let what = match r.below(60) {
            0..8 if !nowhere => {
                must(c.execute("DELETE FROM f WHERE docid = ?", [other]).map(|_| ()), "delete");
                if outside {
                    must(c.execute("DELETE FROM texts WHERE number = ?", [other]).map(|_| ()), "delete text");
                }
                continue;
            }
            8..12 if !nowhere && !outside => {
                let sql = format!("UPDATE f SET {} = ? WHERE docid = ?", names[r.below(names.len())]);
                must(c.execute(&sql, params![words(r, common), other]).map(|_| ()), "update");
                continue;
            }
            12..18 => "COMMIT; BEGIN".to_string(),
            18 => "INSERT INTO f(f) VALUES ('optimize')".into(),
            19 if !nowhere => "INSERT INTO f(f) VALUES ('rebuild')".into(),
            20..23 if options.starts_with("fts4") => {
                format!("INSERT INTO f(f) VALUES ('merge={},{}')", 1 + r.below(30), 2 + r.below(4))
            }
            _ => continue,
        };
        must(c.execute_batch(&what), &what);
    }
    c.execute_batch("COMMIT").unwrap();
    drop(c);
    (format!("{encoding}, page {page}, {sql}, seed {seed}"), std::fs::read(&t.0).unwrap())
}

/// The segments, with the bytes of all their parts, whatever type SQLite reads them from.
fn segments(b: &[u8]) -> Vec<(i64, i64, String, Vec<u8>)> {
    let t = Temp::new("segments");
    std::fs::write(&t.0, b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    c.prepare(
        "SELECT level, idx, printf('%d %d %d', start_block, leaves_end_block, CAST(end_block AS INTEGER)),
         CAST(root AS BLOB) FROM f_segdir UNION ALL SELECT blockid, -1, '', CAST(block AS BLOB) FROM f_segments
         ORDER BY 2, 1",
    )
    .and_then(|mut s| {
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, Option<_>>(3)?.unwrap_or_default())))?
            .collect()
    })
    .unwrap()
}

#[derive(Default, Debug)]
struct Count {
    sound: usize,
    damaged: usize,
    unsure: usize,
    /// Damage that SQLite's check does not see, but that has consequences.
    better: usize,
    /// The same, but only without consequences for now.
    hidden: usize,
    /// Nothing shows that it is damage.
    wrong: usize,
}

/// If `b` was made from a sound file, that is `original`.
fn compare(what: &str, b: &[u8], original: Option<&[u8]>, n: &mut Count) {
    let t = Temp::new("compare");
    std::fs::write(&t.0, b).unwrap();
    let ours = sqlite_parcheck::check_file(&t.0);
    let theirs = sqlite_verdict(&t.0);
    let show = || format!("{what}\n  here: {:?}\n  SQLite: {theirs:?}", ours.as_ref().map(|o| (&o.errors, &o.notes)));
    match (&ours, theirs == Ok(vec![])) {
        (Ok(o), true) if o.error_count > 0 => {
            if unusable(&t.0, "f").is_none() {
                // SQLite wrote something else there. That it does no harm yet can be because a newer segment replaces it.
                if original.is_some_and(|o| segments(o) != segments(b)) {
                    n.hidden += 1;
                    return;
                }
                n.wrong += 1;
                eprintln!("no harm: {}", show());
                return;
            }
            n.better += 1;
        }
        (Ok(o), true) if o.incomplete => n.unsure += 1,
        (Ok(o), true) => {
            assert!(o.error_count == 0);
            n.sound += 1;
        }
        (Err(_), false) => n.damaged += 1,
        (Ok(o), false) if o.error_count > 0 => n.damaged += 1,
        (Ok(o), false) if o.incomplete => n.unsure += 1,
        _ => panic!("{}", show()),
    }
}

fn total(all: Vec<Count>) -> Count {
    let sum = |f: fn(&Count) -> usize| all.iter().map(f).sum();
    Count {
        sound: sum(|c| c.sound),
        damaged: sum(|c| c.damaged),
        unsure: sum(|c| c.unsure),
        better: sum(|c| c.better),
        hidden: sum(|c| c.hidden),
        wrong: sum(|c| c.wrong),
    }
}

#[test]
fn sound_indexes() {
    let n: Vec<Count> = (0..env("FTS_ROUNDS", 300) / 3)
        .into_par_iter()
        .map(|i| {
            let (what, b) = index(env("FUZZ_SEED", 1) << 32 | i);
            let mut n = Count::default();
            compare(&what, &b, None, &mut n);
            assert!(n.sound == 1, "{what}: {n:?}");
            if i % 4 == 0 {
                let t = Temp::new("usable");
                std::fs::write(&t.0, &b).unwrap();
                assert_eq!(unusable(&t.0, "f"), None, "{what}");
            }
            n
        })
        .collect();
    println!("{:?}", total(n));
}

/// Changes something in one of the tables behind the index, or in the text.
fn damage(b: &[u8], r: &mut Rng) -> Option<(String, Vec<u8>)> {
    let t = Temp::new("damage");
    std::fs::write(&t.0, b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF").unwrap();
    let ids = |table: &str| -> Vec<i64> {
        let mut s = c.prepare(&format!("SELECT rowid FROM {table}")).unwrap();
        s.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    let has = |name: &str| c.prepare(&format!("SELECT * FROM {name}")).is_ok();
    let any = |r: &mut Rng, table: &str| {
        let ids = ids(table);
        if ids.is_empty() { None } else { Some(ids[r.below(ids.len())]) }
    };
    // A changed byte, or a changed number in the middle of the data of a row.
    let change = |r: &mut Rng, table: &str, column: &str| -> Option<String> {
        let id = any(r, table)?;
        let sql = format!("SELECT CAST({column} AS BLOB), typeof({column}) FROM {table} WHERE rowid = ?");
        let (mut data, kind): (Option<Vec<u8>>, String) =
            c.query_row(&sql, [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        let data = data.as_mut().filter(|d| !d.is_empty())?;
        let at = if r.below(3) == 0 { r.below(data.len().min(12)) } else { r.below(data.len()) };
        let old = data[at];
        match r.below(6) {
            0 => data[at] ^= 1 << r.below(8),
            1 => data[at] = data[at].wrapping_add(1),
            2 => data[at] = data[at].wrapping_sub(1),
            3 => data[at] = 0,
            4 => data[at] = r.bits() as u8,
            _ => {
                data.remove(at);
            }
        }
        let as_text = if kind == "text" { "CAST(? AS TEXT)" } else { "?" };
        c.execute(&format!("UPDATE {table} SET {column} = {as_text} WHERE rowid = ?"), params![*data, id]).unwrap();
        Some(format!("{table} {id}: byte {at} of {column} was {old}"))
    };
    let run = |sql: String| c.execute(&sql, []).ok().filter(|n| *n > 0).map(|_| sql);
    // One of these new values in one of the rows, or no row.
    let set = |r: &mut Rng, table: &str, new: &[&str]| -> Option<String> {
        let id = any(r, table)?;
        match r.below(new.len() + 1) {
            0 => run(format!("DELETE FROM {table} WHERE rowid = {id}")),
            i => run(format!("UPDATE {table} SET {} WHERE rowid = {id}", new[i - 1])),
        }
    };
    let what = match r.below(20) {
        0..5 => change(r, "f_segments", "block")?,
        5..9 => change(r, "f_segdir", "root")?,
        9 => {
            let (a, b) = (any(r, "f_segments")?, any(r, "f_segments")?);
            run(format!(
                "UPDATE f_segments SET block = (SELECT block FROM f_segments WHERE blockid = {a}) WHERE blockid = {b}"
            ))?
        }
        10 => {
            let half = "block = substr(block, 1, length(block) / 2)";
            let new = ["block = NULL", "block = 5", "block = x''", "blockid = blockid + 1000", half];
            set(r, "f_segments", &[&new[..], &["block = CAST(block AS TEXT)", "block = block || x'00'"]].concat())?
        }
        11..14 => {
            let new = [
                "level = level + 1",
                "level = level + 1024",
                "level = -1",
                "idx = idx + 1",
                "idx = idx + 20",
                "start_block = start_block + 1",
                "start_block = 0",
                "start_block = NULL",
                "leaves_end_block = leaves_end_block + 1",
                "leaves_end_block = leaves_end_block - 1",
                "end_block = end_block + 1",
                "end_block = CAST(end_block AS INTEGER) - 1",
                "end_block = 0",
                "end_block = CAST(end_block AS TEXT) || ' 7'",
                "root = NULL",
                "root = x''",
                "root = x'00'",
                "root = CAST(root AS TEXT)",
            ];
            set(r, "f_segdir", &new)?
        }
        14 | 15 if has("f_docsize") => match r.below(2) {
            0 => change(r, "f_docsize", "size")?,
            _ => {
                let new = ["docid = docid + 1", "size = NULL", "size = 7", "size = x''", "size = size || x'01'"];
                set(r, "f_docsize", &new)?
            }
        },
        16 if has("f_stat") => match r.below(2) {
            0 => change(r, "f_stat", "value")?,
            _ => set(r, "f_stat", &["id = 7", "value = NULL", "value = 7", "value = x''", "value = value || x'01'"])?,
        },
        _ => {
            let table = if has("f_content") {
                "f_content"
            } else if has("texts") {
                "texts"
            } else {
                return None;
            };
            let names = c.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let names: Vec<_> = names.column_names().map(|n| format!("\"{n}\"")).collect();
            let name = &names[1 + r.below(names.len() - 1)];
            if name.contains("langid") || name.contains("lid") {
                set(
                    r,
                    table,
                    &["NULL", "1", "7", "'x'", "-1", &format!("{name} + 1")]
                        .map(|v| format!("{name} = {v}"))
                        .iter()
                        .map(|s| &s[..])
                        .collect::<Vec<_>>(),
                )?
            } else if r.below(2) == 0 {
                change(r, table, name)?
            } else {
                let new = ["NULL", "1", "1.5", "'be a'", &format!("upper({name})"), &format!("{name} || ' a'")]
                    .map(|v| format!("{name} = {v}"));
                let mut new: Vec<&str> = new.iter().map(|s| &s[..]).collect();
                let id = format!("{} = {}", names[0], r.bits() as i64);
                new.push(&id);
                set(r, table, &new)?
            }
        }
    };
    drop(c);
    Some((what, std::fs::read(&t.0).unwrap()))
}

#[test]
fn damaged_indexes() {
    let n: Vec<Count> = (0..env("FTS_ROUNDS", 300) / 3)
        .into_par_iter()
        .map(|i| {
            let seed = env("FUZZ_SEED", 1) << 32 | i;
            let (what, b) = index(seed);
            let (mut r, mut n) = (Rng(!seed), Count::default());
            for _ in 0..20 {
                if let Some((how, b2)) = damage(&b, &mut r) {
                    compare(&format!("{what}: {how}"), &b2, Some(&b), &mut n);
                }
            }
            n
        })
        .collect();
    let n = total(n);
    println!("{n:?}");
    assert!(n.wrong == 0 && n.hidden < n.better && n.damaged > n.sound && n.sound > 0, "{n:?}");
}

/// These are the errors people will see.
#[test]
fn errors_name_the_rows() {
    let t = Temp::new("rows");
    let make = |sql: &str, damage: &str| {
        let _ = std::fs::remove_file(&t.0);
        let c = Connection::open(&t.0).unwrap();
        c.execute_batch(sql).unwrap();
        c.execute_batch(damage).unwrap_or_else(|e| panic!("{damage}: {e}"));
        drop(c);
        sqlite_parcheck::check_file(&t.0).unwrap()
    };
    let sql = "CREATE VIRTUAL TABLE f USING fts4(a, b);
        INSERT INTO f(docid, a, b) VALUES (3, 'one two', 'three'), (5, 'four', 'five'), (-8, 'six', NULL);";
    let o = make(sql, "");
    assert!(o.errors.is_empty() && !o.incomplete && o.notes.is_empty(), "{:?} {:?}", o.errors, o.notes);
    let all = [
        ("UPDATE f_content SET c0a = 'one too' WHERE docid = 3", "f: the index does not suit the text of row 3"),
        ("UPDATE f_content SET c1b = 'six' WHERE docid = -8", "f: the index does not suit the text of row -8"),
        ("DELETE FROM f_content WHERE docid = 5", "f: the index still has words of the missing row 5"),
        ("INSERT INTO f_content VALUES (77, 'new', NULL)", "f: the index does not suit the text of row 77"),
        (
            "UPDATE f_docsize SET size = x'0201' WHERE docid = 5",
            "f: the numbers of words do not suit the text of row 5",
        ),
        ("DELETE FROM f_docsize WHERE docid = 5", "f: there are no numbers of words for row 5"),
        ("INSERT INTO f_docsize VALUES (6, x'0000')", "f: there are numbers of words for the missing row 6"),
        ("UPDATE f_stat SET value = x'04040200'", "f: it is for 4 rows, but there are 3 with text"),
        ("UPDATE f_stat SET value = x'03050200'", "f: the total numbers of words do not suit the text"),
        ("DELETE FROM f_stat", "f: it is for 0 rows, but there are 3 with text"),
        ("UPDATE f_segdir SET root = x'00'", "f: segment 0 of level 0: its root is damaged"),
        ("UPDATE f_segdir SET start_block = 9", "f: segment 0 of level 0: its numbers of leaves are wrong"),
        ("UPDATE f_segdir SET level = -1", "f: segment 0 of level -1: there is no such level"),
    ];
    for (damage, error) in all {
        let o = make(sql, damage);
        assert!(o.errors.iter().any(|e| e == error), "{damage}: {:?}", o.errors);
        let named = error.rsplit_once(" row ").map(|e| format!(" row {}", e.1));
        if let Some(row) = named {
            let of_rows = o.errors.iter().filter(|e| e.contains(" row ")).all(|e| e.ends_with(&row));
            assert!(of_rows, "{damage}: {:?}", o.errors);
        }
        let note = "f: if the text in f_content is right, SQLite can build the index again: \
                    INSERT INTO \"f\"(\"f\") VALUES('rebuild')";
        assert_eq!(o.notes, [note], "{damage}");
        // And that is right.
        let c = Connection::open(&t.0).unwrap();
        c.execute_batch("INSERT INTO f(f) VALUES ('rebuild')").unwrap();
        drop(c);
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        // SQLite does not take away what it does not expect.
        assert!(o.error_count == 0 && !o.incomplete, "{damage}: {:?} {:?}", o.errors, o.notes);
    }
    // There is nothing to make it from.
    let o = make(&sql.replace("(a, b);", "(a, b, content='');"), "UPDATE f_segdir SET root = x'00'");
    // The rows were not in order, so there are two.
    assert!(o.error_count == 2 && o.notes.is_empty(), "{:?} {:?}", o.errors, o.notes);
    // What only an application has can be accepted, but not what SQLite refuses.
    let change = |to: &str| {
        format!(
            "PRAGMA writable_schema = 1;
             UPDATE sqlite_schema SET sql = 'CREATE VIRTUAL TABLE f USING fts4(a, b, {to})' WHERE name = 'f'"
        )
    };
    let cases = [
        ("tokenize=mine", 0),
        ("tokenize=unicode61 nothing", 2),
        ("compress=zip, uncompress=unzip", 0),
        ("order=nothing", 2),
        ("nothing=1", 2),
        ("notindexed=c", 2),
    ];
    for (option, code) in cases {
        let _ = make(sql, &change(option));
        assert!(sqlite_verdict(&t.0) != Ok(vec![]) || option.contains("zip"), "{option}");
        let program = std::process::Command::new(env!("CARGO_BIN_EXE_sqlite-parcheck")).arg("-a").arg(&t.0).output();
        let program = program.unwrap();
        let out = String::from_utf8_lossy(&program.stdout);
        assert!(program.status.code() == Some(code) && out.contains("f: "), "{option}: {out}");
    }
    // Its structure is checked nevertheless.
    let o = make(sql, &format!("UPDATE f_segdir SET root = x'00'; {}", change("tokenize=mine")));
    assert!(o.errors.contains(&"f: segment 0 of level 0: its root is damaged".to_string()), "{:?}", o.errors);
    // Numbers that newer versions of SQLite write differently.
    for (number, unsure) in [("1e300", true), ("0.12345678901234567", true), ("0.5", false)] {
        let o = make(&format!("CREATE VIRTUAL TABLE f USING fts3(a); INSERT INTO f VALUES ({number})"), "");
        assert!(o.incomplete == unsure && o.errors.is_empty(), "{number}: {:?} {:?}", o.errors, o.notes);
    }
}

/// Where the text is in another table, or should be.
#[test]
fn text_in_other_tables() {
    let index = |table: &str, options: &str| {
        format!("CREATE TABLE t{table}; CREATE VIRTUAL TABLE f USING fts4(content=t{options}); INSERT INTO t VALUES")
    };
    let rebuild = "INSERT INTO f(f) VALUES ('rebuild');";
    let ab = index("(a, b)", "") + "('x y', 'z'), (7, 8);" + rebuild;
    let named = index("(b, a, c)", ", a, b") + "('x y', 'z', 1), (7, 8, 9);" + rebuild;
    let key = index("(b, k INTEGER PRIMARY KEY, a REAL)", ", k, a") + "('x y', 5, 3), (7, 8, 9);" + rebuild;
    let language = index("(a, l, b)", ", languageid=L") + "('x', 3, 'y'), ('z', NULL, 7);" + rebuild;
    let generated = index("(a, b AS (a || ' q'), c AS (a + 1) STORED)", "") + "('x'), (5);" + rebuild;
    let added = index("(a)", ", a") + "('x'), (5); ALTER TABLE t ADD COLUMN b DEFAULT 'w v';" + rebuild;
    // The verdicts are 's' for sound, 'd' for damaged, 'n' if there is only a note.
    let cases: Vec<(String, char)> = vec![
        (ab.clone(), 's'),
        (named.clone(), 's'),
        (key.clone(), 's'),
        (language.clone(), 's'),
        (generated.clone(), 's'),
        (added, 's'),
        (index("(a)", ", a, rowid") + "('x'), (5);" + rebuild, 's'),
        (ab.clone() + "UPDATE t SET b = 'other' WHERE rowid = 2", 'd'),
        (named.clone() + "UPDATE t SET c = 'other' WHERE rowid = 2", 's'),
        (key.clone() + "UPDATE t SET k = 6 WHERE k = 5", 'd'),
        (language + "UPDATE t SET l = 70 WHERE rowid = 1", 'd'),
        (generated + "UPDATE t SET a = 6 WHERE rowid = 2", 'd'),
        (ab.clone() + "DELETE FROM t", 'd'),
        (named.clone() + "DROP TABLE t", 'd'),
        (named.clone() + "DROP TABLE t; CREATE TABLE t(a, c)", 'd'),
        (named.clone() + "DROP TABLE t; CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID", 'd'),
        (named.clone() + "ALTER TABLE t RENAME TO s; CREATE VIEW t AS SELECT rowid, a, b FROM s", 'n'),
        // SQLite's check overlooks an index that it cannot open.
        (ab + "DROP TABLE t", 'n'),
    ];
    for (sql, verdict) in cases {
        let t = Temp::new("other");
        let c = Connection::open(&t.0).unwrap();
        c.execute_batch(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        drop(c);
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        let theirs = sqlite_verdict(&t.0);
        let ours = if o.error_count > 0 {
            'd'
        } else if o.incomplete {
            'n'
        } else {
            's'
        };
        let text = format!("{sql}: {:?} {:?}, SQLite: {theirs:?}", o.errors, o.notes);
        assert!(ours == verdict && (verdict == 'n' || (theirs == Ok(vec![])) == (verdict == 's')), "{text}");
    }
}

/// All pairs of these parameters, alone and after a column: the same ones are accepted as by SQLite.
#[test]
fn all_definitions() {
    let list = "a|A|b text|\"c\"\"d\"|\"c\"d\"|[e f]|[e]]f]|'g''h' x|`i``j`|docid|rowid|f|\"f\"|''|é|1|-|a.b|__langid|content|langid\
        |prefix=1|prefix=12|prefix='12, 3'|prefix='1,'|prefix=',1'|prefix='1 , 2'|prefix='1,2'|prefix='1,,2'|prefix=''|prefix='0'\
        |prefix=\"0,3\"|prefix=10000000|prefix=10000001|prefix=2147483648|prefix='2147483648,1'|prefix='1 x'|prefix='1x2'|prefix=x|prefix='1,1'\
        |tokenize=simple|tokenize=SIMPLE|tokenize='simple'|tokenize simple|tokenize|tokenize(porter)|tokenize = porter|TOKENIZE=porter\
        |tokenize=porter x|tokenize=simple '' 'ab'|tokenize=simple a|tokenize=simple 'é'|tokenize=simple x é|tokenize=unicode61\
        |tokenize=unicode61 \"tokenchars=.\"|tokenize=unicode61 tokenchars=.|tokenize=unicode61 \"separators=a\" x|tokenize=unicode61 \"remove_diacritics=1\"\
        |tokenize=unicode61 \"remove_diacritics=3\"|tokenize=icu|tokenize=|tokenize='por''ter'|tokenize=[porter]|tokenizer=porter|tokenize porter=1\
        |content=''|content=|content=f_content|content=other|content=nothing|content=\"other\"|Content='other'|content =other\
        |languageid=l|languageid=a|languageid=''|languageid=\"a b\"|languageid=docid|languageid=content\
        |order=asc|order=DESC|order='desc'|order=x|order=|order= desc|matchinfo=fts3|matchinfo=fts4|matchinfo='FTS3'|matchinfo=\
        |notindexed=a|notindexed=b|notindexed=c|notindexed='A'|notindexed=|notindexed=content|compress=x|uncompress=x|unknown=1|=1|a=b| ";
    let list: Vec<&str> = list.split('|').collect();
    let step = if env("FTS_ROUNDS", 300) < 2000 { 11 } else { 1 };
    let all: Vec<bool> = (0..4 * list.len() * list.len())
        .into_par_iter()
        .step_by(step)
        .map(|i| {
            let (x, y) = (list[i / 4 / list.len()], list[i / 4 % list.len()]);
            let args = if i % 2 == 0 { format!("{x}, {y}") } else { format!("z, {x}, {y}") };
            let sql = format!("CREATE VIRTUAL TABLE f USING fts{}({args})", 3 + (i / 2) % 2);
            let t = Temp::new("definition");
            let c = Connection::open(&t.0).unwrap();
            c.execute_batch("CREATE TABLE other(a, b, l); INSERT INTO other VALUES ('one', 2, 0)").unwrap();
            let accepted = c.execute_batch(&sql).is_ok();
            let mut filled = false;
            if accepted {
                let columns = column_names(&c).iter().map(|n| n.replace("c\"d", "c\"\"d")).collect::<Vec<_>>();
                let values = columns.iter().map(|_| "'one-two x'").collect::<Vec<_>>().join(", ");
                let insert = format!("INSERT INTO f({}) VALUES ({values}), ({values})", columns.join(", "));
                let other = args.to_lowercase().contains("content") && args.contains('=');
                filled = c.execute_batch(if other { "INSERT INTO f(f) VALUES ('rebuild')" } else { &insert }).is_ok();
            } else {
                // An index that is there, but with this definition.
                c.execute_batch(
                    "CREATE VIRTUAL TABLE f USING fts4(z); INSERT INTO f VALUES ('x'); PRAGMA writable_schema = 1",
                )
                .unwrap();
                c.execute("UPDATE sqlite_schema SET sql = ? WHERE name = 'f'", [&sql]).unwrap();
            }
            drop(c);
            let ours = sqlite_parcheck::check_file(&t.0).unwrap();
            let theirs = sqlite_verdict(&t.0);
            let text = || format!("{sql}: {filled} {:?} {:?}, SQLite: {theirs:?}", ours.errors, ours.notes);
            let sound = ours.error_count == 0 && !ours.incomplete;
            assert!(sound == (accepted && theirs == Ok(vec![])), "{}", text());
            accepted
        })
        .collect();
    let accepted = all.iter().filter(|a| **a).count();
    eprintln!("{} definitions, {accepted} accepted by SQLite", all.len());
    assert!(accepted > 5_000 / step && all.len() - accepted > 10_000 / step);
}

/// Tables that only show something else.
#[test]
fn nothing_of_their_own() {
    let args = [
        "",
        "f",
        "main",
        "temp",
        "'main'",
        "other",
        "f, col",
        "f, ROW",
        "f, 'instance'",
        "f, x",
        "main, f",
        "main, f, row",
        "simple",
        "porter",
        "'porter'",
        "unicode61, 'separators=a'",
        "unicode61, x",
        "simple, '', 'a'",
        "a b",
        "temp, f",
    ];
    for module in ["dbstat", "fts4aux", "fts5vocab", "fts3tokenize"] {
        for args in args {
            let t = Temp::new("nothing");
            let c = Connection::open(&t.0).unwrap();
            c.execute_batch("CREATE VIRTUAL TABLE f USING fts4; CREATE VIRTUAL TABLE v USING fts4aux(f)").unwrap();
            let sql = format!("CREATE VIRTUAL TABLE v USING {module}({args})");
            c.execute_batch("PRAGMA writable_schema = 1").unwrap();
            c.execute("UPDATE sqlite_schema SET sql = ? WHERE name = 'v'", [&sql]).unwrap();
            drop(c);
            let ours = sqlite_parcheck::check_file(&t.0).unwrap();
            let theirs = sqlite_verdict(&t.0);
            assert!(ours.error_count == 0, "{sql}: {:?}", ours.errors);
            assert_eq!(!ours.incomplete, theirs == Ok(vec![]), "{sql}: {:?}, SQLite: {theirs:?}", ours.notes);
        }
    }
}
