#!/bin/bash
# Compares sqlite-parcheck with SQLite on databases made by the developers of SQLite:
#
# 1. fuzzdata3.db and fuzzdata7.db: some 10,000 databases, nearly all damaged, that fuzzers found
#    to be interesting.
# 2. Whatever SQLite's own test suite leaves on disk after each of its test cases: some 24,000
#    databases, among them those of its tests for corruption.
#
# Needs git, a C compiler, Tcl with its headers (Debian: tcl-dev), and 5 GB of disk.
# Usage: tests/sqlite_suite/run.sh [WORK_DIRECTORY]
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "${1:-target/sqlite_suite}"
work=$(cd "${1:-target/sqlite_suite}" && pwd)
jobs=$(getconf _NPROCESSORS_ONLN)
commit=50453c025c7b71cf55993ac07cc86350e9cd8385

if [ ! -e "$work/done" ]; then
  [ -d "$work/src" ] || git init -q "$work/src"
  cd "$work/src"
  git fetch -q --depth 1 https://github.com/sqlite/sqlite "$commit"
  git checkout -qf "$commit"
  cat "$here/snap.tcl" >> test/tester.tcl
  # As the last line of the procedure that runs a test case.
  sed -i.bak '/^proc do_test {name cmd expected} {$/,/^}$/ s/^}$/  snap_db $name\n}/' test/tester.tcl
  grep -q '^  snap_db \$name$' test/tester.tcl

  mkdir -p "$work/packed" "$work/build" "$work/snap"
  cp test/fuzzdata3.db test/fuzzdata7.db "$work/packed/"
  cd "$work/build"
  ../src/configure --enable-all > configure.log
  make -j"$jobs" testfixture > make.log 2>&1

  # Lists of other tests, simulated failures of memory and disk, and measurements of speed: slow,
  # and they leave the same few databases over and over.
  skip='fault|malloc|ioerr|crash|thread|speed|/(all|full|quick|veryquick|extraquick|permutations|soak|memleak|fuzz)\.test'
  skip="$skip|/(big|sort|vec1|e_wal|intck)|/(sharedA|expert1|vtab_err|walthread|zerodamage)\.test"

  # Every test file on its own; those that take longer have saved enough by then.
  one() {
    name=$(basename "$1" .test)
    dir="$work/run/$name"
    mkdir -p "$dir"
    cd "$dir"
    SNAPDIR="$work/snap/$name" timeout 25 "$work/build/testfixture" "$1" > "$work/run/$name.log" 2>&1 || true
    rm -rf "$dir"
  }
  export -f one
  export work
  find "$work/src/test" "$work/src/ext" -name '*.test' | grep -vE "$skip" | sort | xargs -P "$jobs" -I{} bash -c 'one {}'
  touch "$work/done"
fi

cd "$here/../.."
SQLITE_CORPUS="$work/packed:$work/snap" cargo test --release --test official -- --ignored --nocapture
