# sqlite-parcheck: a fast, multi-core SQLite integrity checker

Finds corruption in SQLite database files, like `PRAGMA integrity_check`, but **on all CPU cores**
and with a faster method. On a 477 MB database with two indexes it takes 0.16 seconds on 4 cores, where
SQLite takes 5 to 8 seconds.

- **Read-only.** It never writes to your database.
- **The same verdict as SQLite**, and an honest "I could not check this" where it has none. This is tested against
  SQLite itself on [34,000 databases made by SQLite's own developers](#how-do-i-know-it-works).
- **Safe Rust.** No `unsafe` in its code; the compiler enforces that (`unsafe_code = "forbid"`). It uses two libraries:
  `rayon` for the threads, and `nix` for the locks.
- **One small program** that needs neither SQLite nor anything else to be installed. Linux, macOS and Windows.

## Install

Download the program for your system from the [releases page](https://github.com/EthernalFire58/sqlite-integrity-checker/releases).
On Linux, it needs glibc 2.34 or newer, which most systems since 2022 have (Ubuntu 22.04, Debian 12, RHEL 9).
Or build it with [Rust](https://rustup.rs) 1.89 or newer:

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
| `-q`, `--quiet` | print only problems; with `-a`, not the notes either |
| `-a`, `--accept-notes` | exit with 0 even if something could not be checked, such as a function or a virtual table that only an application has. The notes say what; with `-q`, you will not see that, and damage in it goes unnoticed. This does not cover [what may be damage](#what-is-not-checked) |
| `-f`, `--foreign-keys` | also find rows whose foreign keys refer to missing rows, like `PRAGMA foreign_key_check` ([more](#foreign-keys)) |
| `-l`, `--lock` | lock the database during the check, like a reader of SQLite; [one case](#use-lock) is not covered, and on Windows, nobody else can have it open |
| `-m N`, `--max-errors N` | errors to print per file (default: 100, at most 10,000) |
| `-j N`, `--threads N` | number of threads (default: 4 per core, as some wait for the disk, up to 64, or 1 per core if that is more) |

| Exit status | Meaning |
|---|---|
| 0 | everything was checked, and no corruption was found |
| 1 | corruption was found, or with `-f` a violated foreign key |
| 2 | no verdict: a file could not be checked, or only in part, or it changed meanwhile |

With several files, it is the highest of these.

In a script, for example to test backups:

```
sqlite-parcheck --quiet backups/*.db || echo "a backup is damaged, or could not be checked"
```

<a id="use-lock"></a>**Is another program using the database?** Then use `--lock`. It takes the same locks as a reader of SQLite, so other
programs can go on reading, and with a write-ahead log (WAL mode) also writing. The log grows meanwhile, as nothing can
be moved from it to the database. Without such a log, whoever wants to write has to wait until the check is over, or
gets the message "database is locked". The check begins as soon as the lock is available, and gives up after 5 seconds.
There is one gap: if nobody has a database in WAL mode open when the check begins, a program that opens it meanwhile can
change it. The check notices that, says that there is no verdict, and ends with exit status 2.

On Windows, `--lock` works in another way: it needs a database that no other program has open for writing, and until the check
is over, others can only read it.

Without `--lock`, changes are only noticed by the size, the time and the first bytes of the file, and the start of the
log. The program says then that the result is not reliable. On some systems, two changes within a few milliseconds can
have the same time, so this is no guarantee.

<a id="foreign-keys"></a>**Foreign keys.** SQLite does not enforce them unless a program asks for it on each connection, so rows
that refer to nothing are common, and no corruption. `PRAGMA integrity_check` does not look for them either. With
`--foreign-keys`, this program does, and the last line says `FOREIGN KEYS VIOLATED` if there is nothing worse:

```
my.db: orders: row 7 refers to a row that is missing in customers
my.db: FOREIGN KEYS VIOLATED, 1 error
```

It names up to 100 rows for each foreign key, and says how many more there are.

Corruption found? SQLite's
[recovery guide](https://www.sqlite.org/recovery.html) is the place to go on; damage that is only in an index is
repaired by `REINDEX`.

## Speed

Measured on 4 cores, with the files already in memory. "Tuned" is SQLite with a large cache and memory-mapped files.

| Database | sqlite-parcheck, 1 thread | sqlite-parcheck, 4 threads | SQLite 3.55.0 | SQLite, tuned |
|---|---|---|---|---|
| 477 MB, large table with two indexes | 0.63 s | 0.16 s | 7.51 s | 5.14 s |
| 174 MB, `WITHOUT ROWID` table | 0.52 s | 0.16 s | 4.54 s | 3.82 s |
| 88 MB, many small tables | 0.38 s | 0.11 s | 0.47 s | 0.46 s |
| 510 MB, large blobs | 0.12 s | 0.05 s | 0.14 s | 0.06 s |
| 600 MB, full-text search (FTS5) | 3.66 s | 0.96 s | 5.42 s | 5.14 s |

These are medians of several runs. On this shared machine, the times varied by up to 30% from day to day.

With 5 million rows and two foreign keys (269 MB), `--foreign-keys` takes 0.3 seconds more, and SQLite's
`PRAGMA foreign_key_check` 12 to 15 seconds. FTS4 gains less: for 190 MB, it is 0.4 seconds here and 1.3 with SQLite.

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
- The definitions of all tables, indexes, views and triggers, with SQLite's exact grammar. Whether the tables and columns
  exist that a view or a trigger uses is not looked at, as in SQLite: that is no damage, but what `DROP TABLE` leaves behind.
- R-Trees, which GeoPackage and other files with maps use as spatial indexes: all nodes, the boxes around them, and that
  no row is missing
- `geopoly` tables, which are R-Trees of polygons. SQLite has no check for them at all. This program also compares each box
  with its polygon.
- Full-text search with FTS5, FTS4 and FTS3: that the index has every word of the text at its place, and nothing else, for
  all of SQLite's tokenizers and options except `icu`. If a table does not keep the text itself (`content=`), only the
  index is checked, as in SQLite.
- Foreign keys, if asked for
- `WITHOUT ROWID` tables, `NOCASE` and `RTRIM`, UTF-16, databases with a write-ahead log
- What a crash left behind. If there is a rollback journal of an unfinished transaction, the check is about the database
  after SQLite has undone it, but nothing is written. A note says so, as the file is only sound together with the journal.

## What is not checked

If any of this occurs in a database, the output has a `note:` that says so, and the exit status is 2. With
`--accept-notes`, it is 0, except for the kinds in the second list.

- The contents of virtual tables whose module only an application has. The ordinary tables behind them are checked.
- Full-text search with a tokenizer that an application defined, or with text that depends on the version of SQLite: some
  floating-point numbers, and half a character in UTF-16
- R-Trees whose own tables have triggers, which SQLite never creates
- Values of expressions with some functions. Those that are computed are `abs`, `ceil`, `char`, `coalesce`, `concat`, `concat_ws`,
  `date`, `datetime`, `floor`, `format`, `glob`, `hex`, `ifnull`, `iif`, `instr`, `json`, `json_array_length`, `json_extract`, `json_type`,
  `json_valid`, `julianday`, `length`, `like`, `likely`, `lower`, `ltrim`, `max`, `min`, `mod`, `nullif`, `octet_length`, `pi`, `printf`,
  `quote`, `replace`, `round`, `rtrim`, `sign`, `sqrt`, `strftime`, `substr`, `time`, `trim`, `trunc`, `typeof`, `unhex`, `unicode`,
  `unixepoch`, `upper`, `zeroblob`, and the operators `->` and `->>`. Missing are above all `sin`, `exp` and the like, and the
  functions that build JSON.
- Floating-point numbers or blobs that become text
- Results that depend on the version of SQLite. For example, `round(2.675, 2)` is too close to the middle, JSON must be in
  the strict form of [RFC 8259](https://www.rfc-editor.org/rfc/rfc8259) and not JSON5, and `json_extract` can have
  only one path. For dates, that is a day such as February 30, a time such as 24:00, more than three digits after the
  seconds, and the changes that newer versions added. `printf` can have only `%d`, `%5d`, `%05d`, `%s` and `%%`. Versions before 3.31, of 2020, were not looked at; they differ for integers beyond 2<sup>53</sup> and a few others
- Functions and collations that an application defined. SQLite's command line cannot check those either.
- Text with NUL characters in columns where that matters
- Defaults and expressions with numbers that not every version of SQLite rounds the same way: integers beyond 64 bits,
  and floating-point numbers with more than 15 digits, or with large exponents unless they are exact, as `1e22` is. Of the
  others, this is less than 1%.
- Generated columns that depend on each other in chains of more than 1,000, or in more than 10,000 steps
- Typed generated columns and constant parts of expressions where SQLite itself could stop with an error instead of a
  verdict, such as `json_extract()` of something that is no JSON

These may be a sign of damage, so `--accept-notes` does not accept them:

- Definitions that this program cannot read, or that contain NUL characters. Most likely they are damaged, and SQLite refuses to open the
  database. They could also come from a newer version of SQLite, or from another program with its own additions.
- Expressions that SQLite refuses when it uses the table, such as `CHECK ((1, 2))`
- A last page that is cut off in the middle, unless nothing uses it

Refused: encrypted databases, and files with a write-ahead log or a rollback journal that does not fit: that of an empty
file, which SQLite would delete, one with another page size, or one that is a symbolic link.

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
| damaged | damaged | 15,138 |
| damaged | refused, for example as "not a SQLite database" | 1,387 |
| damaged | could not be checked completely | 557 |
| sound | sound | 16,638 |
| sound, but SQLite itself fails with it later | damaged | 9 |
| sound, but a full-text search misses words, or the index was damaged on purpose | damaged | 36 |
| sound | could not be checked completely | 88 |
| sound | virtual tables not checked | 762 |
| sound | an unused page, which SQLite's tests had set aside for locks | 37 |
| | **Differ** | **0** |

`Differ` would be a corrupt database called sound, or a sound one called corrupt. A single one fails the test. It takes
about 5 minutes and runs on GitHub for every change to this repository, where you can read
[its output](https://github.com/EthernalFire58/sqlite-integrity-checker/actions).

**2. Random damage.** The sound ones among these databases get random bytes overwritten, or letters of their definitions
replaced, and both programs judge them again. Twenty runs of version 0.1.0 made 4,596,400 such files.
SQLite found 2,340,684 of them damaged. This program called 1,683,930 of those damaged and 656,754 not completely checked,
and none sound. It also reported 2,513 files that SQLite accepts, two thirds of them for a freelist that SQLite did not look at.

**3. Random databases.** Tables, indexes, constraints and data made up at random, sound and damaged. Also random SQL
expressions, half of them broken: they must be accepted by both or by none, and have the same value in both. And R-Trees
with changed bytes: in 120,000 of them, this program missed nothing that SQLite found. And whenever it called one sound,
SQLite could really read all rows, find them by their coordinates, delete them, and add others.

Full-text indexes are made with random options and a random history of changes and merges, and then something in one of
the five tables behind them is changed. In a run with 31,418 such files, both programs called 18,942 damaged and 11,598
sound, and this one could not check 145 completely. Another 733 were damaged only for this program, and none only for
SQLite, whose check compares a weak checksum of the words. For 692 of the 733, SQLite itself proves the damage: it does
not find a word, cannot change the table, makes another index from the same text, or its check fails too once one of the
rows named here is deleted. For the other 41, a second look at the index, written separately for the test, confirms it.
Other tests compare 18,818 definitions of such tables, and 34,551 changes of the numbers in the list of an index's parts.

FTS3 and FTS4 are tested in the same way. In a run with 8,038 damaged files, both programs called 5,057 damaged and 1,769
sound, and this one could not check 11 completely. Another 1,016 were damaged only for this program, and none only for
SQLite. For each of the 1,016, SQLite itself proves the damage. For the other 185, only this program noticed that the
index no longer fits the text, but no search went wrong yet.
Some 40,000 definitions are understood as SQLite does. Another 1,090 files came from five versions of SQLite between
3.6.23, of 2010, and 3.35.

For foreign keys, `PRAGMA foreign_key_check` decides. In 30,000 random databases with keys of all kinds, types, collations
and encodings, both programs listed the same rows each time. In 1,000 of them, this one could not judge some of the rows.

**4. All combinations.** Chance rarely hits the one value that matters. So these tests leave nothing out within some
limits: every value of each number in the page headers of a small database, of each byte at the start of a cell, and of
each byte of the file header; all records of up to four bytes, from 13 bytes that mean something there; all ways to
store some values, in columns of all types; all orders and names of some definitions; every byte of small write-ahead
logs. And in more than 85 places of the definitions of tables, indexes, views and triggers, all sequences of up to three
or four words, from some 10 to 40 for each place, and each of SQLite's 147 keywords in 59 places. That makes nearly 360,000
files and 7.1 million definitions, and the verdict must be that of SQLite each time, apart from a few kinds of damage
that SQLite overlooks. For defaults, columns and keys, the meaning is compared, too. When random damage finds a mistake,
its whole kind is tested this way. That has found more than a dozen further mistakes that millions of random files had
missed.

The latest of these tests changes each single bit of two small databases, 151,552 in all. SQLite's check overlooks many of
these changes. So SQLite has to use each database that this program calls sound: read it, add rows, rename and drop tables,
run `VACUUM`, and attach it to another database. If that fails because of the damage, the test fails. A normal run tries
some of the bits, and `BIT_STEP=1` all of them.

For databases that a crash left in the middle of a transaction, SQLite undoes it, and the result is compared with what
this program saw before, byte by byte. That held for more than 90,000 rollback journals, most of them damaged.

**5. Older versions of SQLite.** A value counts as certain only if every version gets the same.
[`tests/versions/run.sh`](tests/versions/run.sh) computes more than a million expressions with nine older versions, from
3.31 to 3.50, each built twice: with floating-point numbers as on most PCs, and as on other machines. There is no
difference. This found several cases in which the versions do not agree, two of them in version 0.1.0 of this program,
and which are now reported as not verified.

**6. Tests of the tests.** Would the tests notice if the program were wrong? [`tests/mutants.sh`](tests/mutants.sh) breaks
the program in some 3,000 ways, one at a time, such as a `<` that becomes `<=`, and runs the tests each time. In the last
complete run, 2,912 of the changes compiled. The tests noticed 2,669 of them, 45 more made the program run forever or far
too long, and 198 went unnoticed. Two of the 198 concerned R-Trees with 39 levels, for which there is a test now.
According to a review of the list, the others do not lead to a wrong verdict: they only change the speed or a
message, move a limit by one, make the program more cautious, remove a check that is made elsewhere as well, or concern
Windows and databases over 1 GiB, which other tests cover, or `--lock` on systems that do not have it. Closing such gaps has
uncovered several mistakes in the program. The
[results](https://github.com/EthernalFire58/sqlite-integrity-checker/actions/workflows/mutants.yml) list every change that
went unnoticed.

**7. An independent hunt.** Tests written by the author of a program share the author's blind spots. So before the first
release, AI agents that had not written the code tried to find files on which the two programs disagree, or other
faults. Four of them found about 30 mistakes that all of the above had missed. The worst ones called a damaged database
sound: when the file was opened through a symbolic link, its write-ahead log was ignored, and so was a log that could not
be read. Others called a sound database corrupt, for example when old programs had written names in another character set
than UTF-8, or they made the program hang or crash. Three more agents then went over the corrected program with some
700,000 files, and still found more than ten wrong verdicts, nearly all of them for definitions or records that SQLite would
hardly ever write. One of them, a false alarm for common databases, was new: a correction had brought it in. The most
serious of the others called a database sound at which SQLite stops with an error, because of a generated column with
broken JSON. All of these are fixed, and tests of their kind belong to the ones above now.

Before version 0.3.1, another agent acted as a referee: it was to check the claims made here, and the tests. It repeated
the table above and got the same numbers, but 1,387 files that were counted as damaged had only been refused; they have a
row of their own now. In more than 100,000 files, it found none that SQLite's check calls damaged and this program sound.
But it found five kinds of damage that both overlooked, and a file of 1.5 MB that made this program run out of memory. It
also planted 20 faults in the program, of which the tests noticed only 17. All of this is fixed, and the tests notice the
other three, too.

These tests have found many mistakes while this program was written, and all that were found are fixed. No test can prove
that none are left. If you find a database where SQLite and this program disagree, please
[open an issue](https://github.com/EthernalFire58/sqlite-integrity-checker/issues).

To run them yourself:

```
cargo test --release                          # some 5 minutes
tests/sqlite_suite/run.sh                     # 5 minutes, needs git, a C compiler and tcl-dev
cargo test --release --test sound -- --ignored        # databases over 1 GiB
tests/versions/run.sh                         # 5 minutes, needs curl, a C compiler and Python
tests/mutants.sh                              # hours, needs cargo-mutants
FUZZ_SEED=42 FUZZ_ROUNDS=20000 SCHEMA_ROUNDS=2000 EXPR_ROUNDS=500000 GRAMMAR_DEPTH=4 cargo test --release
```

## Limits of the comparison

- "The same verdict" is about sound or corrupt. The messages differ, and with badly damaged files the two programs may
  name different parts of the damage.
- This program is sometimes stricter: it goes on where SQLite stops looking, for example at the free pages when the
  first entry of the schema is a view. It also reports value types that the file format reserves, and damage in the
  index of an empty table.
- The same goes for some things that SQLite never writes, but would read without complaint: a second row in the schema for
  one automatic index, index entries with a surplus value or with lengths in a longer form than necessary, and
  surplus bytes in a record.
- It also reports damage that SQLite only notices when it looks for something else than the rows of the table: pages of an
  index in the wrong order, and entries that equal the row only for the collation of the index, such as `ABC` for `abc`.
- If one entry of an R-Tree is overwritten by a copy of another one in the same node, a row is lost, or many. SQLite only
  counts the entries and overlooks that. It also overlooks nodes of the wrong size, which it cannot read later. This
  program reports both. It also reports coordinates that are not a number, with which searches miss rows, and nodes above
  the leaves without anything below them, to which no row can be added. The tests let SQLite use the R-Tree to confirm it.
- `WITHOUT ROWID` tables whose rows have more values than there are columns, all of which are in the key. SQLite's check does
  not mind, but `VACUUM` can fail with them, and so does copying the rows.
- In an FTS3 or FTS4 index, SQLite's check adds up a weak checksum, and overlooks damage that cancels out, wrong counts of
  words, and more. The tests confirm it by searching for every word before and after SQLite has built the index anew.
- In an FTS5 index, SQLite's check overlooks some pages on which a search does not find the words, and damage in entries
  that a newer part of the index replaces. The tests confirm it by searching for every word, also in each part alone.
- The same goes for changed names and types in the schema, such as `T` for `t` in the column `tbl_name`. SQLite's check
  does not mind. But when the table is dropped later, rows of the schema remain, and the database cannot be opened any
  more. If a definition does not begin with `CREATE` in capital letters, `VACUUM` leaves out the table, with all rows and
  without a word. And without a proper table `sqlite_sequence`, nothing can be added to a table with `AUTOINCREMENT`, or no
  table can be renamed. If the file header has a text encoding that does not exist, SQLite refuses `ATTACH`. The
  tests let SQLite do all of this to confirm it.
- A few definitions that SQLite reads, but would not accept again, are not errors for either program. `VACUUM` can fail with
  them. It also fails for some sound databases in the old file format (`SQLITE_DBCONFIG_LEGACY_FILE_FORMAT`) that have
  generated columns and an index with `DESC`. That is a mistake in SQLite, not damage.
- With several threads, which of two owners of the same page is named may change from run to run. The verdict does not.
- SQLite skips the `CHECK` constraints if it opens the database read-only, as in `sqlite3 -readonly`. This program
  checks them.
- The reference is SQLite 3.55.0.

## License

[MIT](LICENSE). Not affiliated with the SQLite project. "SQLite" is a trademark of Hipp, Wyrick & Company, Inc.
