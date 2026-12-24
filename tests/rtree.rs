//! R-Trees: SQLite's own check decides what is right.
mod common;
use common::*;
use rusqlite::{Connection, params};

/// Trees of several levels, with all kinds of coordinates.
fn tree(module: &str, dimensions: usize, extra: &str, rows: usize, seed: u64) -> Vec<u8> {
    let t = Temp::new("rtree");
    let c = Connection::open(&t.0).unwrap();
    let names: Vec<_> = (0..2 * dimensions).map(|i| format!("c{i}")).collect();
    c.execute_batch(&format!(
        "PRAGMA page_size = 1024; PRAGMA synchronous = OFF; CREATE TABLE t(a); INSERT INTO t VALUES (1);
         CREATE VIRTUAL TABLE r USING {module}(id, {}{extra}); BEGIN;",
        names.join(", ")
    ))
    .unwrap();
    let mut r = Rng(seed);
    for i in 0..rows {
        let ends: Vec<_> = (0..dimensions)
            .flat_map(|_| {
                let from = r.below(20_000) as f64 / 8.0 - 1000.0;
                [from.to_string(), (from + r.below(80) as f64 / 8.0).to_string()]
            })
            .collect();
        let id = if i % 50 == 0 { r.bits() as i64 } else { i as i64 };
        c.execute_batch(&format!(
            "INSERT OR REPLACE INTO r(id, {}) VALUES ({id}, {});",
            names.join(", "),
            ends.join(", ")
        ))
        .unwrap();
        if i % 7 == 0 {
            c.execute("DELETE FROM r WHERE id = ?", [r.below(i + 1) as i64]).unwrap();
        }
    }
    c.execute_batch("COMMIT").unwrap();
    drop(c);
    std::fs::read(&t.0).unwrap()
}

fn kinds() -> Vec<(String, Vec<u8>)> {
    let mut all = vec![];
    for (rows, dimensions) in [(0, 2), (1, 1), (30, 2), (150, 2), (400, 5), (3000, 2), (900, 3)] {
        for (module, extra) in [("rtree", ""), ("rtree_i32", ""), ("RTree", ", +name TEXT, +x")] {
            let b = tree(module, dimensions, extra, rows, (rows + dimensions) as u64);
            all.push((format!("{module} {rows} rows, {dimensions} dimensions{extra}"), b));
        }
    }
    all
}

/// The file after some SQL.
fn after(b: &[u8], sql: &str) -> Vec<u8> {
    let t = Temp::new("after");
    std::fs::write(&t.0, b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(&format!("PRAGMA writable_schema = 1; {sql}")).unwrap_or_else(|e| panic!("{sql}: {e}"));
    drop(c);
    std::fs::read(&t.0).unwrap()
}

#[test]
fn sound_trees() {
    let all = kinds();
    let n = all.len();
    assert_eq!(compare_trees(&all), n);
}

/// Every table of the tree with something missing, added or changed.
#[test]
fn damaged_tables() {
    let changes = [
        "DELETE FROM r_node WHERE nodeno = 1",
        "DELETE FROM r_node WHERE nodeno = (SELECT max(nodeno) FROM r_node)",
        "INSERT INTO r_node VALUES (99999, zeroblob(960))",
        "INSERT INTO r_node VALUES (99999, 'x')",
        "UPDATE r_node SET data = zeroblob(960) WHERE nodeno = 1",
        "UPDATE r_node SET data = zeroblob(448) WHERE nodeno = 1",
        "UPDATE r_node SET data = zeroblob(447) WHERE nodeno = 1",
        "UPDATE r_node SET data = zeroblob(960) WHERE nodeno = 2",
        "UPDATE r_node SET data = zeroblob(4) WHERE nodeno = 2",
        "UPDATE r_node SET data = zeroblob(3) WHERE nodeno = 2",
        "UPDATE r_node SET data = NULL WHERE nodeno = 2",
        "UPDATE r_node SET data = substr(data, 1, 959) WHERE nodeno = 2",
        "UPDATE r_node SET data = CAST(data || x'00' AS BLOB) WHERE nodeno = 2",
        "UPDATE r_node SET data = CAST(data || x'00' AS BLOB) WHERE nodeno = (SELECT max(nodeno) FROM r_node)",
        "UPDATE r_node SET data = CAST(data || x'00' AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(data || zeroblob(1000) AS BLOB)",
        "UPDATE r_node SET data = x'000003e8' || substr(data, 5) WHERE nodeno = 2",
        "UPDATE r_node SET data = CAST(x'0000' || substr(data, 3) AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(x'0001' || substr(data, 3) AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(x'0002' || substr(data, 3) AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(x'0003' || substr(data, 3) AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(x'0027' || substr(data, 3) AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(x'0028' || substr(data, 3) AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(x'0029' || substr(data, 3) AS BLOB) WHERE nodeno = 1",
        "UPDATE r_node SET data = CAST(x'0029' || substr(data, 3) AS BLOB) WHERE nodeno = 2",
        "DELETE FROM r_parent",
        "DELETE FROM r_parent WHERE nodeno = (SELECT max(nodeno) FROM r_parent)",
        "INSERT INTO r_parent VALUES (99999, 1)",
        "UPDATE r_parent SET parentnode = parentnode + 1 WHERE nodeno = (SELECT max(nodeno) FROM r_parent)",
        "UPDATE r_parent SET parentnode = NULL",
        // Below the root, where the wrong parent is one of its other children.
        "UPDATE r_parent SET parentnode = (SELECT max(parentnode) FROM r_parent)
         WHERE nodeno = (SELECT min(nodeno) FROM r_parent WHERE parentnode = 1)",
        "UPDATE r_parent SET parentnode = 1 WHERE nodeno = (SELECT max(nodeno) FROM r_parent WHERE parentnode > 1)",
        "UPDATE r_parent SET nodeno = nodeno + 1000",
        "DELETE FROM r_rowid WHERE rowid = (SELECT max(rowid) FROM r_rowid)",
        "INSERT INTO r_rowid(rowid, nodeno) VALUES (77777, 1)",
        "UPDATE r_rowid SET rowid = 88888 WHERE rowid = (SELECT max(rowid) FROM r_rowid)",
        "UPDATE r_rowid SET nodeno = nodeno + 1 WHERE rowid = (SELECT max(rowid) FROM r_rowid)",
        "UPDATE r_rowid SET nodeno = NULL WHERE rowid = (SELECT max(rowid) FROM r_rowid)",
        "UPDATE r_rowid SET nodeno = 'x' WHERE rowid = (SELECT max(rowid) FROM r_rowid)",
        "DROP TABLE r_node",
        "DROP TABLE r_parent",
        "DROP TABLE r_rowid",
        "DELETE FROM t",
    ];
    let mut variants = vec![];
    for (name, b) in kinds() {
        variants.extend(changes.iter().map(|c| (format!("{name}: {c}"), after(&b, c))));
    }
    let sound = compare_trees(&variants);
    assert!(sound > variants.len() / 10 && sound < variants.len() / 2);
}

/// Whether SQLite can use the tree: it finds every row once, and can delete them all. Its check overlooks some damage:
/// a cell that is a copy of another one in the same node, as it only counts, and nodes of the wrong size.
fn usable(b: &[u8]) -> bool {
    let t = Temp::new("usable");
    std::fs::write(&t.0, b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    let ids = |sql: &str| -> rusqlite::Result<Vec<i64>> {
        let mut ids = c.prepare(sql)?.query_map([], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?;
        ids.sort_unstable();
        Ok(ids)
    };
    let rows = ids("SELECT rowid FROM r_rowid").unwrap();
    // Every coordinate is a number, and a search with the tree finds the same rows as one without it.
    let names: Vec<String> = c
        .prepare("SELECT name FROM pragma_table_info('r') WHERE name GLOB 'c[0-9]*'")
        .and_then(|mut s| s.query_map([], |r| r.get(0))?.collect())
        .unwrap();
    assert!(!names.is_empty());
    let searches = names.iter().all(|n| {
        ids(&format!("SELECT id FROM r WHERE {n} IS NULL")).is_ok_and(|r| r.is_empty())
            && [">= -1e300", "<= 1e300", ">= 9", "<= 9", "> 500", "< -500"].iter().all(|limit| {
                let with = ids(&format!("SELECT id FROM r WHERE {n} {limit}"));
                with.is_ok_and(|w| ids(&format!("SELECT id FROM r WHERE +{n} {limit}")).is_ok_and(|r| r == w))
            })
    });
    // Rows can be added anywhere, and are found there.
    c.execute_batch("BEGIN").unwrap();
    let added = [-1e9, -990.0, -500.0, -3.0, 0.0, 9.0, 77.0, 500.0, 1490.0, 1e9].iter().enumerate().all(|(i, at)| {
        let id = 1_000_000_007 + i as i64;
        let ends = vec![at.to_string(); names.len()].join(", ");
        c.execute(&format!("INSERT INTO r(id, {}) VALUES ({id}, {ends})", names.join(", ")), []).is_ok()
            && ids(&format!("SELECT id FROM r WHERE c0 = {at} AND id = {id}")).is_ok_and(|r| r == [id])
            && ids(&format!("SELECT id FROM r WHERE c0 = {at}")).is_ok_and(|r| r.contains(&id))
    });
    c.execute_batch("ROLLBACK").unwrap();
    searches
        && added
        && ids("SELECT id FROM r").is_ok_and(|r| r == rows)
        && c.execute("DELETE FROM r", []).is_ok_and(|n| n == rows.len())
        // Without rows, there was nothing to delete, and empty leaves remain.
        && (rows.is_empty()
            || ids("SELECT rowid FROM r_rowid UNION ALL SELECT nodeno FROM r_parent").is_ok_and(|r| r.is_empty()))
}

/// The same verdict as SQLite's, or a better one.
fn compare_trees(variants: &[(String, Vec<u8>)]) -> usize {
    let (mut sound, mut lost) = (0, 0);
    for (what, b) in variants {
        let t = Temp::new("variant");
        std::fs::write(&t.0, b).unwrap();
        let ours = sqlite_parcheck::check_file(&t.0).map(|o| (o.error_count == 0 && !o.incomplete, o.errors, o.notes));
        let ok = ours.as_ref().is_ok_and(|o| o.0);
        let theirs = sqlite_verdict(&t.0);
        assert!(!ok || usable(b), "{what}: it cannot be used, but nothing was found");
        if ok != (theirs == Ok(vec![])) {
            assert!(!ok && !usable(b), "{what}: SQLite: {theirs:?}, here: {ours:?}");
            assert!(ours.is_ok_and(|o| !o.1.is_empty()), "{what}");
            lost += 1;
        }
        sound += usize::from(ok);
    }
    println!("{} variants, {sound} of them sound, {lost} with damage that SQLite overlooks", variants.len());
    sound
}

/// Each level has its own entries that say where a node belongs.
#[test]
fn wrong_parents_on_every_level() {
    let b = tree("rtree", 2, "", 3000, 4);
    let t = Temp::new("levels");
    std::fs::write(&t.0, &b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    let all =
        "WITH l(no, level) AS (SELECT 1, 0 UNION ALL SELECT nodeno, level + 1 FROM r_parent, l WHERE parentnode = no)
               SELECT min(no), max(no), level FROM l WHERE level > 0 GROUP BY level";
    let ends: Vec<(i64, i64, i64)> =
        c.prepare(all).and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()).unwrap();
    assert!(ends.len() > 1, "{ends:?}");
    let mut variants = vec![];
    for (first, last, level) in &ends {
        for no in [first, last] {
            for parent in ["1", "parentnode + 1", "nodeno", "0", "(SELECT max(nodeno) FROM r_node)"] {
                let sql =
                    format!("UPDATE r_parent SET parentnode = {parent} WHERE nodeno = {no} AND parentnode <> {parent}");
                let changed = after(&b, &sql);
                if changed[1024..] != b[1024..] {
                    variants.push((format!("level {level}: {sql}"), changed));
                }
            }
        }
    }
    assert!(variants.len() > 15 && compare_trees(&variants) == 0);
}

/// Numbers that a 32-bit float cannot hold, and limits that are off by one.
#[test]
fn large_integers() {
    let t = Temp::new("large");
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(
        "PRAGMA page_size = 1024; CREATE VIRTUAL TABLE r USING rtree_i32(id, c0, c1);
         WITH n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
         INSERT INTO r SELECT i, v, v + i % 2 FROM (SELECT i, (1 << 30) * (i % 3 - 1) + i % 51 AS v FROM n);",
    )
    .unwrap();
    let nodes: Vec<(i64, Vec<u8>)> = c
        .prepare("SELECT nodeno, data FROM r_node")
        .and_then(|mut s| s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .unwrap();
    drop(c);
    let b = std::fs::read(&t.0).unwrap();
    let mut variants = vec![("unchanged".to_string(), b.clone())];
    for (no, data) in &nodes {
        let cells = usize::from(data[3]);
        assert!(data[2] == 0 && cells > 1);
        for cell in if *no == 1 { 0..cells } else { 0..4 } {
            for (at, change) in [(8, 1), (8, -1), (12, 1), (12, -1)] {
                let at = 4 + 16 * cell + at;
                let mut data = data.clone();
                let v = i32::from_be_bytes(data[at..at + 4].try_into().unwrap()).wrapping_add(change);
                data[at..at + 4].copy_from_slice(&v.to_be_bytes());
                let t = Temp::new("off-by-one");
                std::fs::write(&t.0, &b).unwrap();
                let c = Connection::open(&t.0).unwrap();
                c.execute("UPDATE r_node SET data = ? WHERE nodeno = ?", params![data, no]).unwrap();
                drop(c);
                variants.push((format!("node {no}, byte {at}: {change}"), std::fs::read(&t.0).unwrap()));
            }
        }
    }
    let sound = compare_trees(&variants);
    assert!(sound > variants.len() / 10 && sound < variants.len() * 9 / 10);
}

/// SQLite's check calls coordinates that are not a number sound, but its searches miss rows then.
#[test]
fn no_numbers() {
    let b = tree("rtree", 2, "", 150, 3);
    let mut variants = vec![];
    for no in [1, 2] {
        for coordinate in 0..4 {
            for nan in ["7fc00000", "7f800001", "ffc00000", "ffffffff"] {
                let at = 4 + 24 * 2 + 8 + 4 * coordinate;
                let sql = format!(
                    "UPDATE r_node SET data = CAST(substr(data, 1, {at}) || x'{nan}' || substr(data, {at} + 5) AS BLOB)
                     WHERE nodeno = {no}"
                );
                let changed = after(&b, &sql);
                let t = Temp::new("nan");
                std::fs::write(&t.0, &changed).unwrap();
                // If this changes, SQLite has improved.
                assert_eq!(sqlite_verdict(&t.0), Ok(vec![]), "{sql}");
                let o = sqlite_parcheck::check_file(&t.0).unwrap();
                let end = format!("cell 2 of node {no} has a coordinate that is not a number");
                assert!(o.error_count == 1 && o.errors[0].ends_with(&end), "{:?}", o.errors);
                variants.push((sql, changed));
            }
        }
    }
    assert_eq!(compare_trees(&variants), 0);
}

/// Damage in one tree is found, whichever of several it is.
#[test]
fn several_trees() {
    let b = after(
        &tree("rtree", 1, "", 30, 5),
        "CREATE VIRTUAL TABLE a USING rtree(id, x, y); INSERT INTO a SELECT * FROM r;
         CREATE VIRTUAL TABLE z USING rtree_i32(id, x, y); INSERT INTO z SELECT id, 1, 2 FROM r;",
    );
    assert_eq!(compare_trees(&[("unchanged".into(), b.clone())]), 1);
    for name in ["a", "r", "z"] {
        let t = Temp::new("several");
        std::fs::write(
            &t.0,
            after(&b, &format!("DELETE FROM {name}_rowid WHERE rowid = (SELECT max(rowid) FROM {name}_rowid)")),
        )
        .unwrap();
        let theirs = sqlite_verdict(&t.0).unwrap();
        assert!(
            !theirs.is_empty() && theirs.iter().all(|e| e.starts_with(&format!("In RTree main.{name}:"))),
            "{theirs:?}"
        );
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        assert!(o.error_count > 0 && o.errors.iter().all(|e| e.starts_with(&format!("{name}: "))), "{:?}", o.errors);
    }
}

#[test]
fn lost_row() {
    let b = tree("rtree", 2, "", 30, 9);
    let copy = "UPDATE r_node SET data = CAST(substr(data, 1, 4) || substr(data, 29, 24) || substr(data, 29) AS BLOB)";
    let t = Temp::new("lost");
    std::fs::write(&t.0, after(&b, copy)).unwrap();
    let c = Connection::open(&t.0).unwrap();
    let (rows, ids): (i64, i64) =
        c.query_row("SELECT count(*), count(DISTINCT id) FROM r", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(ids, rows - 1);
    // If this changes, SQLite has improved.
    assert_eq!(sqlite_verdict(&t.0), Ok(vec![]));
    let o = sqlite_parcheck::check_file(&t.0).unwrap();
    assert!(o.errors.iter().any(|e| e.ends_with(" is in node 1 more than once")), "{:?}", o.errors);
    assert!(o.errors.len() == 2 && !usable(&after(&b, copy)) && usable(&b), "{:?}", o.errors);
}

/// Changes bytes of the pages of the tree, mostly in the places that count.
#[test]
fn damaged_pages() {
    let rounds: usize = std::env::var("FUZZ_ROUNDS").map_or(1200, |v| v.parse().unwrap());
    let seed: u64 = std::env::var("FUZZ_SEED").map_or(1, |v| v.parse().unwrap());
    let all = kinds();
    let mut r = Rng(seed);
    let mut variants = vec![];
    for i in 0..rounds {
        let (name, b) = &all[r.below(all.len())];
        let t = Temp::new("pages");
        std::fs::write(&t.0, b).unwrap();
        let c = Connection::open(&t.0).unwrap();
        let args: i64 = c.query_row("SELECT count(*) FROM pragma_table_info('r')", [], |x| x.get(0)).unwrap();
        let extra: i64 =
            c.query_row("SELECT count(*) - 2 FROM pragma_table_info('r_rowid')", [], |x| x.get(0)).unwrap();
        let size = 8 + 4 * (args - 1 - extra) as usize;
        let mut done = vec![];
        for _ in 0..1 + r.below(2) {
            let n: i64 = c.query_row("SELECT count(*) FROM r_node", [], |x| x.get(0)).unwrap();
            // The root is the most interesting one.
            let at = if r.below(3) == 0 { 0 } else { r.below(n as usize) as i64 };
            let (no, mut data): (i64, Vec<u8>) = c
                .query_row("SELECT nodeno, data FROM r_node ORDER BY nodeno LIMIT 1 OFFSET ?", [at], |x| {
                    Ok((x.get(0)?, x.get(1)?))
                })
                .unwrap();
            // It could be damaged already.
            let cells = (usize::from(data[2]) << 8 | usize::from(data[3])).min((data.len() - 4) / size);
            let cell = 4 + size * r.below(cells.max(1));
            let at = match r.below(8) {
                0 => r.below(4),
                1 => cell + r.below(8),
                2 => cell + 7,
                _ => cell + 8 + r.below(size - 8),
            };
            let Some(old) = data.get(at).copied() else { continue };
            match r.below(if i % 5 == 0 { 7 } else { 6 }) {
                6 => data.resize(data.len() + r.below(3) - 1, 0),
                0 => data[at] = r.bits() as u8,
                1 => data[at] = old.wrapping_add(1),
                2 => data[at] = old.wrapping_sub(1),
                3 => data[at] ^= 0x80,
                // One cell over another.
                4 if cells > 1 => {
                    let from = 4 + size * r.below(cells);
                    data.copy_within(from..from + size, cell);
                }
                // What is no number, or endless.
                _ => {
                    let end = 4 + size * r.below(cells.max(1)) + 8 + 4 * r.below((size - 8) / 4);
                    let v = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.0, 0.0][r.below(5)];
                    data[end..end + 4].copy_from_slice(&v.to_be_bytes());
                }
            }
            done.push(format!("node {no}, byte {at}"));
            c.execute("UPDATE r_node SET data = ? WHERE nodeno = ?", params![data, no]).unwrap();
        }
        drop(c);
        variants.push((format!("{i}: {name}: {}", done.join("; ")), std::fs::read(&t.0).unwrap()));
    }
    let sound = compare_trees(&variants);
    assert!(sound > variants.len() / 50 && sound < variants.len() * 3 / 4);
}

/// The most columns that SQLite allows, and their limit.
#[test]
fn many_columns() {
    for n in [96, 97, 98] {
        let extra: String = (0..n).map(|i| format!(", +x{i}")).collect();
        let c = Connection::open_in_memory().unwrap();
        let made = c.execute_batch(&format!("CREATE VIRTUAL TABLE r USING rtree(id, a, b{extra})"));
        assert_eq!(made.is_ok(), n < 98, "{n}");
        if n < 98 {
            assert_eq!(compare(&[(format!("{n}"), tree("rtree", 1, &extra, 20, 1))]), 1);
        }
    }
}

/// Leaves without cells do no harm, but above the leaves, nothing can be added to such nodes.
#[test]
fn empty_nodes() {
    let b = tree("rtree", 2, "", 0, 1);
    let mut variants = vec![];
    // SQLite's check allows 40 levels below the root, but it cannot read more than 39.
    for (depth, levels) in (0..16).map(|i| (i / 4, i % 4)).chain([(39, 39), (40, 40), (41, 41)]) {
        // A chain of nodes, each with one cell for the next one.
        let mut sql = String::new();
        for no in 1..=levels + 1 {
            let head = format!("{:04x}{:04x}", if no == 1 { depth } else { 0 }, i32::from(no <= levels));
            let cell = format!("{:016x}{}", no + 1, "0".repeat(32));
            let data = format!("CAST(x'{head}{cell}' || zeroblob(932) AS BLOB)");
            sql += &format!("INSERT OR REPLACE INTO r_node VALUES ({no}, {data});");
            if no > 1 {
                sql += &format!("INSERT INTO r_parent VALUES ({no}, {});", no - 1);
            }
        }
        variants.push((format!("depth {depth}, {levels} levels"), after(&b, &sql)));
    }
    // A node below the root that has one cell, which ends before it begins, or for a node that is nowhere mentioned.
    let one = |first: u32, last: u32| format!("{first:08x}{last:08x}{first:08x}{last:08x}");
    let (low, high) = (1f32.to_bits(), 2f32.to_bits());
    let good = one(low, high);
    let cases =
        [(1, good.clone(), 1, true), (1, one(high, low), 1, false), (1, good.clone(), 0, false), (2, good, 0, false)];
    let mut single = vec![];
    for (depth, cell, rows, fine) in cases {
        let sql = format!(
            "INSERT OR REPLACE INTO r_node VALUES
               (1, CAST(x'{depth:04x}0001{:016x}{}' || zeroblob(932) AS BLOB)),
               (2, CAST(x'00000001{:016x}{cell}' || zeroblob(932) AS BLOB));
             INSERT INTO r_parent VALUES (2, 1); INSERT INTO r_rowid SELECT 7, 2 WHERE {rows};",
            2,
            one((-9f32).to_bits(), 9f32.to_bits()),
            7,
        );
        single.push((format!("depth {depth}, {cell}, {rows}"), after(&b, &sql)));
        assert_eq!(compare_trees(&single[single.len() - 1..]), usize::from(fine), "{depth} {cell} {rows}");
    }
    // Every depth from 0 to 3, with as many levels, and 39.
    assert_eq!(compare_trees(&variants), 5);
}

/// SQLite cannot read a node whose number is not positive. Its check notices that only for the first leaf, and only if
/// the program asked for extended error codes, as this one does and the shell of SQLite does not.
#[test]
fn node_numbers() {
    let b = tree("rtree", 2, "", 0, 1);
    let ends = [1f32, 2.0, 1.0, 2.0].map(|x| format!("{:08x}", x.to_bits())).concat();
    for no in [i64::MIN, -5, 0, 2, i64::MAX] {
        let sql = format!(
            "INSERT OR REPLACE INTO r_node VALUES (1, CAST(x'00010001{no:016x}{ends}' || zeroblob(932) AS BLOB)),
               ({no}, CAST(x'00000001{:016x}{ends}' || zeroblob(932) AS BLOB));
             INSERT INTO r_parent VALUES ({no}, 1); INSERT INTO r_rowid VALUES (7, {no});",
            7
        );
        let b = after(&b, &sql);
        assert_eq!(usable(&b), no > 0, "{no}");
        assert_eq!(compare_trees(&[(format!("{no}"), b)]), usize::from(no > 0));
    }
}

/// For SQLite, a text can be a number here. That is not looked at, but it is no error.
#[test]
fn numbers_as_text() {
    for rows in [30, 3000] {
        let b = tree("rtree", 2, "", rows, 4);
        for (change, sound) in [
            ("UPDATE r_rowid SET nodeno = CAST(nodeno AS TEXT) WHERE rowid % 100 = 7", true),
            ("UPDATE r_parent SET parentnode = CAST(parentnode AS TEXT) WHERE nodeno % 100 = 7", true),
            ("UPDATE r_node SET data = CAST(data AS TEXT) WHERE nodeno = 1", false),
        ] {
            let t = Temp::new("text");
            std::fs::write(&t.0, after(&b, change)).unwrap();
            let o = sqlite_parcheck::check_file(&t.0).unwrap();
            let touched = rows > 30 || !change.contains("r_parent");
            assert_eq!(o.incomplete, touched, "{rows}: {change}: {:?}", o.errors);
            assert!(!sound || o.errors.is_empty() && sqlite_verdict(&t.0) == Ok(vec![]), "{change}: {:?}", o.errors);
        }
    }
}

/// What the messages say, in a tree of many nodes.
#[test]
fn messages() {
    let b = tree("rtree", 2, "", 3000, 4);
    let errors = |sql: &str| {
        let t = Temp::new("messages");
        std::fs::write(&t.0, after(&b, sql)).unwrap();
        sqlite_parcheck::check_file(&t.0).unwrap().errors
    };
    let t = Temp::new("rows");
    std::fs::write(&t.0, &b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    let all: Vec<(i64, i64)> = c
        .prepare("SELECT rowid, nodeno FROM r_rowid ORDER BY rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for (row, no) in [all[0], all[all.len() / 2], all[all.len() - 1]] {
        let n = all.len();
        assert_eq!(
            errors(&format!("DELETE FROM r_rowid WHERE rowid = {row}")),
            [
                format!("r: r_rowid has {} entries instead of {n}", n - 1),
                format!("r: row {row} in node {no} is missing from r_rowid")
            ]
        );
        assert_eq!(
            errors(&format!("UPDATE r_rowid SET nodeno = 5000 WHERE rowid = {row}")),
            [
                format!("r: r_rowid says that row {row} is in node 5000, but it is not"),
                format!("r: row {row} in node {no} is missing from r_rowid")
            ]
        );
    }
    let n: i64 = c.query_row("SELECT count(*) FROM r_parent", [], |r| r.get(0)).unwrap();
    assert_eq!(
        errors("INSERT INTO r_parent VALUES (99999, 1)"),
        [
            format!("r: r_parent has {} entries instead of {n}", n + 1),
            "r: r_parent says that node 99999 is below node 1, but it is not".to_string()
        ]
    );
}

/// SQLite refuses some parameters, and so must this program.
#[test]
fn parameters() {
    let b = tree("rtree", 2, "", 100, 5);
    let with = tree("rtree", 2, ", +x TEXT", 100, 6);
    let lists = [
        "(id, a, b, c, d)",
        "(id, a, b, c, d,)",
        "(id,,a, b, c, d)",
        "(id, a, b, c)",
        "(id, a, b)",
        "(id)",
        "",
        "()",
        "(id, a, b, c, d, e, f)",
        "(id, a, a, c, d)",
        "(id, a, A, c, d)",
        "(id, a, ID, c, d)",
        "(+id, a, b, c, d)",
        "(id, a, b, c, +d)",
        "(id, a, b, c, d, +e)",
        "(id, a, b, c, d, + e)",
        "(id, a, b, +e, c, d)",
        "(id, a, b, c, d, +e, +f)",
        "(id INTEGER, a REAL, b, c, d)",
        "(\"id\", [a b], `b`, c, d)",
        "(1, a, b, c, d)",
        "(id, a, b, c, select)",
        "(id, a, b, c, key)",
        "(id, a, b, c, d /* , e */)",
        "(id, a(b, c), b, c, d)",
        "(id, a, b, c, d) -- x",
        "(id, a, b, c, d",
        "(id, a, b, c, d);",
    ];
    let more = |n: usize| format!("(id, a, b{})", (0..n).map(|i| format!(", +c{i}")).collect::<String>());
    let many = [more(96), more(97), more(98), more(99)];
    let lists: Vec<&str> = lists.into_iter().chain(many.iter().map(String::as_str)).collect();
    let empty = tree("rtree", 2, "", 0, 7);
    let mut variants = vec![];
    for (what, b) in [("", &b), ("one more column", &with), ("empty", &empty)] {
        for l in &lists {
            for m in ["rtree", "rtree_i32", "'rtree'"] {
                let sql = format!("CREATE VIRTUAL TABLE r USING {m}{l}").replace('\'', "''");
                let sql = format!("UPDATE sqlite_schema SET sql = '{sql}' WHERE name = 'r'");
                variants.push((format!("{what} {m}{l}"), after(b, &sql)));
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 15);
}

/// SQLite uses these names when it opens the tree.
#[test]
fn names_of_columns() {
    let mut variants = vec![];
    for (extra, n) in [("", 0), (", +x TEXT, +y", 2), (", +q0, +q1, +q2", 3)] {
        let b = tree("rtree", 2, extra, 100, 8);
        for (from, to) in [
            ("a0", "a1"),
            ("a0", "b0"),
            ("a1", "a0"),
            ("a1", "a7"),
            ("a0", "A0"),
            ("nodeno", "nodeNo"),
            ("nodeno", "node"),
            ("rowid", "id"),
            ("data", "dat"),
            ("parentnode", "parent"),
            ("PRIMARY", "primary"),
            ("INTEGER PRIMARY KEY", "INT PRIMARY KEY"),
            ("INTEGER PRIMARY KEY", ""),
            (")", ", z)"),
            (")", ") WITHOUT ROWID"),
            (")", ", CHECK (missing(1)))"),
            (")", ", CHECK (1))"),
            ("data", "data NOT NULL"),
            ("nodeno INTEGER PRIMARY KEY,data", "data INTEGER PRIMARY KEY,nodeno"),
            ("data", "data AS (1)"),
        ] {
            let sql = format!(
                "UPDATE sqlite_schema SET sql = replace(sql, '{from}', '{to}') WHERE name LIKE 'r!_%' ESCAPE '!'"
            );
            variants.push((format!("{n} more: {from} -> {to}"), after(&b, &sql)));
        }
        // With more columns, SQLite forgets that this failed.
        if n > 0 {
            continue;
        }
        let analyzed = after(&b, "CREATE INDEX i ON t(a); ANALYZE");
        for (from, to) in [("stat)", "stat)"), ("tbl", "tb"), (",stat", ",sta"), ("idx", "ix")] {
            let sql =
                format!("UPDATE sqlite_schema SET sql = replace(sql, '{from}', '{to}') WHERE name = 'sqlite_stat1'");
            variants.push((format!("{n} more: statistics, {from} -> {to}"), after(&analyzed, &sql)));
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound >= 20);
}

/// Triggers on the tables behind the tree can keep SQLite from opening it. What they do is not looked at here.
#[test]
fn triggers() {
    let b = tree("rtree", 2, "", 100, 7);
    for table in ["r_node", "R_PARENT", "r_rowid", "t"] {
        for (body, fails) in [("DELETE FROM t", false), ("SELECT * FROM r", true), ("DELETE FROM missing", true)] {
            let t = Temp::new("trigger");
            let sql = format!("CREATE TRIGGER x AFTER INSERT ON {table} BEGIN {body}; END;");
            std::fs::write(&t.0, after(&b, &sql)).unwrap();
            let o = sqlite_parcheck::check_file(&t.0).unwrap();
            assert_eq!(sqlite_verdict(&t.0).is_err(), fails && table != "t", "{sql}");
            assert!(o.errors.is_empty() && o.incomplete == (table != "t"), "{sql}: {:?} {:?}", o.errors, o.notes);
        }
    }
}
