//! What SQLite does with an index of FTS3 or FTS4.
use super::*;
use std::collections::BTreeSet;

/// The words of the main index, and how many rows have each.
fn vocabulary(c: &Connection, f: &str, language: i64) -> rusqlite::Result<Vec<(Vec<u8>, i64)>> {
    c.execute_batch(&format!("CREATE VIRTUAL TABLE IF NOT EXISTS temp.words_of_{f} USING fts4aux(main, {f})"))?;
    let mut s = c.prepare(&format!("SELECT term, documents FROM words_of_{f} WHERE col = '*' AND languageid = ?"))?;
    s.query_map([language], |r| Ok((r.get_ref(0)?.as_bytes().unwrap_or_default().to_vec(), r.get(1)?)))?.collect()
}

fn definition(c: &Connection, f: &str) -> String {
    let sql = "SELECT lower(sql) FROM sqlite_schema WHERE lower(name) = lower(?)";
    c.query_row(sql, [f], |r| r.get(0)).unwrap()
}

/// The column with the language, and the languages to try.
fn languages(definition: &str) -> (Option<&str>, Vec<i64>) {
    let column = definition.split_once("languageid=").map(|d| d.1.split([',', ')']).next().unwrap().trim());
    (column, if column.is_some() { vec![0, 1, 2, 5, 0x7fff_ffff] } else { vec![0] })
}

/// The rows with a word, the places in them, and the numbers of words.
type Found = BTreeSet<(i64, String, Vec<u8>)>;

/// What SQLite finds for each word, and each beginning of one, with the places and all numbers for a ranking.
fn answers(p: &Path, f: &str, words: &BTreeSet<String>) -> Vec<Result<Found, String>> {
    let c = Connection::open(p).unwrap();
    let sql = definition(&c, f);
    let numbers = if !sql.contains("using fts4") {
        "pcx"
    } else if sql.contains("matchinfo") {
        "pcxna"
    } else {
        "pcxnal"
    };
    let mut queries = BTreeSet::new();
    for w in words {
        queries.insert(format!("\"{w}\""));
        for n in [1, 2, 3, 7] {
            queries.insert(format!("\"{}*\"", w.chars().take(n).collect::<String>()));
        }
    }
    let mut out = vec![];
    let (column, languages) = languages(&sql);
    for language in languages {
        let only = column.map_or(String::new(), |c| format!("AND {c} = {language}"));
        let sql = format!("SELECT docid, offsets({f}), matchinfo({f}, '{numbers}') FROM {f} WHERE {f} MATCH ? {only}");
        let mut s = c.prepare(&sql).unwrap();
        for q in &queries {
            let found =
                s.query_map([q], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).and_then(Iterator::collect::<Result<_, _>>);
            out.push(found.map_err(|e| e.to_string()));
        }
    }
    out
}

/// What `_docsize` and `_stat` say, but not the last total number, which is the one of bytes and never checked.
fn numbers_of_words(p: &Path, f: &str) -> (Vec<(i64, Vec<u64>)>, Vec<u64>) {
    let c = Connection::open(p).unwrap();
    let columns = c.prepare(&format!("SELECT * FROM {f}")).unwrap().column_count();
    let read = |sql: &str, n: usize| -> Vec<(i64, Vec<u64>)> {
        let numbers = |data: Vec<u8>| {
            // SQLite takes nothing from a list that is cut off, when it adds something to the numbers.
            let data = if data.last().is_some_and(|b| *b >= 0x80) { vec![] } else { data };
            // Lowest bits first.
            let ends = data.split_inclusive(|b| *b < 0x80);
            ends.map(|n| n.iter().rev().fold(0, |v, b| v << 7 | u64::from(b & 0x7f))).take(n).collect()
        };
        c.prepare(sql)
            .and_then(|mut s| {
                s.query_map([], |r| Ok((r.get(0)?, numbers(r.get::<_, Option<Vec<u8>>>(1)?.unwrap_or_default()))))?
                    .collect()
            })
            .unwrap_or_default()
    };
    let total = read(&format!("SELECT id, CAST(value AS BLOB) FROM {f}_stat WHERE id = 0"), 1 + columns);
    // Zeros if there is nothing.
    let mut total: Vec<u64> = total.into_iter().flat_map(|t| t.1).collect();
    total.resize(1 + columns, 0);
    (read(&format!("SELECT docid, CAST(size AS BLOB) FROM {f}_docsize ORDER BY docid"), columns), total)
}

fn copy(p: &Path) -> Temp {
    let t = Temp::new("copy");
    std::fs::copy(p, &t.0).unwrap();
    t
}

/// Proves that an index is damaged, although SQLite's check does not see it: SQLite finds something else after it has
/// built the index again from the same text, or does not find words that are there, or cannot write to it.
pub fn unusable(p: &Path, f: &str) -> Option<String> {
    let c = Connection::open(p).unwrap();
    let definition = definition(&c, f);
    let (column, languages) = languages(&definition);
    let nowhere = definition.contains("content=''");
    let utf8 = c.query_row("PRAGMA encoding", [], |r| r.get::<_, String>(0)).unwrap() == "UTF-8";
    let list = |p: &Path| -> BTreeSet<String> {
        let c = Connection::open(p).unwrap();
        let all = languages.iter().flat_map(|l| vocabulary(&c, f, *l).unwrap_or_default());
        all.map(|w| String::from_utf8_lossy(&w.0).replace('"', "")).collect()
    };
    if !nowhere {
        let new = copy(p);
        let rebuild = format!("INSERT INTO {f}({f}) VALUES ('rebuild')");
        if let Err(e) = Connection::open(&new.0).unwrap().execute_batch(&rebuild) {
            return Some(e.to_string());
        } else {
            let words: BTreeSet<String> = list(p).union(&list(&new.0)).cloned().collect();
            let (before, after) = (answers(p, f, &words), answers(&new.0, f, &words));
            if let Some(i) = (0..before.len()).find(|&i| before[i] != after[i]) {
                return Some(format!("SQLite finds {:?} and not {:?}", before[i], after[i]));
            }
            let (old, new) = (numbers_of_words(p, f), numbers_of_words(&new.0, f));
            if old != new {
                return Some(format!("SQLite counts other words for the same text: {old:?} {new:?}"));
            }
        }
    }
    // Each segment alone, as others may have a newer version of what is not found there.
    let segments = c
        .prepare(&format!("SELECT level, idx FROM {f}_segdir"))
        .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<(i64, i64)>, _>>());
    let segments = match segments {
        Ok(s) => s,
        Err(e) => return Some(e.to_string()),
    };
    for (level, idx) in segments {
        let one = copy(p);
        let c = Connection::open(&one.0).unwrap();
        c.execute(&format!("DELETE FROM {f}_segdir WHERE NOT (level = ? AND idx = ?)"), [level, idx]).unwrap();
        c.execute_batch(&format!("UPDATE {f}_segdir SET level = 0, idx = 0")).unwrap();
        drop(c);
        let look = || -> rusqlite::Result<Option<String>> {
            let c = Connection::open(&one.0)?;
            let only = column.map_or(String::new(), |c| format!("AND {c} = 0"));
            let mut s = c.prepare(&format!("SELECT docid FROM {f} WHERE {f} MATCH ? {only}"))?;
            let all = vocabulary(&c, f, 0)?;
            // In UTF-16, SQLite makes other words out of those that end in the middle of a character.
            for w in all.windows(2).filter(|_| utf8) {
                if w[0].0 >= w[1].0 {
                    return Ok(Some(format!("{:x?} comes before {:x?}", w[0].0, w[1].0)));
                }
            }
            let plain = !definition.contains("porter") && !definition.contains("separators");
            for (word, documents) in all {
                let Ok(word) = String::from_utf8(word) else { continue };
                if !plain || !word.chars().all(char::is_alphanumeric) || !utf8 && !word.is_ascii() {
                    continue;
                }
                let found =
                    s.query_map([format!("\"{word}\"")], |r| r.get(0))?.collect::<Result<BTreeSet<i64>, _>>()?;
                if found.len() as i64 != documents {
                    return Ok(Some(format!("{word} is in {documents} rows, but found in {}", found.len())));
                }
            }
            Ok(None)
        };
        if let Some(e) = look().unwrap_or_else(|e| Some(e.to_string())) {
            return Some(format!("in segment {idx} of level {level}: {e}"));
        }
    }
    // Writes all of it anew.
    let new = copy(p);
    let c = Connection::open(&new.0).unwrap();
    if let Err(e) = c.execute_batch(&format!("INSERT INTO {f}({f}) VALUES ('optimize')")) {
        return Some(e.to_string());
    }
    drop(c);
    sqlite_verdict(&new.0).map_or_else(Some, |e| e.first().cloned())
}
