A new version of sqlite-parcheck, a fast, multi-core integrity checker for SQLite databases.

- **Fewer databases are left unverified.** It now computes `trim`, `ltrim`, `rtrim`, `replace`, `instr`, `round`, `min`, `max`, `hex`,
  `sign`, `json_valid`, `json_extract`, `->` and `->>` in CHECK constraints, generated columns and indexes, and numbers such as
  `1e10`. What depends on the version of SQLite is still reported as not verified.
- **`--lock`** checks a database reliably while other programs use it (Linux and macOS).
- **`--accept-notes` no longer hides possible damage**: with definitions that cannot be read, or a file that is cut off, the exit
  status is 2 even so. Scripts that relied on 0 there will notice.
- `substr` of an empty blob, or with numbers beyond 32 bits, depends on the version of SQLite and is no longer computed.
  Version 0.1.0 could wrongly report such an index as corrupt.

Download the archive for your system, unpack it, and run `sqlite-parcheck my.db` in a terminal. Nothing needs to be
installed, and your database is only read, never modified.

| System | File |
|---|---|
| Windows | `sqlite-parcheck-v0.2.0-x86_64-pc-windows-msvc.zip` |
| macOS, Apple silicon | `sqlite-parcheck-v0.2.0-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `sqlite-parcheck-v0.2.0-x86_64-apple-darwin.tar.gz` |
| Linux, x86-64* | `sqlite-parcheck-v0.2.0-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, ARM64* | `sqlite-parcheck-v0.2.0-aarch64-unknown-linux-gnu.tar.gz` |

\* Needs glibc 2.34 or newer, as in Ubuntu 22.04, Debian 12 and RHEL 9. For others, such as Alpine, build it from source with
`cargo install --git https://github.com/EthernalFire58/sqlite-integrity-checker`.

The programs are not signed with a paid developer certificate, so Windows and macOS may warn about an unknown
developer. On macOS, `xattr -d com.apple.quarantine sqlite-parcheck` lifts the block. `SHA256SUMS` has the checksums,
and `gh attestation verify FILE --repo EthernalFire58/sqlite-integrity-checker` proves that a file was built by GitHub from the
source code here.

What is checked, what is not, and how it was tested is in the
[README](https://github.com/EthernalFire58/sqlite-integrity-checker#readme).
