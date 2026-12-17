#!/usr/bin/env python3
"""Writes src/tds_codepages.bin from go-mssqldb's internal/cp tables, so varchar text decodes as the Go driver's does.

Usage: tds-codepages.py <go-mssqldb module directory> <output file>

Format: "TDSCP1", a u16 page count, then per page a u16 code page number, 256 i32 single-byte runes (-1 for a lead
byte), a u32 pair count and that many (u16 double-byte code, u32 rune) pairs sorted by code. Little-endian throughout.
"""
import pathlib
import re
import struct
import sys

PAGES = [437, 850, 874, 932, 936, 949, 950, 1250, 1251, 1252, 1253, 1254, 1255, 1256, 1257, 1258]


def page(source: str):
    single = source[source.index("sb: [256]rune{") :]
    single = single[: single.index("},")]
    runes = [int(token, 0) for token in re.findall(r"^\s*(-?0x[0-9A-Fa-f]+|-1)\s*,", single, re.M)]
    assert len(runes) == 256, len(runes)
    pairs = []
    if "db: map[int]rune{" in source:
        double = source[source.index("db: map[int]rune{") :]
        pairs = [(int(key, 16), int(value, 16)) for key, value in re.findall(r"^\s*0x([0-9A-Fa-f]+):\s*0x([0-9A-Fa-f]+)\s*,", double, re.M)]
    pairs.sort()
    return runes, pairs


def main():
    module, output = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2])
    data = bytearray(b"TDSCP1")
    data += struct.pack("<H", len(PAGES))
    for number in PAGES:
        runes, pairs = page((module / "internal" / "cp" / f"cp{number}.go").read_text())
        data += struct.pack("<H", number)
        data += struct.pack("<256i", *runes)
        data += struct.pack("<I", len(pairs))
        for key, value in pairs:
            data += struct.pack("<HI", key, value)
    output.write_bytes(bytes(data))


if __name__ == "__main__":
    main()
