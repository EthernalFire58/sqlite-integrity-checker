//! Full-text indexes: SQLite's own check decides what is right.
mod common;
use common::*;
use rayon::prelude::*;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, params};
use std::collections::{BTreeMap, BTreeSet};

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// The tests of all combinations try only a part of them, unless there is time for more.
fn step() -> usize {
    if env("FTS_ROUNDS", 300) < 2000 { 5 } else { 1 }
}

/// Every option of FTS5 that changes what is stored.
fn options(r: &mut Rng) -> String {
    let pick = |r: &mut Rng, list: &[&str]| list[r.below(list.len())].to_string();
    let mut o = vec![pick(r, &["a, b", "a", "a, b UNINDEXED, c", "\"x y\" unindexed, [b], 'c'"])];
    let content = r.below(7);
    let sizes = r.below(5) > 0;
    match content {
        0 => o.push("content=''".into()),
        1 if sizes => o.push("content='', contentless_delete=1".into()),
        2 if sizes => o.push("content='', contentless_delete=1, contentless_unindexed=1".into()),
        4 => o.push(pick(r, &["content=texts", "content='texts', content_rowid=number"])),
        3 => o.push(pick(r, &["locale=1", "content_rowid=id", "tokendata = 1"])),
        _ => {}
    }
    if !sizes {
        o.push("columnsize=0".into());
    }
    o.extend(match r.below(3) {
        0 => Some(pick(r, &["detail=none", "detail='n'", "Detail = NONE"])),
        1 => Some(pick(r, &["detail=columns", "d=col"])),
        _ => pick(r, &["", "detail=full"]).split_off(0).into(),
    });
    if r.below(3) == 0 {
        o.push(pick(r, &["prefix=1", "prefix='2 3'", "prefix = '1,2, 7'", "pre='3', prefix='1'"]));
    }
    if r.below(2) == 0 {
        o.push(pick(
            r,
            &[
                "tokenize=porter",
                "tokenize = 'porter ascii'",
                "tokenize=\"ascii tokenchars '-.'\"",
                "tokenize='trigram'",
                "tokenize='trigram case_sensitive 1'",
                "tokenize=\"unicode61 remove_diacritics 2 tokenchars '_' separators 'x'\"",
                "tokenize=\"unicode61 categories 'L* N* Co S*'\"",
            ],
        ));
    }
    o.retain(|x| !x.is_empty());
    o.join(", ")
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
    }
    out
}

/// A database with one full-text index `f`, after a random history.
fn index(seed: u64) -> (String, Vec<u8>) {
    let mut r = Rng(seed);
    let r = &mut r;
    let t = Temp::new("fts5");
    let c = Connection::open(&t.0).unwrap();
    let encoding = ["UTF-8", "UTF-8", "UTF-16le", "UTF-16be"][r.below(4)];
    let page = [512, 1024, 4096][r.below(3)];
    c.execute_batch(&format!(
        "PRAGMA encoding = '{encoding}'; PRAGMA page_size = {page}; PRAGMA synchronous = OFF; PRAGMA journal_mode = OFF"
    ))
    .unwrap();
    let options = options(r);
    let sql = format!("CREATE VIRTUAL TABLE f USING fts5({options})");
    c.execute_batch(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let set = |k: &str, v: usize| c.execute(&format!("INSERT INTO f(f, rank) VALUES ('{k}', {v})"), []);
    set("pgsz", [32, 50, 100, 300, 1000, 4050][r.below(6)]).unwrap();
    set("automerge", [0, 1, 2, 4, 8][r.below(5)]).unwrap();
    let _ = set("deletemerge", r.below(100));
    let secure = r.below(3) == 0 && set("secure-delete", 1).is_ok();
    set("hashsize", 1 << (6 + r.below(10))).unwrap();
    let cols = c.prepare("SELECT * FROM f").unwrap().column_count();
    let outside = options.contains("texts");
    if outside {
        c.execute_batch(&format!("CREATE TABLE texts(number INTEGER PRIMARY KEY, {})", column_names(&c))).unwrap();
    }
    let removes = !outside && !options.contains("content=''") || options.contains("contentless_delete");
    let (rows, common) = ([0, 1, 5, 40, 200][r.below(5)], 1 + r.below(4));
    let marks = vec!["?"; cols].join(", ");
    c.execute_batch("BEGIN").unwrap();
    for i in 0..rows {
        let id = match r.below(30) {
            0 => r.bits() as i64,
            _ => (i * 2) as i64,
        };
        let values: Vec<rusqlite::types::Value> = (0..cols)
            .map(|_| match r.below(20) {
                0 => rusqlite::types::Value::Null,
                1 => (r.bits() as i64 >> r.below(64)).into(),
                2 => (r.below(1000) as f64 / 8.0).into(),
                3 => rusqlite::types::Value::Blob(words(r, common).into_bytes()),
                _ => words(r, common).into(),
            })
            .collect();
        // Half a character is not the same for every version of SQLite.
        let values: Vec<_> = values
            .into_iter()
            .map(|v| match v {
                rusqlite::types::Value::Blob(b) if b.len() % 2 == 1 => rusqlite::types::Value::Null,
                v => v,
            })
            .collect();
        let how = if removes { "INSERT OR REPLACE" } else { "INSERT OR IGNORE" };
        let all: Vec<_> = std::iter::once(rusqlite::types::Value::from(id)).chain(values).collect();
        if outside {
            c.execute(&format!("INSERT INTO texts VALUES (?, {marks})"), rusqlite::params_from_iter(&all)).unwrap();
        }
        let r1 = c.execute(
            &format!("{how} INTO f(rowid, {}) VALUES (?, {marks})", column_names(&c)),
            rusqlite::params_from_iter(&all),
        );
        r1.unwrap_or_else(|e| panic!("{sql}: {e}"));
        let done = match r.below(60) {
            0..12 if removes => c.execute("DELETE FROM f WHERE rowid = ?", [r.below(i + 1) as i64 * 2]).map(|_| ()),
            12..15 => c.execute_batch("COMMIT; BEGIN"),
            15 => c.execute_batch("INSERT INTO f(f) VALUES ('optimize')"),
            16..18 => set("merge", 1 + r.below(30)).map(|_| ()),
            18 if secure => set("secure-delete", r.below(2)).map(|_| ()),
            _ => Ok(()),
        };
        done.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    c.execute_batch("COMMIT").unwrap();
    drop(c);
    (format!("{encoding}, {sql}, seed {seed}"), std::fs::read(&t.0).unwrap())
}

fn column_names(c: &Connection) -> String {
    let names = c.prepare("SELECT * FROM f").unwrap();
    names.column_names().map(|n| format!("\"{n}\"")).collect::<Vec<_>>().join(", ")
}

/// Whether SQLite does not find something in the index that it sees when it reads all of it, or cannot write to it, or
/// ruins it when it does. `rows` are those that are said to be damaged.
fn unusable(p: &std::path::Path, rows: &[i64]) -> Option<String> {
    let c = Connection::open(p).unwrap();
    type Found = BTreeSet<(i64, String, i64)>;
    // SQLite keeps some of the index in memory, and does not notice changes in the same connection.
    let look = |whole: bool| -> rusqlite::Result<Option<String>> {
        let c = Connection::open(p)?;
        c.execute_batch("CREATE VIRTUAL TABLE temp.v USING fts5vocab(main, f, instance)")?;
        let place = |r: &rusqlite::Row| -> rusqlite::Result<(i64, String, i64)> {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(2)?.unwrap_or(-1),
            ))
        };
        let mut words: BTreeMap<Vec<u8>, Found> = BTreeMap::new();
        let mut s = c.prepare("SELECT doc, col, offset, term FROM v")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let word = r.get_ref(3)?.as_bytes_or_null().unwrap().unwrap_or_default().to_vec();
            if !words.entry(word).or_default().insert(place(r)?) {
                return Ok(Some("a word is there twice".into()));
            }
        }
        // After a part of a merge, there may be only prefixes. SQLite takes the first one for a word when it reads all of
        // the index, but then stops, and does not find it when it looks for it.
        if !whole && words.len() == 1 {
            return Ok(None);
        }
        let mut s = c.prepare("SELECT doc, col, offset FROM v WHERE term = ?")?;
        for (word, all) in &words {
            let found = s.query_map([ValueRef::Text(word)], place)?.collect::<Result<Found, _>>()?;
            if found != *all {
                return Ok(Some(format!("{word:x?} is not found everywhere")));
            }
        }
        // The same for the indexes of prefixes. Those can still have rows that were deleted, which SQLite looks up in the
        // content then.
        let sql: String = c.query_row("SELECT lower(sql) FROM sqlite_schema WHERE name = 'f'", [], |r| r.get(0))?;
        let mut s = c.prepare("SELECT rowid FROM f WHERE f MATCH ?")?;
        // Others could mean something else to the tokenizer.
        let simple = |w: &str| w.chars().all(|c| c.is_alphanumeric() && c != '\u{fffd}');
        let mut at_place = BTreeMap::new();
        for (word, places) in &words {
            let word = String::from_utf8_lossy(word);
            at_place.extend(places.iter().filter(|p| p.2 >= 0).map(|(doc, col, at)| ((*doc, col, *at), word.clone())));
        }
        let plain = whole && !sql.contains("porter") && !sql.contains("trigram") && !sql.contains("separators");
        for part in sql.split("pre").skip(1).filter(|_| plain) {
            let list = part.split_once('=').map_or("", |p| p.1);
            let list: String =
                list.chars().take_while(|c| "0123456789 ,'".contains(*c)).filter(|c| *c != '\'').collect();
            for n in list.split([' ', ',']).filter_map(|n| n.parse::<usize>().ok()) {
                let mut queries: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
                for (word, places) in &words {
                    let start: String = String::from_utf8_lossy(word).chars().take(n).collect();
                    if start.chars().count() < n || !simple(&start) {
                        continue;
                    }
                    for (doc, col, at) in places {
                        let mut add = |q: String| queries.entry(q).or_default().insert(*doc);
                        add(format!("\"{start}\" *"));
                        if !col.is_empty() {
                            add(format!("\"{col}\" : \"{start}\" *"));
                        }
                        // Also where in the column it is.
                        if *at == 0 {
                            add(format!("\"{col}\" : ^ \"{start}\" *"));
                        } else if let Some(before) = at_place.get(&(*doc, col, at - 1)).filter(|b| simple(b)) {
                            add(format!("\"{col}\" : \"{before} {start}\" *"));
                        }
                    }
                }
                for (query, all) in queries {
                    let found = s.query_map([&query], |r| r.get(0))?.collect::<Result<BTreeSet<i64>, _>>()?;
                    if found != all {
                        return Ok(Some(format!("{query} finds {found:?} and not {all:?}")));
                    }
                }
            }
        }
        Ok(None)
    };
    let look = |whole| look(whole).unwrap_or_else(|e| Some(e.to_string()));
    if let Some(found) = look(true) {
        return Some(found);
    }
    if let Err(e) = trouble(p)
        && !e.contains("table does not support scanning")
    {
        return Some(e);
    }
    // Each segment alone. In others there can be a newer version of what is not found, or that it is deleted.
    let segments: Vec<(i64, i64, i64)> = c
        .prepare(
            "SELECT id >> 37 AS segment, min(id & 0x7fffffff), max(id & 0x7fffffff) FROM f_data
             WHERE id > 1 << 37 AND id < 1 << 53 AND id >> 31 & 63 = 0 GROUP BY 1",
        )
        .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect())
        .unwrap();
    for (segment, first, last) in segments {
        let old: Vec<u8> =
            c.query_row("SELECT CAST(block AS BLOB) FROM f_data WHERE id = 10", [], |r| r.get(0)).unwrap();
        let number = |n: i64| [0x80 | (n >> 14) as u8, 0x80 | (n >> 7) as u8, n as u8 & 0x7f];
        let new = [&old[..4], &[1, 1, 0, 0, 1], &number(segment), &number(first), &number(last)].concat();
        c.execute("UPDATE f_data SET block = ? WHERE id = 10", [&new]).unwrap();
        // The indexes of prefixes may be incomplete if this is a part of a merge.
        let found = look(false);
        c.execute("UPDATE f_data SET block = ? WHERE id = 10", [&old]).unwrap();
        if let Some(e) = found {
            return Some(format!("in segment {segment}: {e}"));
        }
    }
    // Rows that are deleted go to lists of their own if there is no content.
    let ids: Vec<i64> = c
        .prepare("SELECT id FROM f_docsize")
        .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect())
        .unwrap_or_default();
    c.execute_batch("BEGIN").unwrap();
    for id in ids {
        if let Err(e) = c.execute("DELETE FROM f WHERE rowid = ?", [id])
            && e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt)
        {
            return Some(format!("row {id} cannot be deleted: {e}"));
        }
    }
    c.execute_batch("ROLLBACK").unwrap();
    // Differences in two rows may cancel each other out in the checksum of SQLite's check. Not without one of the rows.
    if c.prepare("SELECT 1 FROM f_content").is_ok() {
        for id in rows {
            c.execute_batch("BEGIN").unwrap();
            let found = c
                .execute("DELETE FROM f WHERE rowid = ?", [id])
                .and_then(|_| c.execute_batch("INSERT INTO f(f) VALUES ('integrity-check')"));
            c.execute_batch("ROLLBACK").unwrap();
            if let Err(e) = found
                && e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseCorrupt)
            {
                return Some(format!("SQLite finds damage without row {id}: {e}"));
            }
        }
    }
    // Makes the index again from the text.
    if c.prepare("SELECT 1 FROM f_content").is_ok() {
        let before = all_entries(p);
        // Not possible if only a part of the text is there.
        if c.execute_batch("INSERT INTO f(f) VALUES ('rebuild')").is_ok() && all_entries(p) != before {
            return Some("the index did not have the words of the text".into());
        }
    }
    // Writes the whole index anew.
    let merge = "INSERT INTO f(rowid) VALUES (987654321); INSERT INTO f(f) VALUES ('optimize')";
    let merge = c.execute_batch(merge).err().map(|e| e.to_string());
    merge.or_else(|| sqlite_verdict(p).map_or_else(Some, |e| e.first().cloned()))
}

fn number(data: &[u8], at: &mut usize) -> usize {
    let mut n = 0;
    loop {
        // SQLite has zeros after the end.
        let b = data.get(*at).copied().unwrap_or(0);
        *at += 1;
        n = n << 7 | usize::from(b & 0x7f);
        if b < 0x80 {
            return n;
        }
    }
}

/// The first page of each segment, from the list of these.
fn first_pages(list: &[u8]) -> BTreeMap<i64, i64> {
    let newer = list[4..].starts_with(&[0xff, 0, 0, 1]);
    let mut at = if newer { 8 } else { 4 };
    let mut next = || number(list, &mut at);
    let (levels, _, _) = (next(), next(), next());
    let mut pages = BTreeMap::new();
    for _ in 0..levels {
        let _ = next();
        for _ in 0..next() {
            // Its number and its first page. The last page follows, and in the newer format five other numbers.
            pages.insert(next() as i64, next() as i64);
            (0..if newer { 6 } else { 1 }).for_each(|_| _ = next());
        }
    }
    pages
}

/// A word and a row, and where the word is in it.
type AllEntries = BTreeMap<(Vec<u8>, i64), Vec<u8>>;

/// All words, and those of the indexes of prefixes, with the rows that have them and where. Written for this test, in the
/// simplest way, and only for indexes that can be read at all.
fn all_entries(p: &std::path::Path) -> Option<AllEntries> {
    let c = Connection::open(p).unwrap();
    let block = |id: i64| -> Option<Vec<u8>> {
        c.query_row("SELECT CAST(block AS BLOB) FROM f_data WHERE id = ?", [id], |r| r.get(0)).ok()
    };
    let sql: String = c.query_row("SELECT lower(sql) FROM sqlite_schema WHERE name = 'f'", [], |r| r.get(0)).unwrap();
    let none = ["detail=none", "detail='n'", "detail = none"].iter().any(|d| sql.contains(d));
    let list = block(10)?;
    let newer = list[4..].starts_with(&[0xff, 0, 0, 1]);
    let mut at = if newer { 8 } else { 4 };
    let mut next = || number(&list, &mut at);
    let (levels, _, _) = (next(), next(), next());
    let mut segments = vec![];
    for _ in 0..levels {
        let _ = next();
        let mut level = vec![];
        for _ in 0..next() {
            level.push((next() as i64, next() as i64, next() as i64));
            (0..if newer { 5 } else { 0 }).for_each(|_| _ = next());
        }
        // The last one of a level is the newest.
        segments.extend(level.into_iter().rev());
    }
    let mut all = BTreeMap::new();
    // A segment without any words has page 0 only, which does not exist.
    for (id, first, last) in segments.into_iter().filter(|s| s.2 > 0) {
        // The contents of all pages in a row, and where the words and the complete row numbers are in them.
        let (mut data, mut words, mut rows) = (vec![], BTreeMap::new(), BTreeSet::new());
        for no in first..=last {
            let page = block((id << 37) + no)?;
            let end = usize::from(page[2]) << 8 | usize::from(page[3]);
            let row = usize::from(page[0]) << 8 | usize::from(page[1]);
            let start = data.len();
            if row > 0 {
                rows.insert(start + row.checked_sub(4)?);
            }
            data.extend_from_slice(page.get(4..end)?);
            let (mut at, mut place) = (end, 0);
            while at < page.len() {
                let first = place == 0;
                place += number(&page, &mut at);
                words.insert(start + place.checked_sub(4)?, first);
            }
        }
        let (mut at, mut word) = (0, vec![]);
        while at < data.len() {
            if let Some(first) = words.get(&at) {
                let keep = if *first { 0 } else { number(&data, &mut at) };
                let n = number(&data, &mut at);
                word.truncate(keep);
                word.extend_from_slice(data.get(at..at + n)?);
                at += n;
                rows.insert(at);
            }
            let mut row = 0;
            while at < data.len() && !words.contains_key(&at) {
                let complete = rows.contains(&at);
                let mut n = 0u64;
                for i in 0..9 {
                    let b = *data.get(at)?;
                    at += 1;
                    n = if i == 8 { n << 8 | u64::from(b) } else { n << 7 | u64::from(b & 0x7f) };
                    if b < 0x80 {
                        break;
                    }
                }
                row = if complete { n as i64 } else { i64::wrapping_add(row, n as i64) };
                let zero = |at: usize| data.get(at) == Some(&0) && !words.contains_key(&at) && !rows.contains(&at);
                let places = if none {
                    // One zero is for a deleted row, two are for one that came after that.
                    let zeros = if !zero(at) { 0 } else { 1 + usize::from(zero(at + 1)) };
                    at += zeros;
                    if zeros == 1 { vec![] } else { vec![1] }
                } else {
                    let n = number(&data, &mut at) / 2;
                    at += n;
                    data.get(at - n..at)?.to_vec()
                };
                all.entry((word.clone(), row)).or_insert(places);
            }
        }
    }
    all.retain(|_, places: &mut Vec<u8>| !places.is_empty());
    Some(all)
}

/// The words that begin on a page. `None` if they cannot be read.
fn words_of(page: &[u8]) -> Option<Vec<Vec<u8>>> {
    let number = |at: &mut usize| number(page, at);
    let (mut at, mut word, mut place) = (usize::from(page[2]) << 8 | usize::from(page[3]), vec![], 0);
    let mut all: Vec<Vec<u8>> = vec![];
    while at < page.len() {
        place += number(&mut at);
        let mut from = place;
        let keep = if all.is_empty() { 0 } else { number(&mut from) };
        let n = number(&mut from);
        word.truncate(keep);
        word.extend_from_slice(page.get(from..from + n)?);
        all.push(word.clone());
    }
    Some(all)
}

/// Whether a segment does not begin with a word, or an entry of `_idx` is not between the words of its page and those
/// before it, or is missing. Words that have been deleted may be all that a search overlooks then.
fn wrong_entries(p: &std::path::Path) -> bool {
    let c = Connection::open(p).unwrap();
    let mut s = c
        .prepare(
            "SELECT d.id >> 37, CAST(block AS BLOB), CAST(term AS BLOB), id & 0x7fffffff FROM f_data d
             LEFT JOIN f_idx i ON segid = id >> 37 AND pgno / 2 = id & 0x7fffffff
             WHERE id > 1 << 37 AND id < 1 << 53 AND id >> 31 & 63 = 0 ORDER BY id",
        )
        .unwrap();
    let mut rows = s.query([]).unwrap();
    let list: Vec<u8> = c.query_row("SELECT CAST(block AS BLOB) FROM f_data WHERE id = 10", [], |r| r.get(0)).unwrap();
    let first = first_pages(&list);
    let mut before: (i64, Option<Vec<u8>>) = (0, None);
    while let Some(r) = rows.next().unwrap() {
        let (segment, page, key): (i64, Vec<u8>, Option<Vec<u8>>) =
            (r.get(0).unwrap(), r.get(1).unwrap(), r.get(2).unwrap());
        // Others are left over from a merge.
        if first.get(&segment).is_none_or(|f| r.get::<_, i64>(3).unwrap() < *f) {
            continue;
        }
        if segment != before.0 {
            // Every segment begins with a word, right after the four bytes at the start of the page. In SQLite's source
            // code, this is an assertion.
            let end = usize::from(page[2]) << 8 | usize::from(page[3]);
            if page.len() > 4 && page.get(end) != Some(&4) {
                return true;
            }
            before = (segment, None);
        }
        let Some(words) = words_of(&page) else { return true };
        let Some(last) = words.last() else { continue };
        let Some(key) = key else { return true };
        if before.1.is_some_and(|w| w >= key) {
            return true;
        }
        before.1 = Some(last.clone());
    }
    false
}

/// Whether a page ends right after the number of a row. SQLite always writes the length of its list to the same page (in
/// `fts5FlushOneHash` and `fts5IndexMergeLevel`). If it is gone, SQLite reads a zero behind the page, and takes the
/// row for one without words.
fn cut_row(p: &std::path::Path) -> bool {
    let c = Connection::open(p).unwrap();
    let sql: String = c.query_row("SELECT lower(sql) FROM sqlite_schema WHERE name = 'f'", [], |r| r.get(0)).unwrap();
    if sql.contains("none") {
        return false;
    }
    let pages = "SELECT CAST(block AS BLOB) FROM f_data WHERE id > 1 << 37 AND id < 1 << 53 AND id >> 31 & 63 = 0";
    let mut s = c.prepare(pages).unwrap();
    let pages: Vec<Vec<u8>> = s.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
    pages.iter().any(|page| {
        let (mut at, end) =
            (usize::from(page[0]) << 8 | usize::from(page[1]), usize::from(page[2]) << 8 | usize::from(page[3]));
        // Only pages without a new word, as all rows follow each other there.
        if at < 4 || end != page.len() {
            return false;
        }
        while at < end {
            let length = page[at..end].iter().take(9).take_while(|b| **b >= 0x80).count() + 1;
            at += length.min(9);
            if at >= end {
                return true;
            }
            at += number(page, &mut at) / 2;
        }
        false
    })
}

/// Whether a page with deleted rows is missing. SQLite reads it when it looks for a row that belongs there, or makes
/// these pages anew because they are full.
fn lost_list(p: &std::path::Path, errors: &[String]) -> bool {
    let c = Connection::open(p).unwrap();
    let lost = |e: &String| {
        let id: Option<i64> = e
            .strip_prefix("f: row ")
            .and_then(|e| e.strip_suffix(" is missing from its table _data"))
            .and_then(|n| n.parse().ok());
        id.is_some_and(|id| {
            let there = "SELECT EXISTS (SELECT 1 FROM f_data WHERE id = ?)";
            let there = |id: i64| c.query_row(there, [id], |r| r.get::<_, bool>(0)).unwrap();
            id >= 1 << 53 && !there(id) && there((id - (1 << 53)) >> 37 << 37 | 1)
        })
    };
    errors.iter().all(lost)
}

#[derive(Default, Debug)]
struct Count {
    sound: usize,
    damaged: usize,
    unsure: usize,
    /// Damage that SQLite's check does not see, but that has consequences.
    better: usize,
    /// Only without consequences for now.
    hidden: usize,
}

fn compare(what: &str, b: &[u8], n: &mut Count) {
    let t = Temp::new("compare");
    std::fs::write(&t.0, b).unwrap();
    let ours = sqlite_parcheck::check_file(&t.0);
    let theirs = sqlite_verdict(&t.0);
    let show = || format!("{what}\n  here: {:?}\n  SQLite: {theirs:?}", ours.as_ref().map(|o| (&o.errors, &o.notes)));
    match (&ours, theirs == Ok(vec![])) {
        (Ok(o), true) if o.error_count > 0 => {
            let wrong = wrong_entries(&t.0) || lost_list(&t.0, &o.errors) || cut_row(&t.0);
            // This changes the file.
            let rows: Vec<i64> = o.errors.iter().filter_map(|e| e.rsplit_once(" row ")?.1.parse().ok()).collect();
            if unusable(&t.0, &rows).is_some() {
                n.better += 1;
            } else {
                if let (false, Ok(dir)) = (wrong, std::env::var("FUZZ_KEEP")) {
                    std::fs::write(format!("{dir}/fts5.db"), b).unwrap();
                }
                assert!(wrong, "{}", show());
                n.hidden += 1;
            }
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
    }
}

#[test]
fn sound_indexes() {
    let rounds = env("FTS_ROUNDS", 300);
    let n: Vec<Count> = (0..rounds)
        .into_par_iter()
        .map(|i| {
            let (what, b) = index(env("FUZZ_SEED", 1) << 32 | i);
            let mut n = Count::default();
            compare(&what, &b, &mut n);
            assert!(n.sound == 1, "{what}: {n:?}");
            if i % 4 == 0 {
                let t = Temp::new("usable");
                std::fs::write(&t.0, &b).unwrap();
                let ids = |c: Connection| {
                    let mut s = c.prepare("SELECT id FROM f_docsize ORDER BY random() LIMIT 5")?;
                    s.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<Vec<i64>>>()
                };
                let ids = ids(Connection::open(&t.0).unwrap()).unwrap_or_default();
                assert_eq!((wrong_entries(&t.0), unusable(&t.0, &ids)), (false, None), "{what}");
            }
            n
        })
        .collect();
    println!("{:?}", total(n));
}

/// Changes something in one of the tables behind the index.
fn damage(b: &[u8], r: &mut Rng) -> Option<(String, Vec<u8>)> {
    let t = Temp::new("damage");
    std::fs::write(&t.0, b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch("PRAGMA writable_schema = 1; PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF").unwrap();
    let ids = |table: &str| -> Vec<i64> {
        let mut s = c.prepare(&format!("SELECT id FROM {table}")).unwrap();
        s.query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    };
    // A changed byte, or a changed number in the middle of the data of a row.
    let change = |r: &mut Rng, table: &str, column: &str, id: i64| -> Option<String> {
        let sql = format!("SELECT CAST({column} AS BLOB), typeof({column}) FROM {table} WHERE id = ?");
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
        c.execute(&format!("UPDATE {table} SET {column} = {as_text} WHERE id = ?"), params![*data, id]).unwrap();
        Some(format!("{table} {id}: byte {at} was {old}"))
    };
    let has = |name: &str| c.prepare(&format!("SELECT * FROM {name}")).is_ok();
    let any = |r: &mut Rng, ids: &[i64]| if ids.is_empty() { None } else { Some(ids[r.below(ids.len())]) };
    let run = |sql: String| c.execute(&sql, []).ok().filter(|n| *n > 0).map(|_| sql);
    let what = match r.below(20) {
        0..9 => {
            let id = any(r, &ids("f_data"))?;
            change(r, "f_data", "block", id)?
        }
        9 => {
            let id = any(r, &ids("f_data"))?;
            run(format!("DELETE FROM f_data WHERE id = {id}"))?
        }
        10 => {
            let (a, b) = (any(r, &ids("f_data"))?, any(r, &ids("f_data"))?);
            run(format!("UPDATE f_data SET block = (SELECT block FROM f_data WHERE id = {a}) WHERE id = {b}"))?
        }
        11 => {
            let id = any(r, &ids("f_data"))?;
            let new =
                ["NULL", "5", "'x'", "x''", "zeroblob(4)", "substr(block, 1, length(block) / 2)", "block || x'00'"];
            run(format!("UPDATE f_data SET block = {} WHERE id = {id}", new[r.below(new.len())]))?
        }
        12..14 => {
            let row = format!("(segid, term) IN (SELECT segid, term FROM f_idx LIMIT 1 OFFSET {})", r.below(20));
            let new = [
                "pgno = pgno + 2",
                "pgno = pgno - 2",
                "pgno = pgno + 1 - 2 * (pgno & 1)",
                "pgno = NULL",
                "pgno = CAST(pgno AS TEXT)",
                "segid = segid + 1",
                "term = CAST(term || 'a' AS BLOB)",
                "term = CAST(substr(term, 1, length(term) - 1) AS BLOB)",
                "term = x''",
                "term = NULL",
                "term = CAST(term AS TEXT)",
                "term = 7",
            ];
            run(format!("UPDATE f_idx SET {} WHERE {row}", new[r.below(new.len())]))?
        }
        14 => run(format!(
            "DELETE FROM f_idx WHERE (segid, term) IN (SELECT segid, term FROM f_idx LIMIT 1 OFFSET {})",
            r.below(20)
        ))?,
        15 => {
            let new =
                ["DELETE FROM f_config", "UPDATE f_config SET v = 5", "UPDATE f_config SET v = 3 WHERE k = 'version'"];
            run(new[r.below(3)].into())?
        }
        16 | 17 if has("f_content") => {
            let id = any(r, &ids("f_content"))?;
            match r.below(4) {
                0 => run(format!("DELETE FROM f_content WHERE id = {id}"))?,
                1 => run(format!("UPDATE f_content SET id = {} WHERE id = {id}", r.bits() as i64))?,
                2 => {
                    let new = ["NULL", "1", "1.5", "'be a'", "upper(c0)", "c0 || ' a'", "CAST(c0 AS BLOB)"];
                    run(format!("UPDATE f_content SET c0 = {} WHERE id = {id}", new[r.below(new.len())])).or(None)?
                }
                _ if c.prepare("SELECT c0 FROM f_content").is_ok() => change(r, "f_content", "c0", id)?,
                _ => return None,
            }
        }
        _ if has("f_docsize") => {
            let id = any(r, &ids("f_docsize"))?;
            match r.below(4) {
                0 => run(format!("DELETE FROM f_docsize WHERE id = {id}"))?,
                1 => run(format!("UPDATE f_docsize SET id = {} WHERE id = {id}", r.bits() as i64))?,
                2 => {
                    let new = ["NULL", "7", "'7'", "x''", "sz || x'01'"];
                    run(format!("UPDATE f_docsize SET sz = {} WHERE id = {id}", new[r.below(new.len())]))?
                }
                _ => change(r, "f_docsize", "sz", id)?,
            }
        }
        _ => return None,
    };
    drop(c);
    Some((what, std::fs::read(&t.0).unwrap()))
}

#[test]
fn damaged_indexes() {
    let rounds = env("FTS_ROUNDS", 300);
    let n: Vec<Count> = (0..rounds)
        .into_par_iter()
        .map(|i| {
            let seed = env("FUZZ_SEED", 1) << 32 | i;
            let (what, b) = index(seed);
            let (mut r, mut n) = (Rng(!seed), Count::default());
            for _ in 0..20 {
                if let Some((how, b)) = damage(&b, &mut r) {
                    compare(&format!("{what}: {how}"), &b, &mut n);
                }
            }
            n
        })
        .collect();
    let n = total(n);
    println!("{n:?}");
    assert!(n.damaged > n.sound && n.sound > 0, "{n:?}");
}

/// Every character, and every tokenizer, are in the tests of src/words.rs. These are the errors people will see.
#[test]
fn errors_name_the_rows() {
    let t = Temp::new("rows");
    let make = |sql: &str, damage: &str| {
        let _ = std::fs::remove_file(&t.0);
        let c = Connection::open(&t.0).unwrap();
        c.execute_batch(sql).unwrap();
        c.execute_batch(damage).unwrap();
        drop(c);
        let ours = sqlite_parcheck::check_file(&t.0).unwrap();
        assert_eq!(sqlite_verdict(&t.0) == Ok(vec![]), ours.error_count == 0, "{damage}: {:?}", ours.errors);
        ours
    };
    let sql = "CREATE VIRTUAL TABLE f USING fts5(a, b);
        INSERT INTO f(rowid, a, b) VALUES (3, 'one two', 'three'), (5, 'four', 'five'), (-8, 'six', NULL);";
    let o = make(sql, "");
    assert!(o.errors.is_empty() && !o.incomplete && o.notes.is_empty(), "{:?} {:?}", o.errors, o.notes);
    let all = [
        ("UPDATE f_content SET c0 = 'one too' WHERE id = 3", "3"),
        ("UPDATE f_content SET c1 = 'six' WHERE id = -8", "-8"),
        ("DELETE FROM f_content WHERE id = 5", "5"),
        ("INSERT INTO f_content VALUES (77, 'new', NULL); INSERT INTO f_docsize SELECT 77, x'0100'", "77"),
    ];
    for (damage, row) in all {
        let o = make(sql, damage);
        let named = |n: &str| o.errors.iter().any(|e| e.split([' ', ':', ',']).any(|w| w == n));
        assert!(named(row), "{damage}: {:?}", o.errors);
        let of_rows = o.errors.iter().filter(|e| e.contains(" row ")).all(|e| e.ends_with(&format!(" row {row}")));
        assert!(of_rows, "{damage}: {:?}", o.errors);
    }
    // What an application defines can be accepted, but not what SQLite refuses.
    for (tokenizer, code) in [("mine", 0), ("ascii nothing 1", 2), ("trigram nothing 1", 2)] {
        let sql = format!(
            "CREATE VIRTUAL TABLE f USING fts5(a); INSERT INTO f VALUES ('b'); PRAGMA writable_schema = 1;
             UPDATE sqlite_schema SET sql = 'CREATE VIRTUAL TABLE f USING fts5(a, tokenize=''{tokenizer}'')'
             WHERE name = 'f'"
        );
        let _ = std::fs::remove_file(&t.0);
        Connection::open(&t.0).unwrap().execute_batch(&sql).unwrap();
        assert!(sqlite_verdict(&t.0) != Ok(vec![]));
        let program = std::process::Command::new(env!("CARGO_BIN_EXE_sqlite-parcheck")).arg("-a").arg(&t.0).output();
        let program = program.unwrap();
        let out = String::from_utf8_lossy(&program.stdout);
        assert!(program.status.code() == Some(code) && out.contains(" was not c"), "{tokenizer}: {out}");
    }
    // Only so many rows are named.
    for (n, last) in
        [(100, " row "), (101, "the same goes for 1 other rows"), (250, "the same goes for 150 other rows")]
    {
        let rows = "WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)";
        let sql =
            format!("CREATE VIRTUAL TABLE f USING fts5(a); {rows} INSERT INTO f(rowid, a) SELECT i, 'w' || i FROM n");
        let o = make(&sql, &format!("UPDATE f_content SET c0 = c0 || 'x' WHERE id <= {n}"));
        assert!(o.errors.len() == n.min(101) && o.errors.last().unwrap().contains(last), "{n}: {:?}", o.errors);
    }
    let o = make(sql, "UPDATE f_docsize SET sz = x'0301' WHERE id = 3");
    let sizes = |o: &sqlite_parcheck::Outcome| {
        o.errors.iter().any(|e| e == "f: the numbers of words do not suit the text of row 3") && o.errors.len() == 1
    };
    assert!(
        sizes(&o) && o.notes.len() == 1 && o.notes[0].contains("VALUES('rebuild')"),
        "{:?} {:?}",
        o.errors,
        o.notes
    );
    // There is nothing to make it from.
    let damage = "UPDATE f_data SET block = substr(block, 1, 9) WHERE id > 1 << 37";
    let o = make(&sql.replace("(a, b)", "(a, b, content='')"), damage);
    assert!(o.error_count > 0 && o.notes.is_empty(), "{:?} {:?}", o.errors, o.notes);
    // SQLite looks on the first page of a segment if nothing says where a word is.
    let o = make(sql, "DELETE FROM f_idx");
    assert!(o.errors.is_empty() && !o.incomplete, "{:?} {:?}", o.errors, o.notes);
    // Numbers that newer versions of SQLite write differently.
    for (number, unsure) in
        [("1e300", true), ("1e-7", true), ("0.12345678901234567", true), ("0.5", false), ("0.0", false)]
    {
        let o = make(&format!("CREATE VIRTUAL TABLE f USING fts5(a); INSERT INTO f VALUES ({number})"), "");
        assert!(o.incomplete == unsure && o.errors.is_empty(), "{number}: {:?} {:?}", o.errors, o.notes);
    }
    // SQLite cannot check its own index then either, as it would read a column that does not exist.
    let o = make("CREATE VIRTUAL TABLE f USING fts5(a, content_rowid = k)", "");
    assert!(o.error_count == 1 && o.errors[0].contains("content_rowid=k"), "{:?}", o.errors);
}

/// SQLite keeps lists of deleted rows only for tables without text, where nothing shows whether they are read correctly.
/// But it also uses them if such an index is put into a table with the text of the other rows.
#[test]
fn lists_of_deleted_rows() {
    let rounds = env("FTS_ROUNDS", 300) / 3;
    let all: Vec<(Count, usize)> = (0..rounds)
        .into_par_iter()
        .map(|i| {
            let mut r = Rng(env("FUZZ_SEED", 1) << 32 | i);
            let (one, two) = (Temp::new("lists1"), Temp::new("lists2"));
            let c = Connection::open(&one.0).unwrap();
            let pgsz = [32, 40, 64, 100, 500][r.below(5)];
            c.execute_batch(&format!(
                "CREATE VIRTUAL TABLE f USING fts5(a, content='', contentless_delete=1);
                 INSERT INTO f(f, rank) VALUES ('pgsz', {pgsz}), ('automerge', 0); BEGIN"
            ))
            .unwrap();
            // Rows whose numbers need 4 bytes or 8, and row 0, which has a place of its own.
            let wide = r.below(3);
            let mut rows = BTreeMap::new();
            for n in 0..20 + r.below(300) {
                let id = match r.below(4) {
                    _ if n == 0 => 0,
                    0 if wide > 0 => r.bits() as i64,
                    1 if wide > 1 => (1 << 32) + r.below(9) as i64 - 4,
                    _ => r.below(2000) as i64,
                };
                rows.entry(id).or_insert_with(|| format!("w{} x{}", r.below(9), r.below(200)));
            }
            for (id, words) in &rows {
                c.execute("INSERT INTO f(rowid, a) VALUES (?, ?)", (id, words)).unwrap();
                if r.below(60) == 0 {
                    c.execute_batch("COMMIT; BEGIN").unwrap();
                }
            }
            c.execute_batch("COMMIT; BEGIN").unwrap();
            let most = 1 + r.below(10);
            for id in rows.keys().copied().collect::<Vec<_>>() {
                if r.below(10) < most {
                    c.execute("DELETE FROM f WHERE rowid = ?", [id]).unwrap();
                    rows.remove(&id);
                }
            }
            c.execute_batch("COMMIT").unwrap();
            drop(c);
            let c = Connection::open(&two.0).unwrap();
            c.execute_batch("CREATE VIRTUAL TABLE f USING fts5(a); BEGIN").unwrap();
            for (id, words) in &rows {
                c.execute("INSERT INTO f(rowid, a) VALUES (?, ?)", (id, words)).unwrap();
            }
            c.execute_batch("COMMIT").unwrap();
            c.execute("ATTACH ? AS one", [one.0.to_str().unwrap()]).unwrap();
            c.execute_batch(
                "DELETE FROM main.f_data; INSERT INTO main.f_data SELECT * FROM one.f_data;
                 DELETE FROM main.f_idx; INSERT INTO main.f_idx SELECT * FROM one.f_idx; DETACH one",
            )
            .unwrap();
            let lists: Vec<(i64, Vec<u8>)> = c
                .prepare("SELECT id, block FROM f_data WHERE id >= 1 << 53")
                .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
                .unwrap();
            drop(c);
            let b = std::fs::read(&two.0).unwrap();
            let what = format!("lists of deleted rows, round {i}, pgsz {pgsz}");
            let mut n = Count::default();
            compare(&what, &b, &mut n);
            assert_eq!((n.sound, n.unsure), (1, 0), "{what}");
            for _ in 0..if lists.is_empty() { 0 } else { 8 } {
                let (id, mut page) = lists[r.below(lists.len())].clone();
                // Mostly the entries, and the size of their numbers.
                let at = if r.below(4) == 0 { r.below(8) } else { r.below(page.len()) };
                let old = page[at];
                page[at] = [0, 1, 4, 8, r.below(256) as u8][r.below(5)];
                std::fs::write(&two.0, &b).unwrap();
                let c = Connection::open(&two.0).unwrap();
                c.execute("UPDATE f_data SET block = ? WHERE id = ?", (&page, id)).unwrap();
                drop(c);
                let what = format!("{what}: page {id}, byte {at} was {old} and is {}", page[at]);
                compare(&what, &std::fs::read(&two.0).unwrap(), &mut n);
            }
            (n, lists.len())
        })
        .collect();
    let lists: usize = all.iter().map(|a| a.1).sum();
    let n = total(all.into_iter().map(|a| a.0).collect());
    eprintln!("{lists} lists, {n:?}");
    assert!(lists as u64 > rounds && n.damaged as u64 > rounds && n.sound as u64 > 2 * rounds, "{lists} lists, {n:?}");
}

/// All pairs of these parameters, alone and after a column: the same ones are accepted as by SQLite.
#[test]
fn all_definitions() {
    let many = |n: usize| format!("prefix='{}'", (1..=n).map(|i| i.to_string()).collect::<Vec<_>>().join(" "));
    let (most, too_many) = (many(31), many(32));
    let list = "a|A|b unindexed|b UnIndexed|b other|\"c\"\"d\"|\"c\"d\"|[e f]|[e]]f]|'g''h' unindexed|`i``j`|rank|rowid|f|\"f\"|''|é|1|-|a.b\
        |prefix=1|prefix=12|prefix='12, 3'|prefix='1,'|prefix=',1'|prefix='1 , 2'|prefix='1,,2'|prefix=''|prefix='0'|prefix=999\
        |prefix=1000|prefix='1 x'|prefix=\"2\"\"\"|prefix\
        |tokenize=ascii|tokenize='ascii'|tokenize='''ascii'''|tokenize='''asc''''ii'''|tokenize=\"'ascii' 'tokenchars' '-'''\"\
        |tokenize=\"ascii tokenchars 'x\"|tokenize=\"ascii tokenchars '-' \"|tokenize=\" ascii\"|tokenize='ascii -'|tokenize=''\
        |tokenize=\"ascii separators 'a''b'\"|tokenize=\"ascii separators [a]\"|tokenize='ascii separators'|tokenize=porter\
        |tokenize='trigram case_sensitive 1 remove_diacritics 1'|t=trigram|token=ascii\
        |content=''|content=|content=f_content|c=''|co=''|cont=''|contentless_delete=1|contentless_delete=0|contentless_delete=2|contentless_d=1\
        |contentless_unindexed=1|contentless_unindexed=0|contentless_u=''|content_rowid=rowid|content_rowid='ID'|content_rowid=_rowid_\
        |content_=oid|columnsize=0|columnsize=1|columnsize=01|col=0|col = '0'|locale=1|locale=0|l=1|locale=x\
        |detail=none|detail=|detail=n|detail=col|detail=FULL|detail=fullx|detail='c'|d=f|de = \"none\"|tokendata=1|tokendata=0|tokendata=9\
        |unknown=1|\"detail\"=none|detail none|detail=none x|=1| ";
    let mut list: Vec<&str> = list.split('|').collect();
    list.extend([&most[..], &too_many]);
    let all: Vec<bool> = (0..2 * list.len() * list.len())
        .into_par_iter()
        .step_by(step())
        .filter_map(|i| {
            let (x, y) = (list[i / 2 / list.len()], list[i / 2 % list.len()]);
            let args = if i % 2 == 0 { format!("{x}, {y}") } else { format!("z, {x}, {y}") };
            let sql = format!("CREATE VIRTUAL TABLE f USING fts5({args})");
            let t = Temp::new("definition");
            let c = Connection::open(&t.0).unwrap();
            let accepted = c.execute_batch(&sql).is_ok();
            if accepted {
                let columns = column_names(&c).replace("c\"d", "c\"\"d");
                let values = columns.split(", ").map(|_| "'one-two x'").collect::<Vec<_>>().join(", ");
                // Without content of its own, everything has to be inserted.
                c.execute_batch(&format!("INSERT INTO f(rowid, {columns}) VALUES (1, {values}), (2, {values})"))
                    .unwrap_or_else(|e| panic!("{sql}: {e}"));
            } else {
                // An index that is there, but with this definition.
                c.execute_batch(
                    "CREATE VIRTUAL TABLE f USING fts5(z); INSERT INTO f VALUES ('x'); PRAGMA writable_schema = 1",
                )
                .unwrap();
                c.execute("UPDATE sqlite_schema SET sql = ? WHERE name = 'f'", [&sql]).unwrap();
            }
            drop(c);
            let ours = sqlite_parcheck::check_file(&t.0).unwrap();
            let theirs = sqlite_verdict(&t.0);
            let text = || format!("{sql}: {:?} {:?}, SQLite: {theirs:?}", ours.errors, ours.notes);
            if !accepted && sql.contains("asc''''ii") && theirs == Ok(vec![]) {
                // An application may have a tokenizer with this name, and there is no text to compare.
                assert!(ours.error_count == 0, "{}", text());
            } else if !accepted {
                assert!(ours.incomplete || ours.error_count > 0, "{}", text());
            } else if theirs == Ok(vec![]) {
                assert!(ours.error_count == 0 && !ours.incomplete, "{}", text());
            } else {
                assert!(ours.incomplete || ours.error_count > 0, "{}", text());
            }
            Some(accepted)
        })
        .collect();
    let accepted = all.iter().filter(|a| **a).count();
    eprintln!("{} definitions, {accepted} accepted by SQLite", all.len());
    assert!(accepted > 4_000 / step() && all.len() - accepted > 10_000 / step());
}

/// Changes the numbers in the list of segments, one or two at a time.
#[test]
fn lists_of_segments() {
    let varint = |n: usize| -> Vec<u8> {
        let mut v = vec![n as u8 & 0x7f];
        let mut n = n >> 7;
        while n > 0 {
            v.insert(0, 0x80 | n as u8 & 0x7f);
            n >>= 7;
        }
        v
    };
    let mut total_of_all = vec![];
    for options in ["", ", detail=none", ", content='', contentless_delete=1"] {
        let t = Temp::new("segments");
        let c = Connection::open(&t.0).unwrap();
        c.execute_batch(&format!(
            "CREATE VIRTUAL TABLE f USING fts5(a{options});
             INSERT INTO f(f, rank) VALUES ('pgsz', 40), ('automerge', 0), ('crisismerge', 50)"
        ))
        .unwrap();
        let add = |from: i64, to: i64| {
            c.execute_batch("BEGIN").unwrap();
            for i in from..to {
                c.execute("INSERT INTO f(rowid, a) VALUES (?, ?)", (i, format!("w{} x{} y{i}", i % 3, i % 7))).unwrap();
            }
            c.execute_batch("COMMIT").unwrap();
        };
        (0..4).for_each(|i| add(i * 20, i * 20 + 20));
        c.execute_batch("INSERT INTO f(f, rank) VALUES ('usermerge', 2), ('merge', 500)").unwrap();
        (4..8).for_each(|i| add(i * 20, i * 20 + 5));
        c.execute_batch("DELETE FROM f WHERE rowid IN (3, 21, 81, 82)").unwrap();
        // Stops in the middle.
        c.execute_batch("INSERT INTO f(f, rank) VALUES ('merge', 1)").unwrap();
        (8..10).for_each(|i| add(i * 20, i * 20 + 2));
        let old: Vec<u8> = c.query_row("SELECT block FROM f_data WHERE id = 10", [], |r| r.get(0)).unwrap();
        drop(c);
        let b = std::fs::read(&t.0).unwrap();
        let start = if old[4..].starts_with(&[0xff, 0, 0, 1]) { 8 } else { 4 };
        let (mut at, mut numbers) = (start, vec![]);
        while at < old.len() {
            numbers.push(number(&old, &mut at));
        }
        let mut changes: Vec<Vec<(usize, usize)>> = vec![vec![]];
        for i in 0..numbers.len() {
            let n = numbers[i];
            for new in [
                0,
                1,
                2,
                n + 1,
                n.wrapping_sub(1),
                n + 2,
                127,
                128,
                1999,
                2000,
                2001,
                65535,
                65536,
                0x7fff_ffff,
                0xffff_ffff,
            ] {
                changes.push(vec![(i, new & 0xffff_ffff)]);
            }
            for (j, old) in numbers.iter().enumerate().take(i) {
                for x in [0, n + 1, n.wrapping_sub(1)] {
                    for y in [0, old + 1, old.wrapping_sub(1)] {
                        changes.push(vec![(i, x & 0xffff_ffff), (j, y & 0xffff_ffff)]);
                    }
                }
            }
        }
        let all: Vec<Count> = changes
            .par_iter()
            .enumerate()
            .filter(|(i, change)| change.len() < 2 || i % step() == 0)
            .map(|(_, change)| {
                let mut new = numbers.clone();
                change.iter().for_each(|(i, n)| new[*i] = *n);
                let record: Vec<u8> = [old[..start].to_vec(), new.iter().flat_map(|n| varint(*n)).collect()].concat();
                let t = Temp::new("segments");
                std::fs::write(&t.0, &b).unwrap();
                let c = Connection::open(&t.0).unwrap();
                c.execute("UPDATE f_data SET block = ? WHERE id = 10", [&record]).unwrap();
                drop(c);
                let mut n = Count::default();
                compare(&format!("{options}: {numbers:?} {change:?}"), &std::fs::read(&t.0).unwrap(), &mut n);
                n
            })
            .collect();
        eprintln!("{options}: {numbers:?}: {} changes", all.len());
        total_of_all.extend(all);
    }
    let n = total(total_of_all);
    eprintln!("{n:?}");
    assert!(n.damaged > 1_000 && n.sound > 3, "{n:?}");
}

/// The same few rows again and again, often in one transaction. What is deleted before it is written leaves marks.
#[test]
fn rows_written_again() {
    let n: Vec<Count> = (0..env("FTS_ROUNDS", 300) * 2)
        .into_par_iter()
        .map(|i| {
            let mut r = Rng(env("FUZZ_SEED", 1) << 32 | i);
            let t = Temp::new("again");
            let c = Connection::open(&t.0).unwrap();
            let detail = ["none", "columns", "full"][r.below(3)];
            let pgsz = [32, 50, 1000][r.below(3)];
            c.execute_batch(&format!(
                "CREATE VIRTUAL TABLE f USING fts5(a, b, detail={detail});
                 INSERT INTO f(f, rank) VALUES ('pgsz', {pgsz}), ('secure-delete', {}); BEGIN",
                r.below(2)
            ))
            .unwrap();
            for _ in 0..r.below(150) {
                let id = r.below(5) as i64 - 1;
                match r.below(12) {
                    0 => c.execute_batch("COMMIT; BEGIN").unwrap(),
                    1..5 => _ = c.execute("DELETE FROM f WHERE rowid = ?", [id]).unwrap(),
                    _ => {
                        let words = (["", "x", "x y", "y x x"][r.below(4)], ["", "x", "z"][r.below(3)]);
                        c.execute("INSERT OR REPLACE INTO f(rowid, a, b) VALUES (?, ?, ?)", (id, words.0, words.1))
                            .unwrap();
                    }
                }
            }
            c.execute_batch("COMMIT").unwrap();
            drop(c);
            let mut n = Count::default();
            let what = format!("rows written again, round {i}, {detail}, pgsz {pgsz}");
            compare(&what, &std::fs::read(&t.0).unwrap(), &mut n);
            assert_eq!(n.sound, 1, "{what}");
            n
        })
        .collect();
    assert!(!n.is_empty());
}

/// Large indexes are read in several parts at once. Damage in one of them can lead SQLite past the words of others.
#[test]
fn damage_between_the_parts() {
    let make = |detail: &str| {
        let t = Temp::new("parts");
        let c = Connection::open(&t.0).unwrap();
        c.execute_batch(&format!(
            "CREATE VIRTUAL TABLE f USING fts5(a, detail={detail});
             INSERT INTO f(f, rank) VALUES ('pgsz', 32);
             WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1200)
             INSERT INTO f(rowid, a) SELECT i, 'w' || (i * 7919 % 1200) || ' x' || (i % 5) FROM n;
             INSERT INTO f(f) VALUES ('optimize')"
        ))
        .unwrap();
        let pages: Vec<(i64, Vec<u8>)> = c
            .prepare("SELECT id, block FROM f_data WHERE id > 1 << 37 AND id >> 31 & 63 = 0 ORDER BY id")
            .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .unwrap();
        drop(c);
        (detail.to_string(), std::fs::read(&t.0).unwrap(), pages)
    };
    let bases = ["full", "none"].map(make);
    assert!(bases.iter().all(|b| b.2.len() > 4 * 64));
    let all: Vec<Count> = (0..env("FTS_ROUNDS", 300) * 4)
        .into_par_iter()
        .map(|i| {
            let mut r = Rng(env("FUZZ_SEED", 1) << 32 | i);
            let (detail, b, pages) = &bases[i as usize % 2];
            // Mostly around the pages where a part begins.
            let near = 64 * (1 + r.below(pages.len() / 64)) + r.below(5);
            let no = if r.below(4) > 0 { near.saturating_sub(2).min(pages.len() - 1) } else { r.below(pages.len()) };
            let (id, page) = &pages[no];
            let near = |r: &mut Rng| (no + 1 + r.below(4)).min(pages.len() - 1);
            let mut page = page.clone();
            let t = Temp::new("parts");
            std::fs::write(&t.0, b).unwrap();
            let c = Connection::open(&t.0).unwrap();
            let change = match r.below(6) {
                0 => {
                    // Another page is there twice, or in place of this one.
                    let other = near(&mut r);
                    page = pages[other].1.clone();
                    if r.below(2) == 0 {
                        c.execute("UPDATE f_data SET block = ? WHERE id = ?", (&pages[no].1, pages[other].0)).unwrap();
                        format!("exchanged with {other}")
                    } else {
                        format!("is {other}")
                    }
                }
                1 => {
                    c.execute("DELETE FROM f_idx WHERE pgno / 2 = ?", [id & 0x7fff_ffff]).unwrap();
                    "without its entry".to_string()
                }
                2 => {
                    // The entry leads elsewhere.
                    let other = near(&mut r) as i64 - no as i64;
                    let sql = "UPDATE f_idx SET pgno = pgno + 2 * ? WHERE pgno / 2 = ?";
                    let _ = c.execute(sql, [other, id & 0x7fff_ffff]);
                    format!("entry leads {other} further")
                }
                _ => {
                    let at = r.below(page.len());
                    let old = page[at];
                    page[at] = match r.below(3) {
                        0 => r.below(256) as u8,
                        1 => old.wrapping_add(1),
                        _ => old.wrapping_sub(1),
                    };
                    format!("byte {at} was {old} and is {}", page[at])
                }
            };
            c.execute("UPDATE f_data SET block = ? WHERE id = ?", (&page, id)).unwrap();
            drop(c);
            let mut n = Count::default();
            let what = format!("detail={detail}: page {no} {change}");
            compare(&what, &std::fs::read(&t.0).unwrap(), &mut n);
            n
        })
        .collect();
    let n = total(all);
    eprintln!("{n:?}");
    assert!(n.damaged as u64 > env("FTS_ROUNDS", 300), "{n:?}");
}
