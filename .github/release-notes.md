A new version of sqlite-parcheck, a fast, multi-core integrity checker for SQLite databases.

This version finds damage that SQLite's own check overlooks, and version 0.3.0 did, too. In each case, the tests let the real
SQLite show that it fails later:

- **A definition that does not begin with `CREATE` in capital letters**, which a single changed bit can cause. `VACUUM` then
  deletes the table with all its rows, without a word.
- **Changed names and types in the schema**, such as `T` for `t`. Everything seems to work until the table is dropped. Then
  the database cannot be opened any more.
- **R-Trees** with nodes of the wrong size or number, which SQLite cannot read, with coordinates that are not a number, with
  which searches miss rows, or with a depth that is wrong, so that nothing can be added.
- **A damaged or missing table `sqlite_sequence`**, without which nothing can be added to tables with `AUTOINCREMENT`.
- **Surplus values in an index of a table `WITHOUT ROWID`**, with which `VACUUM` fails.
- **A text encoding in the file header that does not exist**, with which SQLite refuses `ATTACH`.

Two mistakes are fixed. A virtual table whose definition begins with a space was called sound, although SQLite does not open
such a database. And a small file made on purpose could take all memory, so that the program was aborted.

Version 0.3.0 brought the check of R-Trees, so that GeoPackage files and others with spatial indexes no longer end with
"incomplete" and exit status 2.

Download the archive for your system, unpack it, and run `sqlite-parcheck my.db` in a terminal. Nothing needs to be
installed, and your database is only read, never modified.

| System | File |
|---|---|
| Windows | `sqlite-parcheck-v0.3.1-x86_64-pc-windows-msvc.zip` |
| macOS, Apple silicon | `sqlite-parcheck-v0.3.1-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `sqlite-parcheck-v0.3.1-x86_64-apple-darwin.tar.gz` |
| Linux, x86-64* | `sqlite-parcheck-v0.3.1-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, ARM64* | `sqlite-parcheck-v0.3.1-aarch64-unknown-linux-gnu.tar.gz` |

\* Needs glibc 2.34 or newer, as in Ubuntu 22.04, Debian 12 and RHEL 9. For others, such as Alpine, build it from source with
`cargo install --git https://github.com/EthernalFire58/sqlite-integrity-checker`.

The programs are not signed with a paid developer certificate, so Windows and macOS may warn about an unknown
developer. On macOS, `xattr -d com.apple.quarantine sqlite-parcheck` lifts the block. `SHA256SUMS` has the checksums,
and `gh attestation verify FILE --repo EthernalFire58/sqlite-integrity-checker` proves that a file was built by GitHub from the
source code here.

What is checked, what is not, and how it was tested is in the
[README](https://github.com/EthernalFire58/sqlite-integrity-checker#readme).
