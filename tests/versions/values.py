"""Computes expressions with one version of SQLite, and compares the values with those of sqlite-parcheck.

values.py LIBRARY FILE...   The files come from `VALUES_DIR=... cargo test --lib func::`.
"""
import ctypes as C
import struct
import sys
from pathlib import Path

lib, P = C.CDLL(sys.argv[1]), C.c_void_p
for name, result, *args in [
    ("sqlite3_open", C.c_int, C.c_char_p, C.POINTER(P)),
    ("sqlite3_exec", C.c_int, P, C.c_char_p, P, P, P),
    ("sqlite3_prepare_v2", C.c_int, P, C.c_char_p, C.c_int, C.POINTER(P), P),
    ("sqlite3_step", C.c_int, P),
    ("sqlite3_finalize", C.c_int, P),
    ("sqlite3_errmsg", C.c_char_p, P),
    ("sqlite3_libversion", C.c_char_p),
    ("sqlite3_column_type", C.c_int, P, C.c_int),
    ("sqlite3_column_int64", C.c_int64, P, C.c_int),
    ("sqlite3_column_double", C.c_double, P, C.c_int),
    ("sqlite3_column_text", P, P, C.c_int),
    ("sqlite3_column_blob", P, P, C.c_int),
    ("sqlite3_column_bytes", C.c_int, P, C.c_int),
]:
    getattr(lib, name).restype, getattr(lib, name).argtypes = result, args


version, bad = lib.sqlite3_libversion().decode(), 0
number = tuple(map(int, version.split(".")))


def compute(db, sql):
    """The value, or None if this version does not have the function."""
    q = P()
    if lib.sqlite3_prepare_v2(db, b"SELECT " + sql, -1, C.byref(q), None):
        message = lib.sqlite3_errmsg(db).decode(errors="replace")
        # The operators -> and ->> came with 3.38.
        old = "no such function" in message or b"->" in sql and number < (3, 38)
        return None if old else "error: " + message
    if lib.sqlite3_step(q) != 100:
        value = "error: " + lib.sqlite3_errmsg(db).decode(errors="replace")
    else:
        kind = lib.sqlite3_column_type(q, 0)
        if kind == 1:
            value = f"I{lib.sqlite3_column_int64(q, 0)}"
        elif kind == 2:
            value = "R" + struct.pack(">d", lib.sqlite3_column_double(q, 0) + 0.0).hex()
        elif kind == 5:
            value = "N"
        else:
            at = (lib.sqlite3_column_text if kind == 3 else lib.sqlite3_column_blob)(q, 0)
            n = lib.sqlite3_column_bytes(q, 0)
            value = ("T" if kind == 3 else "B") + (C.string_at(at, n).hex() if n else "")
    lib.sqlite3_finalize(q)
    return value


for file in sys.argv[2:]:
    db, equal, missing, different = P(), 0, 0, []
    lib.sqlite3_open(b":memory:", C.byref(db))
    encoding = Path(file).name.split(".")[1]
    lib.sqlite3_exec(db, f"PRAGMA encoding = '{encoding}'; CREATE TABLE t(a)".encode(), None, None, None)
    for line in Path(file).read_bytes().split(b"\0")[:-1]:
        ours, sql = line.split(b" ", 1)
        theirs = compute(db, sql)
        if theirs is None:
            missing += 1
        elif theirs == ours.decode():
            equal += 1
        else:
            different.append(f"  {sql.decode()}\n    SQLite: {theirs}, here: {ours.decode()}")
    print(f"{version} {Path(file).stem}: {equal} equal, {missing} without the function, {len(different)} different")
    print("\n".join(different[:10]), end="\n" if different else "")
    bad += len(different)
sys.exit(bad > 0)
