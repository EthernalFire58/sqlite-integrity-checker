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

/// Compares the verdicts on variants in parts, as all of them together would not fit in the memory of a
/// 32-bit process.
#[derive(Default)]
struct Parts {
    variants: Vec<(String, Vec<u8>)>,
    count: usize,
    sound: usize,
    /// SQLite may accept a last page that is cut, or report an I/O error.
    may_be_cut: bool,
}

impl Parts {
    fn push(&mut self, variant: (String, Vec<u8>)) {
        self.variants.push(variant);
        if self.variants.len() == 2000 {
            self.compare();
        }
    }

    fn compare(&mut self) {
        let v = std::mem::take(&mut self.variants);
        self.count += v.len();
        self.sound += if self.may_be_cut { compare_except(&v, |errors| errors.is_empty()) } else { compare(&v) };
    }

    fn finish(mut self) {
        self.compare();
        println!("{} variants, {} of them sound", self.count, self.sound);
        assert!(self.sound > 0 && self.sound < self.count);
    }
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
    let mut variants = Parts::default();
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
    variants.finish();
}

#[test]
fn every_value_in_cells() {
    let b = sample(12, "");
    let mut variants = Parts::default();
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
    variants.finish();
}

#[test]
fn every_value_in_the_file_header() {
    let b = sample(0, "");
    let mut variants = Parts { may_be_cut: true, ..Parts::default() };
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
    // The number of pages counts only if the same version of SQLite wrote it that made the last change.
    let pages = b.len() / PAGE;
    for n in [0, 1, 2, pages - 1, pages, pages + 1, pages + 1000, 0x7fff_ffff, 0xffff_ffff] {
        for change in [0, 1, 0xffff_ffff] {
            let mut c = b.clone();
            set(&mut c, 28, 4, n);
            set(&mut c, 92, 4, change ^ get(&b, 24, 4));
            variants.push((format!("{n} instead of {pages} pages, change counter {change}"), c));
        }
    }
    variants.finish();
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
            for v in [0, 1, b[at].wrapping_sub(2), b[at] - 1, b[at] + 1, b[at] + 2, 127] {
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

/// The first and the last entries of every map, in a database that has several.
#[test]
fn several_maps() {
    let mut variants = vec![];
    for reserved in [0, 1, 2, 3, 8] {
        let b = file(
            reserved,
            "PRAGMA auto_vacuum = FULL; CREATE TABLE t(a, b); CREATE INDEX i ON t(a);
             WITH RECURSIVE n(x) AS (VALUES (1) UNION ALL SELECT x + 1 FROM n WHERE x < 110)
               INSERT INTO t SELECT printf('%030d', x), zeroblob(x % 9 * 200) FROM n;",
        );
        let entries = (PAGE - reserved) / 5;
        let maps: Vec<_> = (1..b.len() / PAGE).step_by(entries + 1).collect();
        assert!(maps.len() > 2, "{}", b.len() / PAGE);
        variants.push((format!("{reserved} reserved"), b.clone()));
        for p in maps {
            let ends = [0, 1, entries - 2, entries - 1].map(|n| n * 5..n * 5 + 5);
            for at in ends.into_iter().flatten().chain(entries * 5..PAGE).map(|at| p * PAGE + at) {
                for v in [b[at] ^ 1, b[at].wrapping_add(1), b[at].wrapping_sub(1), 0] {
                    let mut c = b.clone();
                    c[at] = v;
                    variants.push((format!("{reserved} reserved, byte {at} = {v}, was {}", b[at]), c));
                }
            }
        }
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 5 && sound < variants.len() / 2);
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

/// Lengths of payloads, written in up to nine bytes with any content.
#[test]
fn every_way_to_write_a_length() {
    let table = file(0, "CREATE TABLE t(a)");
    let index = file(0, "CREATE TABLE t(a); CREATE INDEX i ON t(a)");
    let row = leaf(13, &[(&[1], &[&(9, vec![])])]);
    let mut r = Rng(9);
    let mut variants = vec![];
    for n in 0..6000 {
        let record: &[u8] = if n % 2 == 0 { &[2, 9] } else { &[3, 9, 1, 1] };
        let len = record.len() as u8;
        let mut length: Vec<u8> = (0..r.below(9)).map(|_| [0x80, 0x80, 0x80, 0x81, 0x90, 0xff][r.below(6)]).collect();
        length.push([len, len, len, 0, 1, len | 0x80][r.below(6)]);
        // The content of the cell can begin with zero, too.
        let mut cell = [&length[..], &[1], record, &[0; 3]].concat();
        if n % 7 == 0 {
            cell[length.len() + 1] = 0;
        }
        let page = |kind: u8, cell: &[u8]| {
            let mut p = vec![0; PAGE];
            p[PAGE - cell.len()..].copy_from_slice(cell);
            p[0] = kind;
            set(&mut p, 3, 2, 1);
            set(&mut p, 5, 2, PAGE - cell.len());
            set(&mut p, 8, 2, PAGE - cell.len());
            p
        };
        for spare in 0..=3 {
            let c = &cell[..cell.len() - spare];
            variants.push((format!("row {c:x?}"), [&table[..PAGE], &page(13, c)].concat()));
        }
        let entry = [&length[..], &[3, 9, 9]].concat();
        variants.push((format!("entry {entry:x?}"), [&index[..PAGE], &row, &page(10, &entry)].concat()));
    }
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 500 && sound < variants.len() / 2);
}

/// SQLite reads no more than 98,307 bytes of the header of a record.
#[test]
fn long_headers() {
    for n in [98_300, 98_306, 98_307, 98_308, 98_309, 120_000] {
        // The header alone, all values are NULL.
        let mut record = vec![0; n];
        record[..3].copy_from_slice(&[0x80 | (n >> 14) as u8, 0x80 | (n >> 7 & 127) as u8, (n & 127) as u8]);
        let mut b = file(0, "CREATE TABLE t(a)")[..PAGE].to_vec();
        let local = (PAGE - 12) * 32 / 255 - 23;
        let local = match local + (n - local) % (PAGE - 4) {
            k if k <= PAGE - 35 => k,
            _ => local,
        };
        let mut p = vec![0; PAGE];
        let cell = [&record[..3], &[1], &record[..local], &3u32.to_be_bytes()].concat();
        p[PAGE - cell.len()..].copy_from_slice(&cell);
        p[0] = 13;
        set(&mut p, 3, 2, 1);
        set(&mut p, 5, 2, PAGE - cell.len());
        set(&mut p, 8, 2, PAGE - cell.len());
        b.extend(p);
        let pages = (n - local).div_ceil(PAGE - 4);
        for i in 0..pages {
            b.extend(if i + 1 < pages { i as u32 + 4 } else { 0 }.to_be_bytes());
            b.extend([0; PAGE - 4]);
        }
        let (count, b) = (b.len() / PAGE, &mut b);
        set(b, 28, 4, count);
        assert_eq!(compare(&[(format!("{n} bytes"), b.clone())]), usize::from(n <= 98_307), "{n}");
    }
}

/// Long values that nobody needs are not kept: this must not change any verdict.
#[test]
fn long_values() {
    let types =
        ["", "TEXT", "INT", "REAL", "BLOB NOT NULL", "TEXT NOT NULL", "NUMERIC UNIQUE", "TEXT COLLATE NOCASE UNIQUE"];
    let ends =
        [")", ", CHECK (length(c) <> 3))", ", d AS (substr(c, 2, 5)) UNIQUE)", ", PRIMARY KEY (b, a)) WITHOUT ROWID"];
    // Text, a number as text, the same with different ends, and blobs.
    let values = [
        "printf('%.*c', x * 97, 'x') || x",
        "printf('%.*c', 990 + x, '1')",
        "zeroblob(x * 101)",
        "x",
        "NULL",
        "''",
        "zeroblob(0)",
    ];
    let mut variants = vec![];
    let mut r = Rng(5);
    for (i, end) in ends.iter().enumerate() {
        for (j, kind) in types.iter().enumerate() {
            let t = Temp::new("long");
            let c = Connection::open(&t.0).unwrap();
            c.execute_batch(&format!(
                "PRAGMA page_size = {PAGE}; CREATE TABLE t(a, b {kind}, c{end}; CREATE INDEX i ON t(a) WHERE b > 0;
                 CREATE INDEX k ON t(c, a);"
            ))
            .unwrap();
            for x in 1..=24 {
                let mut v =
                    || values[r.below(values.len())].replace('x', &x.to_string()).replace(&format!("'{x}'"), "'x'");
                let (a, b, d) = (v(), v(), v());
                let _ = c.execute(&format!("INSERT INTO t(a, b, c) VALUES ({a}, {b}, {d})"), []);
            }
            if (i + j) % 2 == 0 {
                c.execute_batch("DROP INDEX i; DROP INDEX k").unwrap();
            }
            drop(c);
            let b = std::fs::read(&t.0).unwrap();
            variants.push((format!("{kind} {end}"), b.clone()));
            for _ in 0..150 {
                let mut c = b.clone();
                for _ in 0..=r.below(2) {
                    let at = PAGE + r.below(b.len() - PAGE);
                    c[at] = [0, 1, b'1', b'x', b'X', c[at].wrapping_add(1), c[at].wrapping_sub(2), 0x80][r.below(8)];
                }
                variants.push((format!("{kind} {end}"), c));
            }
        }
    }
    let sound = compare_except(&variants, |errors| {
        errors.iter().all(|e| e.contains("reserved serial type") || e.contains("record"))
    });
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 500 && sound < variants.len() * 3 / 4);
}

/// Expressions of a number that is none, which SQLite takes for NULL. The index has the entry for NULL, or that
/// of the number that was there before.
#[test]
fn no_number_in_expressions() {
    let exprs = [
        "a",
        "typeof(a)",
        "a IS NULL",
        "a = a",
        "coalesce(a, 5)",
        "a + 1",
        "-a",
        "a || 'x'",
        "CAST(a AS TEXT)",
        "abs(a)",
        "a IN (1, NULL)",
        "a BETWEEN 0 AND 9",
        "CASE a WHEN 1.5 THEN 1 ELSE 2 END",
        "nullif(a, 1)",
        "a AND 0",
        "NOT a",
        "a > 1",
        "length(a)",
        "a IS 1.5",
        "iif(a, 1, 2)",
    ];
    let (mut variants, mut numbers) = (vec![], vec![]);
    for ty in ["", "REAL", "TEXT", "INT", "REAL NOT NULL"] {
        for e in exprs {
            for (rest, index) in [
                (String::new(), format!("({e})")),
                (String::new(), format!("(b) WHERE {e}")),
                (format!(", CHECK ({e})"), "(b)".into()),
                (format!(", g AS ({e}) NOT NULL"), "(g)".into()),
                (format!(", g AS ({e}) STORED"), "(g)".into()),
            ] {
                let with = |value: &str| {
                    let sql = format!(
                        "PRAGMA ignore_check_constraints = 1; CREATE TABLE t(a {ty}, b DEFAULT 7{rest}); CREATE INDEX i ON t{index};
                         INSERT OR IGNORE INTO t(a) VALUES ({value})"
                    );
                    file(0, &sql)
                };
                let number = with("1.5");
                let at = number.windows(8).rposition(|w| w == 1.5f64.to_be_bytes());
                let Some(at) = at.filter(|at| at / PAGE == 1) else { continue };
                let mut changed = number.clone();
                changed[at..at + 8].copy_from_slice(&f64::NAN.to_be_bytes());
                let null = with("NULL");
                let mixed = [&changed[..2 * PAGE], &null[2 * PAGE..]].concat();
                numbers.push((format!("{ty}{rest}, i{index}: 1.5"), number));
                for (what, b) in [("NaN", changed), ("NaN and entry of NULL", mixed)] {
                    variants.push((format!("{ty}{rest}, i{index}: {what}"), b));
                }
            }
        }
    }
    // A fraction as text may depend on the version.
    compare_except(&numbers, |errors| errors.is_empty());
    let sound = compare(&variants);
    println!("{} variants, {sound} of them sound", variants.len());
    assert!(sound > 300 && sound < variants.len() * 3 / 4);
}

/// Numbers in the headers of records that are written with more bytes than necessary. SQLite reads them, but goes
/// wrong with some when it compares records, so that they are not accepted where it does that.
#[test]
fn long_numbers_in_headers() {
    let values: Vec<Stored> = vec![
        (8, vec![]),
        (9, vec![]),
        (1, vec![5]),
        (6, 7i64.to_be_bytes().to_vec()),
        (7, 0.5f64.to_be_bytes().to_vec()),
        (7, 9.5f64.to_be_bytes().to_vec()),
        (13, vec![]),
        (15, vec![b'x']),
        (12, vec![]),
        (14, vec![1]),
    ];
    // The number at this place gets longer: 0 is the length of the header, and the others are types.
    let record = |fields: [&Stored; 3], place: usize, more: usize| {
        let mut header = vec![];
        for (i, f) in fields.iter().enumerate() {
            header.extend(vec![0x80; if i + 1 == place { more } else { 0 }]);
            header.push(f.0);
        }
        let mut r = vec![0x80; if place == 0 { more } else { 0 }];
        r.push((header.len() + r.len() + 1) as u8);
        r.extend(header);
        fields.iter().for_each(|f| r.extend(&f.1));
        r
    };
    let (mut same, mut stricter) = (vec![], vec![]);
    for (key, sorted) in [("a", 1), ("a DESC", 1), ("a, b", 2), ("a DESC, b", 2)] {
        let empty = file(0, &format!("CREATE TABLE t(a, b, c, PRIMARY KEY({key})) WITHOUT ROWID"));
        for (x, y) in values.iter().flat_map(|x| values.iter().map(move |y| (x, y))) {
            for (place, more, which) in (0..4).flat_map(|p| [(p, 0, 0), (p, 1, 0), (p, 1, 1), (p, 2, 0), (p, 2, 1)]) {
                let row = |v, n| {
                    let fields = if sorted == 2 { [&values[2], v, v] } else { [v, &values[2], v] };
                    record(fields, place, if n == which { more } else { 0 })
                };
                let page = leaf_of(10, &[(&[], row(x, 0)), (&[], row(y, 1))]);
                let what = format!("{key}: {x:?}, {y:?}, {more} more bytes at {place} in row {which}");
                let to = if more > 0 && place <= sorted { &mut stricter } else { &mut same };
                to.push((what, [&empty[..PAGE], &page].concat()));
            }
        }
    }
    // Nothing is sorted by the values of other tables.
    let empty = file(0, "CREATE TABLE t(a, b, c)");
    for (x, y) in values.iter().flat_map(|x| values.iter().map(move |y| (x, y))) {
        for (place, more) in (0..4).flat_map(|p| [(p, 1), (p, 2), (p, 7)]) {
            let page = leaf_of(13, &[(&[1], record([x, y, x], place, more))]);
            let what = format!("with rowids: {x:?}, {y:?}, {more} more bytes at {place}");
            same.push((what, [&empty[..PAGE], &page].concat()));
        }
    }
    let sound = compare(&same);
    println!("{} variants, {sound} of them sound, and {} are not accepted", same.len(), stricter.len());
    assert!(sound > same.len() / 4 && sound < same.len() * 3 / 4);
    let accepted = compare_except(&stricter, |errors| errors.iter().any(|e| e.contains("malformed record header")));
    assert_eq!(accepted, 0);
}

/// Pages that lead back to themselves, in an index whose condition cannot be computed.
#[test]
fn endless_index() {
    let mut b =
        file(0, "CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 2.5); CREATE INDEX i ON t(a) WHERE round(b) > 2");
    let p = 2 * PAGE;
    let mut page = vec![0; PAGE];
    for i in 0..4 {
        page[PAGE - 8 * (i + 1)..][..8].copy_from_slice(&[0, 0, 0, 3, 3, 3, 9, 9]);
        set(&mut page, 12 + 2 * i, 2, PAGE - 8 * (i + 1));
    }
    page[0] = 2;
    set(&mut page, 3, 2, 4);
    set(&mut page, 5, 2, PAGE - 32);
    set(&mut page, 8, 4, 3);
    b[p..p + PAGE].copy_from_slice(&page);
    assert_eq!(compare(&[("loop".into(), b)]), 0);
}

/// Triggers have no pages, but SQLite accepts any number there, and does not count it.
#[test]
fn pages_of_triggers() {
    let sql =
        "PRAGMA auto_vacuum = 1; CREATE TABLE t(a); CREATE INDEX i ON t(a); INSERT INTO t VALUES (zeroblob(2000));
               CREATE TRIGGER r AFTER INSERT ON t BEGIN SELECT 1; END;";
    let mut variants = vec![];
    for root in 0..12 {
        let t = Temp::new("trigger");
        std::fs::write(&t.0, file(0, sql)).unwrap();
        let c = Connection::open(&t.0).unwrap();
        let edit = format!("PRAGMA writable_schema = 1; UPDATE sqlite_schema SET rootpage = {root} WHERE name = 'r'");
        c.execute_batch(&edit).unwrap();
        drop(c);
        let b = std::fs::read(&t.0).unwrap();
        for highest in 0..12 {
            let mut c = b.clone();
            set(&mut c, 52, 4, highest);
            variants.push((format!("root {root}, highest {highest}"), c));
        }
    }
    let sound = compare(&variants);
    println!("{sound} of {}", variants.len());
    assert!(sound > 5 && sound < 15);
}

/// A leaf without cells next to one that has some, below a page with one cell.
#[test]
fn empty_leaves() {
    let mut variants = vec![];
    for (kind, sql) in [
        (13, "CREATE TABLE t(a)"),
        (10, "CREATE TABLE t(a PRIMARY KEY) WITHOUT ROWID"),
        (10, "CREATE TABLE t(a, b, PRIMARY KEY (a, b)) WITHOUT ROWID"),
    ] {
        let empty = file(0, sql);
        let value = |v: u8| (1, vec![v]);
        let row = |v: u8| {
            let n = if sql.contains("b,") { 2 } else { 1 };
            let fields = vec![value(v); n];
            fields
        };
        let page = |rows: &[u8]| {
            let rows: Vec<_> = rows.iter().map(|&v| ([v], row(v))).collect();
            let rows: Vec<_> = rows.iter().map(|(id, r)| (&id[..], r.iter().collect::<Vec<_>>())).collect();
            let rows: Vec<_> = rows.iter().map(|(id, r)| (if kind == 13 { *id } else { &[] }, &r[..])).collect();
            leaf(kind, &rows)
        };
        // The page above: its cell is a rowid, or an entry of its own.
        let mut top = vec![0; PAGE];
        let one = page(&[5]);
        let at = get(&one, 8, 2);
        let cell = if kind == 13 { vec![5] } else { one[at..].to_vec() };
        let start = PAGE - 4 - cell.len();
        (top[0], top[4]) = (kind - 8, 1);
        set(&mut top, 5, 2, start);
        set(&mut top, 8, 4, 4);
        set(&mut top, 12, 2, start);
        set(&mut top, start, 4, 3);
        top[start + 4..].copy_from_slice(&cell);
        for left in [&[][..], &[3], &[3, 4]] {
            for right in [&[][..], &[7], &[7, 8]] {
                let mut b = [&empty[..PAGE], &top, &page(left), &page(right)].concat();
                set(&mut b, 28, 4, 4);
                variants.push((format!("{sql}: {left:?}, {right:?}"), b));
            }
        }
    }
    // Only those with rows on both sides are sound.
    assert_eq!(compare(&variants), 3 * 4);
}

/// Three cells that fill a page without any gap. In half of the files, the first byte of one is also the last byte
/// of the list of cells before it, and every other number fits.
#[test]
fn cell_in_the_list_of_cells() {
    let empty = file(0, "CREATE TABLE t(a)");
    let mut variants = vec![];
    for overlap in [1, 0] {
        for length in 20..=116 {
            let first = 14 - overlap;
            let starts = [first, first + 2 + length, 256 + length, PAGE];
            let mut page = vec![0; PAGE];
            (page[0], page[4]) = (13, 3);
            set(&mut page, 5, 2, first);
            for (i, at) in starts[..3].iter().enumerate() {
                set(&mut page, 8 + 2 * i, 2, *at);
                // The length, in two bytes if necessary, the rowid, and a record with one blob.
                let size = starts[i + 1] - at;
                let (n, mut cell) = match size - 2 {
                    n if n < 128 => (n, vec![n as u8]),
                    _ => (size - 3, vec![0x80 | ((size - 3) >> 7) as u8, (size - 3) as u8 & 127]),
                };
                cell.push(i as u8 + 1);
                match 2 * (n - 2) + 12 {
                    t if t < 128 => cell.extend([2, t as u8]),
                    t => {
                        let t = t - 2;
                        cell.extend([3, 0x80 | (t >> 7) as u8, t as u8 & 127]);
                    }
                }
                if i == 0 && overlap == 1 {
                    assert_eq!(cell[0], (starts[2] & 255) as u8);
                }
                page[*at..at + cell.len()].copy_from_slice(&cell);
            }
            variants.push((format!("{overlap} bytes in common, length {length}"), [&empty[..PAGE], &page].concat()));
        }
    }
    let (common, apart) = variants.split_at(variants.len() / 2);
    assert_eq!((compare(common), compare(apart)), (0, apart.len()));
}

/// Thousands of cells at the same place, whose header takes long to read.
#[test]
fn many_cells_at_one_place() {
    let page = 65536;
    let t = Temp::new("overlap");
    let c = Connection::open(&t.0).unwrap();
    c.execute_batch("PRAGMA page_size = 65536; CREATE TABLE t(a); INSERT INTO t VALUES (1)").unwrap();
    drop(c);
    let mut b = std::fs::read(&t.0).unwrap();
    // One record of 30,000 values without content, and 15,000 cells that all start there.
    let at = page - 30_010;
    let p = &mut b[page..];
    set(p, 0, 1, 13);
    set(p, 3, 2, 15_000);
    set(p, 5, 2, at);
    for i in 0..15_000 {
        set(p, 8 + 2 * i, 2, at);
    }
    let n = 30_003usize;
    let varint = [0x80 | (n >> 14) as u8, 0x80 | (n >> 7 & 127) as u8, (n & 127) as u8];
    p[at..at + 7].copy_from_slice(&[&varint[..], &[1], &varint[..]].concat());
    p[at + 7..].fill(0);
    std::fs::write(&t.0, b).unwrap();
    let time = std::time::Instant::now();
    let o = sqlite_parcheck::check_file(&t.0).unwrap();
    assert!(o.errors.iter().any(|e| e.contains("cells overlap")), "{:?}", o.errors);
    assert!(time.elapsed().as_secs() < 5, "{:?}", time.elapsed());
}
