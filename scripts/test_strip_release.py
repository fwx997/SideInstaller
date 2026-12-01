"""Prove symbol stripping rejects mutations to runtime code and metadata."""

import importlib.util
import json
from pathlib import Path
import struct
import tempfile
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location("strip_release", Path(__file__).with_name("strip-release.py"))
strip_release = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(strip_release)


def fixture(*, local=True, entry=4096, code=b"code", main=b"_main", imported=b"_puts", export=b"exports",
            indirect=None, local_symbols=None, indirect_present=True):
    locals_ = local_symbols if local_symbols is not None else ([(b"local_debug", 0xE, 1, 0, 0x100001000)] if local else [])
    symbols = locals_ + [(main, 0xF, 1, 0, 0x100001000), (imported, 1, 0, 0, 0)]
    strings, rows = bytearray(b"\0"), bytearray()
    for name, kind, section, description, value in symbols:
        offset = len(strings)
        strings.extend(name + b"\0")
        rows.extend(struct.pack("<IBBHQ", offset, kind, section, description, value))
    symbol_offset = 8192
    string_offset = symbol_offset + len(rows)
    indirect_offset = (string_offset + len(strings) + 3) & ~3
    export_offset = indirect_offset + (4 if indirect_present else 0)
    end = export_offset + len(export)
    segment = struct.pack("<II16s4Q4I", 0x19, 152, b"__TEXT", 0x100000000, 8192, 0, 8192, 5, 5, 1, 0)
    section = struct.pack("<16s16s2Q8I", b"__text", b"__TEXT", 0x100001000, 4, 4096, 2, 0, 0, 0x80000400, 0, 0, 0)
    linkedit = struct.pack("<II16s4Q4I", 0x19, 72, b"__LINKEDIT", 0x100002000, 4096, 8192, end - 8192, 1, 1, 0, 0)
    symtab = struct.pack("<6I", 2, 24, symbol_offset, len(symbols), string_offset, len(strings))
    dynamic = [0, len(locals_), len(locals_), 1, len(locals_) + 1, 1, 0, 0, 0, 0, 0, 0,
               indirect_offset if indirect_present else 0, int(indirect_present), 0, 0, 0, 0]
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
    if indirect_present:
        struct.pack_into("<I", data, indirect_offset, len(symbols) - 1 if indirect is None else indirect)
    data[export_offset:] = export
    return bytes(data)


class StripReleaseTests(unittest.TestCase):
    compatible = (b"radr://5614542", 0x3C, 0, 0, 0x05614542)
    removed = (b"a_long_debug_symbol_removed_to_make_room_for_the_compatibility_stab", 0xE, 1, 0, 0x100001000)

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

    def test_apple_indirect_index_zero_workaround_is_allowed(self):
        receipt = strip_release.verify(fixture(local_symbols=[self.removed]), fixture(local_symbols=[self.compatible]))
        self.assertTrue(receipt["compatibility_symbol_added"])
        self.assertEqual(receipt["local_symbols_after"], 1)
        self.assertEqual(receipt["external_symbols_preserved"], 2)

    def test_compatibility_symbol_requires_every_exact_field(self):
        for index, replacement in enumerate((b"radr://5614543", 0x3E, 1, 1, 0x05614543)):
            changed = list(self.compatible)
            changed[index] = replacement
            with self.subTest(field=index), self.assertRaisesRegex(ValueError, "local symbol"):
                strip_release.verify(fixture(local_symbols=[self.removed]), fixture(local_symbols=[tuple(changed)]))

    def test_duplicate_compatibility_symbol_fails(self):
        with self.assertRaisesRegex(ValueError, "local symbol"):
            strip_release.verify(fixture(local_symbols=[self.removed]), fixture(local_symbols=[self.compatible] * 2))

    def test_compatibility_symbol_requires_indirect_table(self):
        with self.assertRaisesRegex(ValueError, "local symbol"):
            strip_release.verify(fixture(local_symbols=[self.removed], indirect_present=False),
                                 fixture(local_symbols=[self.compatible], indirect_present=False))

    def test_compatibility_symbol_cannot_accompany_retained_local(self):
        retained = (b"retained", 0xE, 1, 0, 0x100001000)
        with self.assertRaisesRegex(ValueError, "local symbol"):
            strip_release.verify(fixture(local_symbols=[self.removed, retained]),
                                 fixture(local_symbols=[self.compatible, retained]))

    def test_compatibility_symbol_must_be_first(self):
        changed = bytearray(fixture(local_symbols=[self.compatible]))
        changed[8192:8224] = changed[8208:8224] + changed[8192:8208]
        with self.assertRaisesRegex(ValueError, "local symbol"):
            strip_release.verify(fixture(local_symbols=[self.removed]), bytes(changed))

    def test_compatibility_symbol_does_not_allow_runtime_changes(self):
        with self.assertRaisesRegex(ValueError, "runtime data"):
            strip_release.verify(fixture(local_symbols=[self.removed]),
                                 fixture(local_symbols=[self.compatible], code=b"evil"))

    def test_verification_failure_preserves_input_and_diagnostics(self):
        before, after = fixture(local=False), fixture()
        with tempfile.TemporaryDirectory() as temporary:
            binary = Path(temporary) / "application"
            diagnostics = Path(temporary) / "diagnostics"
            binary.write_bytes(before)
            def simulated_strip(command, **kwargs):
                Path(command[4]).write_bytes(after)
            with patch.object(strip_release.subprocess, "run", side_effect=simulated_strip):
                with self.assertRaisesRegex(ValueError, "local_debug"):
                    strip_release.strip_binary(binary, diagnostics)
            self.assertEqual(binary.read_bytes(), before)
            self.assertEqual((diagnostics / "before.macho").read_bytes(), before)
            self.assertEqual((diagnostics / "after.macho").read_bytes(), after)
            record = json.loads((diagnostics / "verification-failure.json").read_text())
            self.assertEqual(record["added_local_symbols"][0]["name"], "local_debug")
            self.assertFalse(list(binary.parent.glob(".strip-release-*")))

    def test_truncated_images_fail(self):
        with self.assertRaises(ValueError):
            strip_release.snapshot(fixture()[:-4])


if __name__ == "__main__":
    unittest.main()
