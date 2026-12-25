//! Tables of polygons, which are R-Trees inside. SQLite has no check for them, so that these tests need one of their own.
mod common;
use common::*;
use rayon::prelude::*;
use rusqlite::{Connection, params};
use std::collections::BTreeMap;

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Corners in any order, in one of the forms that SQLite takes.
fn polygon(r: &mut Rng) -> rusqlite::types::Value {
    let (x, y, size) = (r.below(8000) as f32 / 8.0 - 300.0, r.below(8000) as f32 / 8.0 - 700.0, 1 + r.below(400));
    let n = 3 + r.below(6);
    let corners: Vec<[f32; 2]> =
        (0..n).map(|_| [x + r.below(size) as f32 / 16.0, y + r.below(size) as f32 / 16.0]).collect();
    if r.below(2) == 0 {
        let list = corners.iter().chain(&corners[..1]).map(|[x, y]| format!("[{x},{y}]")).collect::<Vec<_>>();
        return format!("[{}]", list.join(",")).into();
    }
    let little = r.below(2) == 1;
    let mut out = vec![u8::from(little), 0, 0, n as u8];
    out.extend(corners.iter().flatten().flat_map(|v| if little { v.to_le_bytes() } else { v.to_be_bytes() }));
    out.into()
}

fn table(rows: usize, columns: &str, seed: u64) -> Vec<u8> {
    let t = Temp::new("geopoly");
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(&format!(
        "PRAGMA page_size = 1024; PRAGMA synchronous = OFF; CREATE VIRTUAL TABLE r USING geopoly{columns}; BEGIN"
    ))
    .unwrap();
    let mut r = Rng(seed);
    let more = columns.contains("name");
    for i in 0..rows {
        let id = if i % 50 == 0 { r.bits() as i64 } else { i as i64 };
        c.execute("INSERT OR REPLACE INTO r(rowid, _shape) VALUES (?, ?)", params![id, polygon(&mut r)]).unwrap();
        let other = r.below(i + 1) as i64;
        match r.below(20) {
            0..3 => c.execute("DELETE FROM r WHERE rowid = ?", [other]),
            3 => c.execute("UPDATE r SET _shape = ? WHERE rowid = ?", params![polygon(&mut r), other]),
            4 => c.execute("UPDATE OR REPLACE r SET rowid = ? WHERE rowid = ?", [other + 5000, other]),
            5 if more => c.execute("UPDATE r SET name = 'x' WHERE rowid = ?", [other]),
            _ => Ok(0),
        }
        .unwrap();
    }
    c.execute_batch("COMMIT").unwrap();
    drop(c);
    std::fs::read(&t.0).unwrap()
}

fn tables() -> Vec<(String, Vec<u8>)> {
    let all =
        [(0, ""), (1, "()"), (12, "(name)"), (70, "(name TEXT, \"b c\" INT NOT NULL DEFAULT 7)"), (900, "(a, name)")];
    all.iter().map(|(n, columns)| (format!("{n} rows {columns}"), table(*n, columns, *n as u64))).collect()
}

/// The nodes, in the simplest way: each is where `_parent` and `_rowid` say, and in the box that the node above has.
fn structure(c: &Connection) -> rusqlite::Result<Option<String>> {
    let pairs = |sql: &str| -> rusqlite::Result<BTreeMap<i64, i64>> {
        c.prepare(sql)?.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    };
    let mut parents = pairs("SELECT nodeno, parentnode FROM r_parent")?;
    let mut rows = pairs("SELECT rowid, nodeno FROM r_rowid")?;
    let page = |no: i64| c.query_row("SELECT data FROM r_node WHERE nodeno = ?", [no], |r| r.get::<_, Vec<u8>>(0));
    let depth = page(1)?[1];
    let mut todo = vec![(1, depth, [f32::MIN, f32::MAX, f32::MIN, f32::MAX])];
    while let Some((no, depth, outer)) = todo.pop() {
        let p = page(no)?;
        for cell in p[4..].as_chunks::<24>().0.iter().take(usize::from(p[2]) << 8 | usize::from(p[3])) {
            let id = i64::from_be_bytes(cell[..8].try_into().unwrap());
            let e: Vec<f32> = cell[8..].chunks(4).map(|b| f32::from_be_bytes(b.try_into().unwrap())).collect();
            let inside = e[0] >= outer[0] && e[1] <= outer[1] && e[2] >= outer[2] && e[3] <= outer[3];
            if !inside || !(e[0] <= e[1] && e[2] <= e[3]) {
                return Ok(Some(format!("the box of {id} in node {no} is wrong")));
            }
            let list = if depth == 0 { &mut rows } else { &mut parents };
            if list.remove(&id) != Some(no) {
                return Ok(Some(format!("{id} should not be in node {no}")));
            }
            if depth > 0 {
                todo.push((id, depth - 1, [e[0], e[1], e[2], e[3]]));
            }
        }
    }
    Ok((!parents.is_empty() || !rows.is_empty()).then(|| "something is missing in the tree".to_string()))
}

/// Shows that the table is damaged: SQLite does not find something with the tree that it finds without it, or cannot
/// delete the rows, or computes another box than the one in the tree.
fn harm(b: &[u8]) -> Option<String> {
    let t = Temp::new("harm");
    std::fs::write(&t.0, b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    let ids = |sql: &str, polygon: Option<&[u8]>| -> rusqlite::Result<Vec<i64>> {
        let mut s = c.prepare(sql)?;
        let args: Vec<_> = polygon.into_iter().collect();
        let mut ids =
            s.query_map(rusqlite::params_from_iter(args), |r| r.get(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        ids.sort_unstable();
        Ok(ids)
    };
    let look = || -> rusqlite::Result<Option<String>> {
        if ids("SELECT rowid FROM r", None)? != ids("SELECT rowid FROM r_rowid", None)? {
            return Ok(Some("other rows".into()));
        }
        let mut s = c.prepare("SELECT rowid, a0, geopoly_bbox(a0) FROM r_rowid")?;
        let mut rows = s.query([])?;
        let (mut boxes, mut n) = (BTreeMap::new(), 0);
        while let Some(r) = rows.next()? {
            let (id, Ok(polygon), Ok(around)) = (r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1), r.get::<_, Vec<u8>>(2))
            else {
                return Ok(Some("no polygon".into()));
            };
            boxes.insert(id, around);
            n += 1;
            if n % 10 == 1 {
                let with = ids("SELECT rowid FROM r WHERE geopoly_overlap(_shape, ?)", Some(&polygon))?;
                if with != ids("SELECT rowid FROM r WHERE geopoly_overlap(+_shape, ?)", Some(&polygon))? {
                    return Ok(Some(format!("not everything that overlaps row {id} is found")));
                }
            }
        }
        let mut s = c.prepare("SELECT data FROM r_node n WHERE nodeno NOT IN (SELECT parentnode FROM r_parent)")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let page: Vec<u8> = r.get(0)?;
            for cell in page[4..].as_chunks::<24>().0.iter().take(usize::from(page[3])) {
                let number = |b: &[u8]| f32::from_be_bytes(b.try_into().unwrap());
                let ends: Vec<f32> = cell[8..].chunks(4).map(number).collect();
                let Some(b) = boxes.get(&i64::from_be_bytes(cell[..8].try_into().unwrap())) else {
                    return Ok(Some("a row is missing".into()));
                };
                // Four corners: the first one is the least, the third one the greatest.
                let at = |i: usize| f32::from_ne_bytes(b[4 + 4 * i..8 + 4 * i].try_into().unwrap());
                if ends != [at(0), at(4), at(1), at(5)] {
                    return Ok(Some("another box".into()));
                }
            }
        }
        structure(&c)
    };
    match look() {
        Err(e) => return Some(e.to_string()),
        Ok(Some(e)) => return Some(e),
        Ok(None) => {}
    }
    // Rows can be added, and all can be deleted.
    let n = ids("SELECT rowid FROM r", None).unwrap().len();
    let add = c.execute_batch("INSERT INTO r(_shape) VALUES ('[[0,0],[9,0],[9,9],[0,0]]')").err();
    let left = || c.query_row("SELECT count(*) FROM r_rowid", [], |r| r.get::<_, i64>(0)).unwrap();
    match (add, c.execute("DELETE FROM r", [])) {
        (Some(e), _) | (_, Err(e)) => Some(e.to_string()),
        (_, Ok(deleted)) => (deleted != n + 1 || left() != 0).then(|| "rows remain".to_string()),
    }
}

/// How many are sound, damaged for both, and damaged only here, which has to be proven.
fn compare(variants: Vec<(String, Vec<u8>)>) -> [usize; 3] {
    let one = |(what, b): (String, Vec<u8>)| {
        let t = Temp::new("variant");
        std::fs::write(&t.0, &b).unwrap();
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        let theirs = sqlite_verdict(&t.0);
        let text = || format!("{what}: {:?} {:?}, SQLite: {theirs:?}", o.errors, o.notes);
        match (o.error_count == 0 && !o.incomplete, theirs == Ok(vec![])) {
            (true, true) => {
                assert!(harm(&b).is_none(), "{}: {:?}", text(), harm(&b));
                0
            }
            (false, false) => 1,
            (false, true) if o.error_count > 0 && harm(&b).is_some() => 2,
            _ => panic!("{}", text()),
        }
    };
    let mut n = [0; 3];
    variants.into_par_iter().map(one).collect::<Vec<usize>>().into_iter().for_each(|kind| n[kind] += 1);
    println!("{n:?}");
    n
}

fn after(b: &[u8], sql: &str) -> Vec<u8> {
    let t = Temp::new("after");
    std::fs::write(&t.0, b).unwrap();
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch(&format!("PRAGMA writable_schema = 1; {sql}")).unwrap_or_else(|e| panic!("{sql}: {e}"));
    drop(c);
    std::fs::read(&t.0).unwrap()
}

#[test]
fn sound_tables() {
    let all = tables();
    let n = all.len();
    assert_eq!(compare(all), [n, 0, 0]);
}

#[test]
fn damaged_tables() {
    let triangle = "x'0100000300000000000000000000803f000000000000803f0000803f'";
    let one = "WHERE rowid = (SELECT max(rowid) FROM r_rowid)";
    let mut changes: Vec<String> = [
        "DELETE FROM r_node WHERE nodeno = (SELECT max(nodeno) FROM r_node)",
        "UPDATE r_node SET data = zeroblob(960) WHERE nodeno = 1",
        "DELETE FROM r_parent",
        "INSERT INTO r_rowid(rowid, nodeno) VALUES (77777, 1)",
        "DROP TABLE r_parent",
    ]
    .map(String::from)
    .to_vec();
    for new in [triangle, "NULL", "7", "x''", "x'01'", "x'01000000'", "substr(a0, 1, length(a0) - 1)", "a0 || x'00'"] {
        changes.push(format!("UPDATE r_rowid SET a0 = CAST({new} AS BLOB) {one}"));
    }
    changes.push(format!("UPDATE r_rowid SET nodeno = nodeno + 1 {one}"));
    changes.push(format!("DELETE FROM r_rowid {one}"));
    let mut variants = vec![];
    for (name, b) in tables() {
        variants.extend(changes.iter().map(|c| (format!("{name}: {c}"), after(&b, c))));
    }
    let n = compare(variants);
    assert!(n[0] > 5 && n[2] > 40, "{n:?}");
}

/// Single bytes in the nodes and in the polygons.
#[test]
fn damaged_bytes() {
    let all = tables();
    let mut r = Rng(env("FUZZ_SEED", 1));
    let mut variants = vec![];
    for i in 0..env("FUZZ_ROUNDS", 600) {
        let (name, b) = &all[1 + r.below(all.len() - 1)];
        let t = Temp::new("bytes");
        std::fs::write(&t.0, b).unwrap();
        let c = Connection::open(&t.0).unwrap();
        let (table, id, column) = [("r_node", "nodeno", "data"), ("r_rowid", "rowid", "a0")][r.below(2)];
        let n: i64 = c.query_row(&format!("SELECT count(*) FROM {table}"), [], |x| x.get(0)).unwrap();
        let sql = format!("SELECT {id}, {column} FROM {table} ORDER BY 1 LIMIT 1 OFFSET {}", r.below(n as usize));
        let (row, mut data): (i64, Vec<u8>) = c.query_row(&sql, [], |x| Ok((x.get(0)?, x.get(1)?))).unwrap();
        let used = if table == "r_node" { 4 + 24 * usize::from(data[3]) } else { data.len() };
        let at = r.below(used.min(data.len()));
        let old = data[at];
        data[at] = [r.bits() as u8, old.wrapping_add(1), old.wrapping_sub(1), old ^ 0x80][r.below(4)];
        c.execute(&format!("UPDATE {table} SET {column} = ? WHERE {id} = ?"), params![data, row]).unwrap();
        drop(c);
        let what = format!("{i}: {name}: {table} {row}, byte {at} was {old} and is {}", data[at]);
        variants.push((what, std::fs::read(&t.0).unwrap()));
    }
    let of = variants.len();
    let n = compare(variants);
    assert!(n[0] > of / 50 && n[2] > of / 2, "{n:?}");
}

#[test]
fn messages() {
    let b = table(70, "(name)", 3);
    let id: i64 = {
        let t = Temp::new("messages");
        std::fs::write(&t.0, &b).unwrap();
        let c = Connection::open(&t.0).unwrap();
        c.query_row("SELECT max(rowid) FROM r_rowid", [], |r| r.get(0)).unwrap()
    };
    let errors = |sql: &str| {
        let t = Temp::new("messages");
        std::fs::write(&t.0, after(&b, sql)).unwrap();
        sqlite_parcheck::check_file(&t.0).unwrap().errors
    };
    let triangle = "x'0100000300000000000000000000803f000000000000803f0000803f'";
    let found = errors(&format!("UPDATE r_rowid SET a0 = {triangle} WHERE rowid = {id}"));
    assert_eq!(found, [format!("r: the box of row {id} in the tree is not the one around its polygon")]);
    let found = errors(&format!("UPDATE r_rowid SET a0 = NULL WHERE rowid = {id}"));
    assert_eq!(found, [format!("r: row {id} has no valid polygon")]);
}

/// The same definitions are accepted.
#[test]
fn parameters() {
    let more = |n: usize| format!("({})", (0..n).map(|i| format!("c{i}")).collect::<Vec<_>>().join(", "));
    let lists = [
        "",
        "()",
        "(a)",
        "(a, b)",
        "(a,,b)",
        "(a, a)",
        "(a, A)",
        "(_shape)",
        "(\"_Shape\")",
        "(a INT)",
        "(a, +b)",
        "(+a)",
        "(a DEFAULT 5)",
        "(a NOT NULL)",
        "('a')",
        "([a b])",
        "(a b c)",
        "(1)",
        "(select)",
        "(key)",
        "(a",
        "(a) x",
        "(a);",
        "(a CHECK (a > 1))",
        "(a COLLATE nocase)",
        "(a COLLATE missing)",
        "(a, b, c, d, e)",
    ];
    let many = [more(99), more(100), more(101)];
    for list in lists.into_iter().chain(many.iter().map(String::as_str)) {
        let t = Temp::new("parameters");
        let c = Connection::open(&t.0).unwrap();
        let sql = format!("CREATE VIRTUAL TABLE r USING geopoly{list}");
        let accepted = c.execute_batch(&sql).is_ok();
        if !accepted {
            c.execute_batch("CREATE VIRTUAL TABLE r USING geopoly(a); PRAGMA writable_schema = 1").unwrap();
            c.execute("UPDATE sqlite_schema SET sql = ? WHERE name = 'r'", [&sql]).unwrap();
        }
        drop(c);
        let o = sqlite_parcheck::check_file(&t.0).unwrap();
        let theirs = sqlite_verdict(&t.0);
        let text = format!("{sql}: {accepted}, {:?} {:?}, SQLite: {theirs:?}", o.errors, o.notes);
        assert_eq!(o.error_count == 0 && !o.incomplete, theirs == Ok(vec![]), "{text}");
    }
}
