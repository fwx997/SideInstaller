"""Prove symbol stripping rejects mutations to runtime code and metadata."""

import importlib.util
from pathlib import Path
import struct
import unittest


SPEC = importlib.util.spec_from_file_location("strip_release", Path(__file__).with_name("strip-release.py"))
strip_release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(strip_release)


def fixture(*, local=True, entry=4096, code=b"code", main=b"_main", imported=b"_puts", export=b"exports", indirect=None):
    names = ([b"local_debug"] if local else []) + [main, imported]
    strings, rows = bytearray(b"\0"), bytearray()
    for index, name in enumerate(names):
        offset = len(strings)
        strings.extend(name + b"\0")
        kind = 0xE if local and index == 0 else 1 if index == len(names) - 1 else 0xF
        rows.extend(struct.pack("<IBBHQ", offset, kind, 0 if kind == 1 else 1, 0, 0 if kind == 1 else 0x100001000))
    symbol_offset = 8192
    string_offset = symbol_offset + len(rows)
    indirect_offset = (string_offset + len(strings) + 3) & ~3
    export_offset = indirect_offset + 4
    end = export_offset + len(export)
    segment = struct.pack("<II16s4Q4I", 0x19, 152, b"__TEXT", 0x100000000, 8192, 0, 8192, 5, 5, 1, 0)
    section = struct.pack("<16s16s2Q8I", b"__text", b"__TEXT", 0x100001000, 4, 4096, 2, 0, 0, 0x80000400, 0, 0, 0)
    linkedit = struct.pack("<II16s4Q4I", 0x19, 72, b"__LINKEDIT", 0x100002000, 4096, 8192, end - 8192, 1, 1, 0, 0)
    symtab = struct.pack("<6I", 2, 24, symbol_offset, len(names), string_offset, len(strings))
    dynamic = [0, int(local), int(local), 1, int(local) + 1, 1, 0, 0, 0, 0, 0, 0, indirect_offset, 1, 0, 0, 0, 0]
    dysymtab = struct.pack("<20I", 0xB, 80, *dynamic)
    entrypoint = struct.pack("<IIQQ", 0x80000028, 24, entry, 0)
    export_command = struct.pack("<4I", 0x80000033, 16, export_offset, len(export))
    commands = segment + section + linkedit + symtab + dysymtab + entrypoint + export_command
    header = struct.pack("<8I", 0xFEEDFACF, 0x100000C, 0, 2, 6, len(commands), 0x200085, 0)
    data = bytearray(end)
    data[:len(header + commands)] = header + commands
    data[4096:4100] = code
    data[symbol_offset:symbol_offset + len(rows)] = rows
    data[string_offset:string_offset + len(strings)] = strings
    struct.pack_into("<I", data, indirect_offset, len(names) - 1 if indirect is None else indirect)
    data[export_offset:] = export
    return bytes(data)


class StripReleaseTests(unittest.TestCase):
    def test_removing_only_local_symbols_preserves_runtime(self):
        receipt = strip_release.verify(fixture(), fixture(local=False))
        self.assertEqual(receipt["local_symbols_before"], 1)
        self.assertEqual(receipt["local_symbols_after"], 0)
        self.assertEqual(receipt["external_symbols_preserved"], 2)
        self.assertTrue(receipt["loader_invariants_preserved"])
        self.assertGreater(receipt["saved_bytes"], 0)

    def test_code_changes_fail(self):
        with self.assertRaisesRegex(ValueError, "runtime data"):
            strip_release.verify(fixture(), fixture(local=False, code=b"evil"))

    def test_entrypoint_changes_fail(self):
        with self.assertRaisesRegex(ValueError, "runtime data"):
            strip_release.verify(fixture(), fixture(local=False, entry=4100))

    def test_external_symbol_changes_fail(self):
        with self.assertRaisesRegex(ValueError, "exported or undefined"):
            strip_release.verify(fixture(), fixture(local=False, main=b"_oops"))

    def test_undefined_symbol_changes_fail(self):
        with self.assertRaisesRegex(ValueError, "runtime data|exported or undefined"):
            strip_release.verify(fixture(), fixture(local=False, imported=b"_gets"))

    def test_export_trie_changes_fail(self):
        with self.assertRaisesRegex(ValueError, "runtime data"):
            strip_release.verify(fixture(), fixture(local=False, export=b"changed"))

    def test_indirect_symbol_retargeting_fails(self):
        with self.assertRaisesRegex(ValueError, "runtime data"):
            strip_release.verify(fixture(), fixture(local=False, indirect=0))

    def test_adding_a_local_symbol_fails(self):
        with self.assertRaisesRegex(ValueError, "local symbol"):
            strip_release.verify(fixture(local=False), fixture())

    def test_truncated_images_fail(self):
        with self.assertRaises(ValueError):
            strip_release.snapshot(fixture()[:-4])


if __name__ == "__main__":
    unittest.main()
