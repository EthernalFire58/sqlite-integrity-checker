A new version of sqlite-parcheck, a fast, multi-core integrity checker for SQLite databases.

- **Full-text search with FTS5** is checked now, and not only noted as unchecked: that the index has exactly the words of
  the text. On a 600 MB database, that takes 0.9 seconds on 4 cores, and SQLite 5.4.
- **Databases that a crash left in the middle of a transaction** are checked now, and no longer refused. SQLite undoes the
  transaction with the rollback journal next to the file. This program works out what that leads to, without writing
  anything, and checks the result.
- **`--lock` works on Windows**, if no other program has the database open.

Version 0.3.1 brought the search for several kinds of damage that SQLite's own check overlooks, and with which it fails later.

Download the archive for your system, unpack it, and run `sqlite-parcheck my.db` in a terminal. Nothing needs to be
installed, and your database is only read, never modified.

| System | File |
|---|---|
| Windows | `sqlite-parcheck-v0.4.0-x86_64-pc-windows-msvc.zip` |
| macOS, Apple silicon | `sqlite-parcheck-v0.4.0-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `sqlite-parcheck-v0.4.0-x86_64-apple-darwin.tar.gz` |
| Linux, x86-64* | `sqlite-parcheck-v0.4.0-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, ARM64* | `sqlite-parcheck-v0.4.0-aarch64-unknown-linux-gnu.tar.gz` |

\* Needs glibc 2.34 or newer, as in Ubuntu 22.04, Debian 12 and RHEL 9. For others, such as Alpine, build it from source with
`cargo install --git https://github.com/EthernalFire58/sqlite-integrity-checker`.

The programs are not signed with a paid developer certificate, so Windows and macOS may warn about an unknown
developer. On macOS, `xattr -d com.apple.quarantine sqlite-parcheck` lifts the block. `SHA256SUMS` has the checksums,
and `gh attestation verify FILE --repo EthernalFire58/sqlite-integrity-checker` proves that a file was built by GitHub from the
source code here.

What is checked, what is not, and how it was tested is in the
[README](https://github.com/EthernalFire58/sqlite-integrity-checker#readme).
