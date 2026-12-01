#!/usr/bin/env python3
"""Strip local symbols in staged release executables, checking loader invariants."""

import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import plistlib
import shutil
import struct
import subprocess
import tempfile


LINKEDIT_DATA = {0x1E, 0x26, 0x29, 0x2E, 0x80000033, 0x80000034}
ZERO_FILL = {1, 0xC, 0x12}
# Apple's cctools/misc/strip.c inserts this N_OPT stab at index zero when
# stripping removes every local symbol but an indirect-symbol table remains.
# See its hack_5614542 block and include/mach-o/stab.h (N_OPT = 0x3c).
STRIP_COMPATIBILITY_SYMBOL = (b"radr://5614542", 0x3C, 0, 0, 0x05614542)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def region(data, offset, size):
    if offset < 0 or size < 0 or offset + size > len(data):
        raise ValueError("Mach-O data extends outside the executable")
    return data[offset:offset + size]


def commands(data):
    if len(data) < 32 or data[:4] != b"\xcf\xfa\xed\xfe":
        raise ValueError("Expected a thin, little-endian Mach-O 64 executable")
    header = struct.unpack_from("<8I", data)
    if header[1] != 0x100000C or header[3] not in (2, 6):
        raise ValueError("Only arm64 application or library images can be stripped")
    end = 32 + header[5]
    region(data, 32, header[5])
    offset, result = 32, []
    for _ in range(header[4]):
        command, size = struct.unpack("<II", region(data, offset, 8))
        if size < 8 or size % 8 or offset + size > end:
            raise ValueError("Invalid Mach-O load command")
        result.append((command, region(data, offset, size)))
        offset += size
    if offset != end:
        raise ValueError("The Mach-O command count and byte count disagree")
    return (header[:4] + header[6:]), result


def symbols(data, load_commands):
    entries = [payload for command, payload in load_commands if command == 2]
    if len(entries) != 1:
        raise ValueError("Expected exactly one symbol table")
    offset, count, string_offset, string_size = struct.unpack_from("<4I", entries[0], 8)
    strings = region(data, string_offset, string_size)
    table = region(data, offset, count * 16)
    result = []
    for index, kind, section, description, value in struct.iter_unpack("<IBBHQ", table):
        if index >= len(strings):
            raise ValueError("Invalid symbol name index")
        end = strings.find(b"\0", index)
        if end < 0:
            raise ValueError("Unterminated symbol name")
        result.append((strings[index:end], kind, section, description, value))
    return result


def segment(data, payload):
    if len(payload) < 72:
        raise ValueError("Truncated segment command")
    name = payload[8:24].rstrip(b"\0")
    vm, vm_size, file_offset, file_size, max_prot, init_prot, count, flags = struct.unpack_from("<4Q4I", payload, 24)
    if len(payload) != 72 + 80 * count:
        raise ValueError("Invalid segment section table")
    # Only LINKEDIT's file size and mapped size may shrink after stripping.
    if name == b"__LINKEDIT":
        if count:
            raise ValueError("Unexpected sections in LINKEDIT")
        return (name, vm, max_prot, init_prot, flags), []
    sections = []
    for start in range(72, len(payload), 80):
        item = payload[start:start + 80]
        length = struct.unpack_from("<Q", item, 40)[0]
        offset, _, reloc_offset, reloc_count, section_flags = struct.unpack_from("<5I", item, 48)
        if reloc_offset or reloc_count:
            raise ValueError("Section relocations need a dedicated stripping verifier")
        content = b"" if section_flags & 0xFF in ZERO_FILL else region(data, offset, length)
        sections.append((item, digest(content)))
    return (name, vm, vm_size, file_offset, file_size, max_prot, init_prot, flags), sections


def indirect_symbols(data, payload, table):
    values = struct.unpack_from("<18I", payload, 8)
    # Current iOS executables use indirect symbols, with no old-style module,
    # table-of-contents or relocation tables. Refuse unknown layouts.
    if any(values[6:12]) or any(values[14:]):
        raise ValueError("Legacy dynamic symbol tables require a dedicated verifier")
    offset, count = values[12:14]
    result = []
    for (index,) in struct.iter_unpack("<I", region(data, offset, count * 4)):
        if index & 0xC0000000:
            result.append(index)
        elif index < len(table):
            result.append(table[index])
        else:
            raise ValueError("Invalid indirect symbol index")
    return result


def snapshot(data):
    header, load_commands = commands(data)
    table = symbols(data, load_commands)
    invariant = {"header": header, "segments": [], "sections": [], "commands": [], "indirect": []}
    for command, payload in load_commands:
        if command == 0x19:
            mapping, sections = segment(data, payload)
            invariant["segments"].append(mapping)
            invariant["sections"].extend(sections)
        elif command == 0xB:
            invariant["indirect"].append(indirect_symbols(data, payload, table))
        elif command in LINKEDIT_DATA:
            offset, size = struct.unpack_from("<II", payload, 8)
            invariant["commands"].append((command, digest(region(data, offset, size))))
        elif command in (0x22, 0x80000022):
            values = struct.unpack_from("<10I", payload, 8)
            blocks = [digest(region(data, values[n], values[n + 1])) for n in range(0, 10, 2)]
            invariant["commands"].append((command, blocks))
        elif command not in (2, 0x1D):
            # LC_MAIN, thread state, UUID, dependencies, runpaths and every
            # other load command must remain byte-identical.
            invariant["commands"].append((command, payload))
    external = Counter(symbol for symbol in table if symbol[1] & 1 and not symbol[1] & 0xE0)
    local = Counter(symbol for symbol in table if not symbol[1] & 1 or symbol[1] & 0xE0)
    return invariant, external, local


def symbol_details(counter):
    return [{"name": symbol[0].decode("utf-8", errors="replace")[:240],
             "type": hex(symbol[1]), "section": symbol[2], "description": hex(symbol[3]),
             "value": hex(symbol[4]), "count": count} for symbol, count in counter.most_common(16)]


def compatibility_symbol_added(original, after, added, kept_local):
    expected = Counter({STRIP_COMPATIBILITY_SYMBOL: 1})
    if added != expected or kept_local != expected or not any(original["indirect"]):
        return False
    _, load_commands = commands(after)
    return symbols(after, load_commands)[0] == STRIP_COMPATIBILITY_SYMBOL


def verify(before, after):
    original, external, local = snapshot(before)
    revised, kept_external, kept_local = snapshot(after)
    if original != revised:
        changed = [key for key in original if original[key] != revised[key]]
        raise ValueError("Stripping changed runtime data: " + ", ".join(changed))
    if external != kept_external:
        raise ValueError("Stripping changed an exported or undefined symbol")
    added = kept_local - local
    compatible = compatibility_symbol_added(original, after, added, kept_local)
    if added and not compatible:
        raise ValueError("Stripping added or changed a local symbol: " + json.dumps(symbol_details(added)))
    if len(after) > len(before):
        raise ValueError("Stripping increased the executable size")
    return {"before_bytes": len(before), "after_bytes": len(after), "saved_bytes": len(before) - len(after),
            "before_sha256": digest(before), "after_sha256": digest(after),
            "local_symbols_before": sum(local.values()), "local_symbols_after": sum(kept_local.values()),
            "compatibility_symbol_added": compatible,
            "external_symbols_preserved": sum(external.values()),
            "runtime_sections_preserved": len(original["sections"]), "loader_invariants_preserved": True}


def executable(bundle):
    info = plistlib.loads((bundle / "Info.plist").read_bytes())
    name = info.get("CFBundleExecutable")
    if not isinstance(name, str) or not name or Path(name).name != name:
        raise ValueError("The app bundle has an invalid executable name")
    binary = bundle / name
    if binary.is_symlink() or not binary.is_file():
        raise ValueError("The staged executable must be a regular file")
    return binary


def save_diagnostics(directory, before, after, error):
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "before.macho").write_bytes(before)
    (directory / "after.macho").write_bytes(after)
    report = {"error": str(error), "before_sha256": digest(before), "after_sha256": digest(after)}
    try:
        _, _, original_local = snapshot(before)
        _, _, stripped_local = snapshot(after)
        report["added_local_symbols"] = symbol_details(stripped_local - original_local)
        report["local_symbols_before"] = sum(original_local.values())
        report["local_symbols_after"] = sum(stripped_local.values())
    except (ValueError, struct.error) as diagnostic_error:
        report["symbol_read_error"] = str(diagnostic_error)
    (directory / "verification-failure.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print("Saved stripping failure evidence: " + str(directory), flush=True)


def strip_binary(binary, diagnostics=None):
    before = binary.read_bytes()
    with tempfile.TemporaryDirectory(prefix=".strip-release-", dir=binary.parent) as temporary:
        stripped = Path(temporary) / binary.name
        subprocess.run(["xcrun", "strip", "-x", "-o", str(stripped), str(binary)], check=True)
        after = stripped.read_bytes()
        try:
            result = verify(before, after)
        except (ValueError, struct.error) as error:
            if diagnostics is not None:
                save_diagnostics(diagnostics, before, after, error)
            raise
        shutil.copymode(binary, stripped)
        stripped.replace(binary)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", type=Path)
    parser.add_argument("--receipt", required=True, type=Path)
    parser.add_argument("--diagnostics", type=Path, help="Save failed before/after images (default: beside receipt)")
    args = parser.parse_args()
    app = args.app.resolve(strict=True)
    if app.suffix != ".app" or app.parent.name != "Payload":
        raise ValueError("Only a staged Payload/*.app may be stripped")
    bundles = [app, *sorted(app.glob("PlugIns/*.appex")), *sorted(app.glob("Extensions/*.appex"))]
    records = []
    diagnostics = args.diagnostics or args.receipt.parent / "strip-diagnostics"
    for bundle in bundles:
        if bundle.is_symlink() or not bundle.resolve().is_relative_to(app):
            raise ValueError("An extension escaped the staged app")
        binary = executable(bundle)
        relative = binary.relative_to(app.parent)
        records.append({"path": str(relative), **strip_binary(binary, diagnostics / relative)})
    receipt = {"tool": "xcrun strip -x", "files": records,
               "saved_bytes": sum(record["saved_bytes"] for record in records)}
    args.receipt.parent.mkdir(parents=True, exist_ok=True)
    args.receipt.write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(f"Verified local-symbol stripping: {receipt['saved_bytes']:,} bytes removed")


if __name__ == "__main__":
    main()
