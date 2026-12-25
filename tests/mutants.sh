#!/bin/bash
# Tests of the tests: breaks the program in some 2,900 ways, one at a time. What the quick tests do
# not notice is tried again with more thorough ones. Needs cargo-mutants 27.
# Usage: tests/mutants.sh [SHARD/SHARDS]; the results are in target/mutants.
set -euo pipefail
cd "$(dirname "$0")/.."
export LC_ALL=C
# The time limits are several times what the tests need without a change, so that slow ones do not count as endless.
# A broken program may never stop asking for memory or writing.
ulimit -v 6000000 -f 4000000
out=target/mutants
rm -rf $out
mkdir -p $out

# 2 and 3 mean that some were missed or ran out of time. 4 would mean that the tests fail without any
# change, which would make the results worthless.
run() {
  code=0
  cargo mutants --build-timeout 300 -o $out "$@" || code=$?
  [ $code = 0 ] || [ $code = 2 ] || [ $code = 3 ]
}

GRAMMAR_LIMIT=2 FUZZ_ROUNDS=400 SCHEMA_ROUNDS=40 EXPR_ROUNDS=4000 run -j3 --timeout 400 --shard "${1:-0/1}" --sharding round-robin
cp $out/mutants.out/{caught,missed,timeout,unviable}.txt $out/

sort -u $out/missed.txt > $out/again.txt
if [ -s $out/again.txt ]; then
  # Everything else counts as done.
  cargo mutants --list | sort -u | comm -23 - $out/again.txt > $out/mutants.out/previously_caught.txt
  FUZZ_ROUNDS=5000 SCHEMA_ROUNDS=400 EXPR_ROUNDS=100000 FTS_ROUNDS=2000 \
    run -j2 --timeout 1200 --iterate --config .cargo/mutants-thorough.toml
  cat $out/mutants.out/{caught,missed,timeout}.txt | sort -u | cmp - $out/again.txt
  cat $out/mutants.out/caught.txt >> $out/caught.txt
  cat $out/mutants.out/timeout.txt >> $out/timeout.txt
  cp $out/mutants.out/missed.txt $out/missed.txt
fi
wc -l $out/{caught,missed,timeout,unviable}.txt
