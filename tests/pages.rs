//! Every value of every number that describes a page, one after the other: the verdict must be
//! that of SQLite each time, in both directions.
mod common;
use common::*;
use rayon::prelude::*;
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

/// The verdicts on some variants of a file; `[n]` counts those that are sound for both.
fn compare(variants: &[(String, Vec<u8>)]) -> usize {
    let results: Vec<_> = variants
        .par_iter()
        .map(|(what, b)| {
            let t = Temp::new("variant");
            std::fs::write(&t.0, b).unwrap();
            let ours = check_file(&t.0).map(|o| (o.error_count == 0 && !o.incomplete, o.errors));
            let theirs = sqlite_verdict(&t.0);
            let ok = ours.as_ref().is_ok_and(|o| o.0);
            // SQLite overlooks these, although its documentation rules them out.
            let reserved = |e: &Vec<String>| e.iter().all(|e| e.contains("reserved serial type"));
            let stricter = ours.as_ref().is_ok_and(|o| !o.0 && reserved(&o.1));
            let different = ok != (theirs == Ok(vec![])) && !stricter;
            (ok, different.then(|| format!("{what}: SQLite: {theirs:?}, here: {ours:?}")))
        })
        .collect();
    let wrong: Vec<_> = results.iter().filter_map(|r| r.1.as_ref()).collect();
    assert!(wrong.is_empty(), "{} of {} differ: {:#?}", wrong.len(), variants.len(), &wrong[..wrong.len().min(12)]);
    results.iter().filter(|r| r.0).count()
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
