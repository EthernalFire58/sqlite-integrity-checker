# sqlite-parcheck: a fast, multi-core SQLite integrity checker

Finds corruption in SQLite database files, like `PRAGMA integrity_check`, but **on all CPU cores**
and with a faster method. On a 477 MB database with two indexes it takes 0.16 seconds on 4 cores, where
SQLite takes 7 to 10 seconds.

- **Read-only.** It never writes to your database.
- **The same verdict as SQLite**, and an honest "I could not check this" where it has none. This is tested against
  SQLite itself on [34,000 databases made by SQLite's own developers](#how-do-i-know-it-works).
- **Safe Rust.** No `unsafe` in its code; the compiler enforces that (`unsafe_code = "forbid"`).
- **One small program**, without SQLite or any other library to install. Linux, macOS and Windows.

## Install

Download the program for your system from the [releases page](https://github.com/EthernalFire58/sqlite-integrity-checker/releases),
or build it with [Rust](https://rustup.rs):

```
cargo install --git https://github.com/EthernalFire58/sqlite-integrity-checker
```

## Use

```
sqlite-parcheck my.db
```

```
my.db: entry ('39ed92cc68b60ffc', 777) in index ix_name matches no row
my.db: row 777 missing from index ix_name
my.db: CORRUPT, 2 errors
```

| Option | Meaning |
|---|---|
| `-q`, `--quiet` | print only problems |
| `-a`, `--accept-notes` | exit with 0 even if something could not be checked |
| `-m N`, `--max-errors N` | errors to print per file (default: 100) |
| `-j N`, `--threads N` | number of threads (default: 4 per core, as some wait for the disk) |

| Exit status | Meaning |
|---|---|
| 0 | everything was checked, and no corruption was found |
| 1 | corruption was found |
| 2 | no verdict: a file could not be checked, or only in part, or it changed meanwhile |

Do not run it while another program writes to the database. It does not lock the file; if it notices a change, it says
that the result is not reliable. Corruption found? SQLite's
[recovery guide](https://www.sqlite.org/recovery.html) is the place to go on; damage that is only in an index is
repaired by `REINDEX`.

## Speed

Measured on 4 cores, with the files already in memory. "Tuned" is SQLite with a large cache and memory-mapped files.

| Database | sqlite-parcheck, 1 thread | sqlite-parcheck, 4 threads | SQLite 3.55.0 | SQLite, tuned |
|---|---|---|---|---|
| 477 MB, large table with two indexes | 0.63 s | 0.16 s | 10.07 s | 6.99 s |
| 174 MB, `WITHOUT ROWID` table | 0.53 s | 0.13 s | 5.11 s | 3.90 s |
| 88 MB, many small tables | 0.35 s | 0.09 s | 0.47 s | 0.45 s |
| 510 MB, large blobs | 0.12 s | 0.04 s | 0.14 s | 0.07 s |

The times of SQLite varied by some 30% between runs on this machine.

There are two reasons. For every row, SQLite searches every index for the matching entry. This program reads the table
and the index once each and compares checksums of their contents, and only if those differ does it look for the rows.
The rest comes from the cores. Databases with few indexes and large blobs gain little, and with a file that is not in
memory yet, the disk sets the pace.

## What is checked

- The b-trees: page types, cell bounds, overlaps, order, depth, overflow chains
- Lost pages, pages used twice, the freelist, the pointer maps of auto-vacuum databases
- That every index has exactly the entries that its table calls for, including partial indexes, indexes on expressions
  and generated columns
- `UNIQUE`, `NOT NULL`, `CHECK` and `STRICT`
- The definitions of all tables, indexes, views and triggers, with SQLite's exact grammar
- `WITHOUT ROWID` tables, `NOCASE` and `RTRIM`, UTF-16, databases with a write-ahead log

## What is not checked

If any of this occurs in a database, the output has a `note:` that says so, and the exit status is 2:

- The contents of virtual tables, such as full-text search (FTS) and R-Trees. The ordinary tables behind them are
  checked. SQLite can check the rest quickly: `PRAGMA integrity_check('name_of_the_virtual_table')`.
- Values of expressions with functions other than `abs`, `coalesce`, `glob`, `ifnull`, `iif`, `length`, `like`, `lower`,
  `nullif`, `substr`, `typeof`, `upper` and `likely`, or that turn floating-point numbers into text
- Functions and collations that an application defined. SQLite's command line cannot check those either.
- Text with NUL characters in columns where that matters

Refused: encrypted databases, and files with an unfinished transaction (a "hot journal"), which SQLite has to roll back
first.

Indexes are compared by the sum of a 64-bit hash per row. That a difference goes unnoticed is possible in theory
only, with odds of about 1 in 2<sup>64</sup>. The hash does not protect against someone who crafts a file to deceive
it.

## How do I know it works?

Do not take my word for it. In nearly all tests here, the real SQLite decides what is right. SQLite is only
used by the tests, never by the program.

**1. Databases by SQLite's own developers.** [`tests/sqlite_suite/run.sh`](tests/sqlite_suite/run.sh) downloads the
source code of SQLite, builds it, runs its test suite, and collects the databases that its tests leave behind, plus the
collection of damaged databases that its developers keep from fuzzing. Then it compares the verdicts:

| SQLite | sqlite-parcheck | Databases |
|---|---|---|
| damaged | damaged | 15,840 |
| damaged | could not be checked completely | 1,243 |
| sound | sound | 12,406 |
| sound | could not be checked completely | 99 |
| sound | virtual tables not checked | 5,027 |
| sound | an unused page, which SQLite's tests had set aside for locks | 37 |
| | **Differ** | **0** |

`Differ` would be a corrupt database called sound, or a sound one called corrupt. A single one fails the test. It takes
about 5 minutes and runs on GitHub for every change to this repository, where you can read
[its output](https://github.com/EthernalFire58/sqlite-integrity-checker/actions).

**2. Random damage.** The sound ones among these databases get random bytes overwritten, or letters of their definitions
replaced, and both programs judge them again. In two runs with 229,900 such files,
SQLite found 116,701 damaged. This program called 84,259 of them damaged and 32,442 not completely checked, and none
sound. It also reported 1,241 files that SQLite accepts, mostly for pages that nothing uses.

**3. Random databases.** Tables, indexes, constraints and data made up at random, sound and damaged. Also random SQL
expressions, half of them broken: they must be accepted by both or by none, and have the same value in both.

**4. Every value.** For typical pages of a small database, each number in the page header and each byte at the start of
a cell gets every possible value, one after the other, and so does each byte of the file header. Some 80,000 files, and
the verdict must be that of SQLite each time, apart from a few kinds of damage that SQLite overlooks.

These tests have found many mistakes while this program was written, and all that were found are fixed. No test can prove
that none are left. If you find a database where SQLite and this program disagree, please
[open an issue](https://github.com/EthernalFire58/sqlite-integrity-checker/issues).

To run them yourself:

```
cargo test --release                          # a few seconds
tests/sqlite_suite/run.sh                     # 5 minutes, needs git, a C compiler and tcl-dev
cargo test --release --test sound -- --ignored        # databases over 1 GiB
FUZZ_SEED=42 FUZZ_ROUNDS=20000 SCHEMA_ROUNDS=2000 EXPR_ROUNDS=500000 cargo test --release
```

## Limits of the comparison

- "The same verdict" is about sound or corrupt. The messages differ, and with badly damaged files the two programs may
  name different parts of the damage.
- This program is sometimes stricter: it goes on where SQLite stops looking, for example for unused pages when the
  first entry of the schema is a view. It also reports value types that the file format reserves, and damage in the
  index of an empty table.
- The reference is SQLite 3.55.0.

## License

[MIT](LICENSE). Not affiliated with the SQLite project. "SQLite" is a trademark of Hipp, Wyrick & Company, Inc.
