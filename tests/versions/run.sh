#!/bin/bash
# Computes many expressions with older versions of SQLite, which must get the same values as sqlite-parcheck.
# Needs curl, a C compiler, and Python. The sources of SQLite come from the packages of libsqlite3-sys.
set -eu
cd "$(dirname "$0")/../.."
dir=${1:-target/versions}
mkdir -p "$dir/values"
dir=$(realpath "$dir")

VALUES_DIR="$dir/values" cargo test --release --lib func:: -- --nocapture

build() {
    dir=$1 package=$2 kind=$3
    src=$dir/$package-$kind
    [ -f "$src/lib.so" ] && return
    mkdir -p "$src"
    curl -sSfL --retry 3 "https://static.crates.io/crates/libsqlite3-sys/libsqlite3-sys-$package.crate" |
        tar xz -C "$src" --strip-components=1
    # On other machines, and with some compilers, long double is not longer than double.
    case $kind-$(uname -m) in short-x86_64) flags=-mlong-double-64 ;; *) flags= ;; esac
    # shellcheck disable=SC2086
    cc -O1 -w -fPIC -shared $flags -DSQLITE_ENABLE_JSON1 -DSQLITE_ENABLE_MATH_FUNCTIONS -DSQLITE_OMIT_LOAD_EXTENSION -I"$src/sqlite3" \
        "$src/sqlite3/sqlite3.c" -o "$src/lib.so" -lm
}
export -f build

# 3.31, 3.35, 3.38, 3.41, 3.44, 3.45, 3.46, 3.49, 3.50
packages="0.18.0 0.22.2 0.24.2 0.26.0 0.27.0 0.28.0 0.30.1 0.32.0 0.35.0"
for p in $packages; do echo "$p long"; echo "$p short"; done |
    xargs -P "$(nproc)" -L1 bash -euo pipefail -c 'build "$0" "$1" "$2"' "$dir"
for p in $packages; do echo "$p-long"; echo "$p-short"; done |
    xargs -P "$(nproc)" -I{} python3 -I tests/versions/values.py "$dir/{}/lib.so" "$dir"/values/*.txt
echo "All values are equal."
