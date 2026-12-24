A new version of sqlite-parcheck, a fast, multi-core integrity checker for SQLite databases.

This version finds two kinds of damage that SQLite's own check overlooks, and version 0.3.0 did, too:

- **Nodes of an R-Tree with the wrong size or number.** SQLite cannot read such an R-Tree any more.
- **Changed names and types in the schema**, even by a single bit, such as `T` for `t`. Everything seems to work until the
  table is dropped. Then the database cannot be opened any more.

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
