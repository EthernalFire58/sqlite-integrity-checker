//! Every value of every number that describes a page, one after the other: the verdict must be
//! that of SQLite each time, in both directions.
mod common;
use common::*;
use rusqlite::Connection;
use sqlite_parcheck::check_file;

const PAGE: usize = 512;

/// Creates a database whose pages have some reserved bytes at their end.
fn file(reserved: usize, sql: &str) -> Vec<u8> {
    let t = Temp::new("pages");
    let run = |sql: &str| Connection::open(&t.0).unwrap().execute_batch(sql).unwrap();
    let auto_vacuum = sql.split(';').next().filter(|s| s.contains("auto_vacuum")).unwrap_or_default();
    run(&format!("PRAGMA page_size = {PAGE}; {auto_vacuum}; PRAGMA user_version = 1"));
    let mut b = std::fs::read(&t.0).unwrap();
    b[20] = reserved as u8;
    set(&mut b, 105, 2, PAGE - reserved);
    std::fs::write(&t.0, b).unwrap();
    run(sql);
    let b = std::fs::read(&t.0).unwrap();
    assert_eq!((usize::from(b[20]), get(&b, 16, 2)), (reserved, PAGE));
    b
}

fn get(b: &[u8], at: usize, n: usize) -> usize {
    b[at..at + n].iter().fold(0, |x, &y| x << 8 | usize::from(y))
}

fn set(b: &mut [u8], at: usize, n: usize, v: usize) {
    b[at..at + n].copy_from_slice(&(v as u64).to_be_bytes()[8 - n..]);
}

/// Rows of many sizes, some with overflow pages, and gaps where rows were deleted.
fn sample(reserved: usize, pragma: &str) -> Vec<u8> {
    file(
        reserved,
        &format!(
            "{pragma}; CREATE TABLE t(a INTEGER PRIMARY KEY, b, c); CREATE INDEX i ON t(b, c);
         CREATE TABLE w(k PRIMARY KEY, v) WITHOUT ROWID; CREATE TABLE gone(x);
         WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 60)
           INSERT INTO t SELECT x, printf('%.*c', x * 7 % 50, 'x') || x, x * 1000 FROM n;
         INSERT INTO t VALUES (100, printf('%.*c', 1500, 'y'), 1), (101, printf('%.*c', 1011, 'z'), NULL);
         INSERT INTO w SELECT b, a FROM t; INSERT INTO gone SELECT zeroblob(400) FROM t; DELETE FROM gone;
         DELETE FROM t WHERE a % 5 = 2; DELETE FROM w WHERE v % 7 = 3;"
        ),
    )
}

/// The first page of each type, and where its header begins.
fn typical_pages(b: &[u8]) -> Vec<usize> {
    let mut at: Vec<usize> = vec![];
    for p in (PAGE..b.len()).step_by(PAGE) {
        let kind = |p: usize| (b[p], get(b, p + 1, 2) > 0);
        if [2, 5, 10, 13].contains(&b[p]) && get(b, p + 3, 2) > 1 && !at.iter().any(|&q| kind(q) == kind(p)) {
            at.push(p);
        }
    }
    assert!(at.len() >= 5, "{at:?}");
    at
}

#[test]
fn every_value_in_page_headers() {
    page_headers(0);
    page_headers(20);
}

fn page_headers(reserved: usize) {
    let b = sample(reserved, "");
    assert_eq!(compare(&[("unchanged".into(), b.clone())]), 1);
    let mut variants = vec![];
    for p in typical_pages(&b) {
        let mut fields = vec![("first free block", p + 1, 2), ("cells", p + 3, 2), ("content", p + 5, 2)];
        let cells = p + if b[p] < 10 { 12 } else { 8 };
        fields.extend([("fragments", p + 7, 1), ("first cell", cells, 2), ("second cell", cells + 2, 2)]);
        let free = p + get(&b, p + 1, 2);
        if free != p {
            fields.extend([("next free block", free, 2), ("size of free block", free + 2, 2)]);
        }
        for (name, at, n) in fields {
            for v in (0..PAGE + 8).chain([65535, 65534, 32768, 1024]).filter(|v| *v < 1 << (8 * n)) {
                let mut c = b.clone();
                set(&mut c, at, n, v);
                variants.push((format!("page {}, type {}: {name} = {v}", p / PAGE + 1, b[p]), c));
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
}

#[test]
fn every_value_in_cells() {
    let b = sample(12, "");
    let mut variants = vec![];
    for p in typical_pages(&b) {
        let cell = p + get(&b, p + if b[p] < 10 { 12 } else { 8 } + 2, 2);
        for at in cell..cell + 14 {
            for v in 0..256 {
                let mut c = b.clone();
                c[at] = v as u8;
                variants.push((format!("page {}, type {}: byte {} of cell = {v}", p / PAGE + 1, b[p], at - cell), c));
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
}

#[test]
fn every_value_in_the_file_header() {
    let b = sample(0, "");
    let mut variants = vec![];
    for at in 0..100 {
        for v in 0..256 {
            let mut c = b.clone();
            c[at] = v as u8;
            variants.push((format!("header byte {at} = {v}, was {}", b[at]), c));
        }
    }
    // The end of the file at any place, and more pages than the header says.
    for len in (0..b.len()).step_by(61).chain((1..5).map(|n| b.len() - n * PAGE)) {
        variants.push((format!("{len} of {} bytes", b.len()), b[..len].to_vec()));
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
}

/// Free blocks must be in order, with at least four bytes between them.
#[test]
fn split_free_blocks() {
    let b = sample(0, "");
    let mut variants = vec![];
    for p in (PAGE..b.len()).step_by(PAGE) {
        let free = p + get(&b, p + 1, 2);
        if ![2, 5, 10, 13].contains(&b[p]) || free == p || get(&b, free + 2, 2) < 20 {
            continue;
        }
        let (next, size) = (get(&b, free, 2), get(&b, free + 2, 2));
        for gap in 0..8 {
            for first in 3..6 {
                let mut c = b.clone();
                let second = free + first + gap;
                set(&mut c, free + 2, 2, first);
                set(&mut c, free, 2, second - p);
                set(&mut c, second, 2, next);
                set(&mut c, second + 2, 2, size - first - gap);
                c[p + 7] += gap as u8;
                variants.push((format!("page {}: free blocks {gap} bytes apart, size {first}", p / PAGE + 1), c));
            }
        }
    }
    let sound = compare(&variants);
    assert!(sound > 0 && sound < variants.len(), "{sound} of {}", variants.len());
}

/// All pages that hold b-trees, apart from the one of the schema.
fn trees(b: &[u8]) -> Vec<usize> {
    (PAGE..b.len()).step_by(PAGE).filter(|&p| [2, 5, 10, 13].contains(&b[p]) && get(b, p + 3, 2) > 0).collect()
}

fn pointers(b: &[u8], p: usize) -> Vec<usize> {
    let first = p + if b[p] < 10 { 12 } else { 8 };
    (0..get(b, p + 3, 2)).map(|i| first + 2 * i).collect()
}

/// Tables without an index, so that nothing but the order can be wrong, and indexes with equal and
/// with descending keys.
fn ordered() -> Vec<u8> {
    file(
        0,
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b); CREATE TABLE u(a, b); CREATE INDEX i ON u(a DESC, b);
         CREATE UNIQUE INDEX j ON u(b); CREATE TABLE w(k, v, PRIMARY KEY (k, v)) WITHOUT ROWID;
         WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 90)
           INSERT INTO t SELECT x * 2, zeroblob(x % 40) FROM n;
         INSERT INTO u SELECT a / 6, 'text' || a FROM t; INSERT INTO w SELECT a / 9, 'text' || a FROM t;",
    )
}

/// Entries in the wrong order, on one page and across pages.
#[test]
fn order_of_entries() {
    let b = ordered();
    let mut variants = vec![("unchanged".into(), b.clone())];
    for p in trees(&b) {
        let ptrs = pointers(&b, p);
        for (i, w) in ptrs.windows(2).enumerate() {
            // Both entries stay intact; only their places on the page are exchanged.
            let mut c = b.clone();
            c.copy_within(w[0]..w[0] + 2, w[1]);
            c[w[0]..w[0] + 2].copy_from_slice(&b[w[1]..w[1] + 2]);
            variants.push((format!("page {}, type {}: entries {i} and {} swapped", p / PAGE + 1, b[p], i + 1), c));
        }
        for (i, &ptr) in ptrs.iter().enumerate() {
            // The rowid of a row or the number that separates two pages, both of one byte here.
            let at = p + get(&b, ptr, 2) + if b[p] == 5 { 4 } else { 1 };
            if b[p] < 5 || b[p] == 10 || b[at] > 125 {
                continue;
            }
            for v in [0, 1, b[at] - 2, b[at] - 1, b[at] + 1, b[at] + 2, 127] {
                let mut c = b.clone();
                c[at] = v;
                variants.push((format!("page {}, type {}: entry {i}: {} is now {v}", p / PAGE + 1, b[p], b[at]), c));
            }
        }
    }
    let kinds: std::collections::BTreeSet<u8> = trees(&b).iter().map(|&p| b[p]).collect();
    assert_eq!(kinds.into_iter().collect::<Vec<_>>(), [2, 5, 10, 13]);
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 1 && sound < variants.len() / 2);
}

/// A tree whose branches have different depths: all rows are there, and in order.
#[test]
fn unequal_depth() {
    let b = ordered();
    let mut variants = vec![];
    for p in trees(&b).into_iter().filter(|&p| b[p] == 13) {
        let ptrs = pointers(&b, p);
        if get(&b, p + 1, 2) > 0 || ptrs.len() < 2 {
            continue;
        }
        // Each row by itself: its bytes, from its offset to the next used byte.
        let mut offsets: Vec<usize> = ptrs.iter().map(|&q| get(&b, q, 2)).collect();
        offsets.sort_unstable();
        let row = |ptr: usize| {
            let from = get(&b, ptr, 2);
            let to = offsets.iter().copied().find(|&o| o > from).unwrap_or(PAGE);
            b[p + from..p + to].to_vec()
        };
        let leaf = |ptrs: &[usize]| {
            let mut page = vec![0; PAGE];
            let mut end = PAGE;
            page[0] = 13;
            set(&mut page, 3, 2, ptrs.len());
            for (i, &ptr) in ptrs.iter().enumerate() {
                let r = row(ptr);
                end -= r.len();
                page[end..end + r.len()].copy_from_slice(&r);
                set(&mut page, 8 + 2 * i, 2, end);
            }
            set(&mut page, 5, 2, end);
            page
        };
        let (left, right) = ptrs.split_at(ptrs.len() / 2);
        let pages = b.len() / PAGE;
        // The page becomes one with two children, which have its rows.
        let mut top = vec![0; PAGE];
        top[0] = 5;
        set(&mut top, 3, 2, 1);
        set(&mut top, 5, 2, PAGE - 5);
        set(&mut top, 8, 4, pages + 2);
        set(&mut top, 12, 2, PAGE - 5);
        set(&mut top, PAGE - 5, 4, pages + 1);
        top[PAGE - 1] = b[p + get(&b, left[left.len() - 1], 2) + 1];
        if top[PAGE - 1] > 127 {
            continue;
        }
        let mut c = b.clone();
        c[p..p + PAGE].copy_from_slice(&top);
        c.extend(leaf(left));
        c.extend(leaf(right));
        set(&mut c, 28, 4, pages + 2);
        variants.push((format!("page {} has children", p / PAGE + 1), c));
        // The same rows on a single rewritten page are fine.
        let mut c = b.clone();
        c[p..p + PAGE].copy_from_slice(&leaf(&ptrs));
        variants.push((format!("page {} rewritten", p / PAGE + 1), c));
    }
    assert!(variants.len() > 6);
    assert_eq!(compare(&variants), variants.len() / 2);
}

/// The pointer map, the list of unused pages, and the header of the file.
#[test]
fn every_byte_of_maps() {
    let mut variants = vec![];
    for pragma in ["PRAGMA auto_vacuum = FULL", "PRAGMA auto_vacuum = INCREMENTAL"] {
        let b = sample(8, pragma);
        assert_eq!(b.len() / PAGE, get(&b, 28, 4));
        let map = 5 * (b.len() / PAGE - 2);
        let list = PAGE * get(&b, 32, 4).saturating_sub(1);
        let ranges = [PAGE..PAGE + map, 32..40, 52..56, 64..68, list..list + if list > 0 { 40 } else { 0 }];
        for at in ranges.into_iter().flatten() {
            for v in [b[at] ^ 1, b[at] ^ 2, b[at].wrapping_add(1), b[at].wrapping_sub(1), 0, 255] {
                let mut c = b.clone();
                c[at] = v;
                variants.push((format!("{pragma}: byte {at} = {v}, was {}", b[at]), c));
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
}

/// Only the root of an empty tree has no cells. The tree of the schema is an exception: when page 1
/// is full, all of its cells move to a new page below it.
#[test]
fn pages_without_cells() {
    let sql = "CREATE TABLE t(a); CREATE INDEX i ON t(a);";
    let mut variants = vec![];
    for (rows, sql) in [("one row", format!("{sql} INSERT INTO t VALUES (1)")), ("no rows", sql.to_string())] {
        let b = file(0, &sql);
        for (page, inner) in [(1, 5), (2, 5), (3, 2)] {
            // Moves the content of the page below new ones that have only a right child.
            for levels in [1, 2, 3, 19, 20, 21, 40] {
                let mut c = b.clone();
                let mut top = page;
                for _ in 1..levels {
                    let next = c.len() / PAGE + 1;
                    let (at, hdr) = ((top - 1) * PAGE, if top == 1 { 100 } else { 0 });
                    c.resize(c.len() + PAGE, 0);
                    c[at + hdr..at + PAGE].fill(0);
                    c[at + hdr] = inner;
                    set(&mut c, at + hdr + 5, 2, PAGE);
                    set(&mut c, at + hdr + 8, 4, next);
                    top = next;
                }
                let (from, to) = ((page - 1) * PAGE, (top - 1) * PAGE);
                if page == 1 && levels > 1 {
                    // The header of page 1 takes 100 bytes, which the new page has as a gap.
                    let cells = get(&b, 103, 2);
                    c[to..to + 8 + 2 * cells].copy_from_slice(&b[100..108 + 2 * cells]);
                    let content = get(&b, 105, 2);
                    c[to + content..to + PAGE].copy_from_slice(&b[content..PAGE]);
                } else {
                    c[to..to + PAGE].copy_from_slice(&b[from..from + PAGE]);
                }
                let pages = c.len() / PAGE;
                set(&mut c, 28, 4, pages);
                if rows == "no rows" && page == 3 && (2..=20).contains(&levels) {
                    // SQLite does not look into the index of an empty table, but it cannot use it.
                    let t = Temp::new("unusable");
                    std::fs::write(&t.0, &c).unwrap();
                    assert!(check_file(&t.0).unwrap().errors[0].contains("page without cells"));
                    let e = Connection::open(&t.0).unwrap().execute("INSERT INTO t VALUES (1)", []).unwrap_err();
                    assert!(e.to_string().contains("malformed"), "{e}");
                    continue;
                }
                variants.push((format!("{rows}, page {page}, {levels} levels"), c));
            }
        }
    }
    // Unchanged ones, and page 1 above a single other page.
    assert_eq!(compare(&variants), 2 * 3 + 2);
}

/// Ways to store some value: serial type and bytes.
type Stored = (u8, Vec<u8>);

fn every_way(i: i64) -> Vec<Stored> {
    let mut all = vec![];
    for (kind, n) in [(1, 1), (2, 2), (3, 3), (4, 4), (5, 6), (6, 8)] {
        if n == 8 || (i >> (8 * n - 1)) == i >> 63 {
            all.push((kind, i.to_be_bytes()[8 - n..].to_vec()));
        }
    }
    all.extend((0..=1).filter(|&x| x == i).map(|x| (8 + x as u8, vec![])));
    all.push((7, (i as f64).to_be_bytes().to_vec()));
    all
}

/// A leaf page with these cells, each a rowid (for tables) and the fields of a record.
fn leaf(kind: u8, cells: &[(&[u8], &[&Stored])]) -> Vec<u8> {
    let record = |fields: &[&Stored]| {
        let mut r = vec![fields.len() as u8 + 1];
        r.extend(fields.iter().map(|f| f.0));
        fields.iter().for_each(|f| r.extend(&f.1));
        r
    };
    leaf_of(kind, &cells.iter().map(|(id, fields)| (*id, record(fields))).collect::<Vec<_>>())
}

/// The same for any content.
fn leaf_of(kind: u8, cells: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    let mut p = vec![0; PAGE];
    let mut start = PAGE;
    for (i, (rowid, record)) in cells.iter().enumerate() {
        let mut cell = [&[record.len() as u8], *rowid, record].concat();
        // SQLite never makes a cell shorter than 4 bytes.
        cell.resize(cell.len().max(4), 0);
        start -= cell.len();
        p[start..start + cell.len()].copy_from_slice(&cell);
        set(&mut p, 8 + 2 * i, 2, start);
    }
    p[0] = kind;
    set(&mut p, 3, 2, cells.len());
    set(&mut p, 5, 2, start);
    p
}

fn many_values() -> Vec<Stored> {
    let mut values: Vec<Stored> =
        [0, 1, -1, 300, 1 << 53, (1 << 53) + 1, i64::MAX].into_iter().flat_map(every_way).collect();
    let real = |r: f64| (7, r.to_be_bytes().to_vec());
    values.extend([real(-0.0), real(1.5), real(f64::NAN), real(-f64::NAN), real(f64::INFINITY)]);
    values.extend([real(f64::NEG_INFINITY), real(9223372036854775808.0), real(-9223372036854775808.0)]);
    values.extend([(0, vec![]), (12, vec![]), (13, vec![]), (14, vec![b'1']), (15, vec![b'1']), (15, vec![b'x'])]);
    values.extend([(17, b"1.".to_vec()), (10, vec![]), (11, vec![])]);
    values
}

/// The same value can be stored in several ways, as an integer of any size or as a floating point
/// number. Everywhere all pairs: in the row, and in the entry of the index.
#[test]
fn every_way_to_store_a_value() {
    let values = many_values();
    let real = |r: f64| (7, r.to_be_bytes().to_vec());
    let rowids: Vec<Stored> =
        every_way(1).into_iter().chain(every_way(0)).chain([(0, vec![]), (15, vec![b'1'])]).collect();
    let mut variants = vec![];
    for ty in ["", "INTEGER", "REAL", "TEXT", "NUMERIC", "BLOB"] {
        for without in [false, true] {
            let sql = if without {
                format!("CREATE TABLE t(k PRIMARY KEY, a {ty}) WITHOUT ROWID")
            } else {
                format!("CREATE TABLE t(a {ty})")
            };
            let b = file(
                0,
                &format!("{sql}; CREATE INDEX i ON t(a); INSERT INTO t(a) VALUES (1)")
                    .replace("t(a) VALUES (1)", if without { "t VALUES (1, 1)" } else { "t VALUES (1)" }),
            );
            assert_eq!(b.len(), 3 * PAGE);
            let mut add = |row: &Stored, entry: &Stored, key: &Stored, id: &Stored| {
                let table = if without { leaf(10, &[(&[], &[key, row])]) } else { leaf(13, &[(&[1], &[row])]) };
                let index = leaf(10, &[(&[], &[entry, id])]);
                let what = format!("{ty:?} WITHOUT ROWID {without}: row {row:?} {key:?}, entry {entry:?} {id:?}");
                variants.push((what, [&b[..PAGE], &table, &index].concat()));
            };
            let one = (9, vec![]);
            for v in &values {
                values.iter().for_each(|w| add(v, w, &one, &one));
            }
            for id in &rowids {
                for v in [&one, &real(1.5), &(15, vec![b'x'])] {
                    add(v, v, &one, id);
                    add(v, v, id, id);
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 500 && sound < variants.len() / 2);
}

/// Two entries of an index in both orders: which value comes first, and which are duplicates?
#[test]
fn order_of_stored_values() {
    let values = many_values();
    let (one, two) = ((9, vec![]), (1, vec![2]));
    let mut variants = vec![];
    for unique in ["", "UNIQUE"] {
        for desc in ["", "DESC"] {
            let b = file(
                0,
                &format!("CREATE TABLE t(a); CREATE {unique} INDEX i ON t(a {desc}); INSERT INTO t VALUES (1), (2)"),
            );
            for v in &values {
                for w in &values {
                    let table = leaf(13, &[(&[1], &[v]), (&[2], &[w])]);
                    for (entries, order) in [([(v, &one), (w, &two)], "1, 2"), ([(w, &two), (v, &one)], "2, 1")] {
                        let [(a, m), (c, n)] = entries;
                        let index = leaf(10, &[(&[], &[a, m]), (&[], &[c, n])]);
                        let what = format!("{unique} {desc}: {v:?}, {w:?} in the order {order}");
                        variants.push((what, [&b[..PAGE], &table, &index].concat()));
                    }
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 500 && sound < variants.len() * 2 / 3);
}

/// The order of two texts, many of them invalid, in every encoding and with every collation.
#[test]
fn order_of_texts() {
    let mut variants = vec![];
    for enc in ["UTF-8", "UTF-16le", "UTF-16be"] {
        // Units of text; the last are invalid in most places.
        let units: Vec<Vec<u8>> = match enc {
            "UTF-8" => [&b"a"[..], b"B", b" ", b"\xc3\xa9", b"\xff", b"\xc3"].map(<[u8]>::to_vec).to_vec(),
            _ => [0x61u16, 0x42, 0x20, 0xe9, 0xd839, 0xdc42]
                .map(|u| if enc == "UTF-16le" { u.to_le_bytes() } else { u.to_be_bytes() }.to_vec())
                .to_vec(),
        };
        let mut texts = vec![vec![]];
        texts.extend(units.iter().cloned());
        texts.extend(units.iter().flat_map(|a| units.iter().map(|b| [&a[..], b].concat())));
        // Half a unit.
        texts.extend([vec![b'a'], vec![b'a', 0, b'b'], vec![0, b'a', 0]]);
        texts.dedup();
        for coll in ["BINARY", "NOCASE", "RTRIM"] {
            let b = file(
                0,
                &format!(
                    "PRAGMA encoding = '{enc}'; CREATE TABLE t(a COLLATE {coll}); CREATE UNIQUE INDEX i ON t(a);
                     INSERT INTO t VALUES (1), (2)"
                ),
            );
            let stored = |t: &Vec<u8>| (13 + 2 * t.len() as u8, t.clone());
            let (one, two) = ((9, vec![]), (1, vec![2]));
            for v in &texts {
                for w in &texts {
                    let (a, c) = (stored(v), stored(w));
                    let table = leaf(13, &[(&[1], &[&a]), (&[2], &[&c])]);
                    let index = leaf(10, &[(&[], &[&a, &one]), (&[], &[&c, &two])]);
                    variants
                        .push((format!("{enc} {coll}: {v:02x?} < {w:02x?}"), [&b[..PAGE], &table, &index].concat()));
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 3000 && sound < variants.len() * 2 / 3);
}

/// Every stored form in columns with every kind of restriction.
#[test]
fn stored_values_and_types() {
    let mut variants = vec![];
    for strict in ["", "STRICT"] {
        for ty in ["ANY", "INT", "INTEGER", "REAL", "TEXT", "BLOB"] {
            for rule in ["", "NOT NULL", "CHECK (a > 0)", "CHECK (a IS NULL)", "CHECK (typeof(a) <> 'integer')"] {
                let b = file(0, &format!("CREATE TABLE t(a {ty} {rule}) {strict}"));
                for v in many_values() {
                    let what = format!("{ty} {rule} {strict}: {v:?}");
                    variants.push((what, [&b[..PAGE], &leaf(13, &[(&[1], &[&v])])].concat()));
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 200 && sound < variants.len() * 3 / 4);
}

/// All records of up to four bytes that have meaning somewhere in a record.
#[test]
fn every_short_record() {
    let bytes = [0, 1, 2, 3, 4, 5, 8, 9, 10, 13, 0x80, 0x81, 0xff];
    let mut records: Vec<Vec<u8>> = vec![vec![]];
    let mut from = 0;
    for _ in 0..4 {
        let to = records.len();
        for i in from..to {
            records.extend(bytes.map(|b| [&records[i][..], &[b]].concat()));
        }
        from = to;
    }
    let one = file(0, "CREATE TABLE t(a, b DEFAULT 5)");
    let two = file(0, "CREATE TABLE t(a); CREATE INDEX i ON t(a)");
    let three = file(0, "CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID");
    let row = leaf(13, &[(&[1], &[&(9, vec![])])]);
    let mut variants = vec![];
    for r in records {
        variants.push((format!("row {r:?}"), [&one[..PAGE], &leaf_of(13, &[(&[1], r.clone())])].concat()));
        variants.push((format!("entry {r:?}"), [&two[..PAGE], &row, &leaf_of(10, &[(&[], r.clone())])].concat()));
        variants.push((format!("WITHOUT ROWID {r:?}"), [&three[..PAGE], &leaf_of(10, &[(&[], r)])].concat()));
    }
    let sound = compare_except(&variants, |errors| {
        errors.len() == 1 && (errors[0].contains("record") || errors[0].contains("wrong number of values"))
    });
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 50 && sound < variants.len() / 2);
}
