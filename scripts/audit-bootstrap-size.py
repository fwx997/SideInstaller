"""Measure release codegen choices without changing the production profile."""

import argparse
import hashlib
from importlib.metadata import version
import io
import json
import os
from pathlib import Path
import struct
import subprocess
import zipfile


ROOT = Path(__file__).resolve().parents[1]
TARGET = "aarch64-unknown-linux-musl"


def run(*arguments, env=None):
    return subprocess.check_output(arguments, cwd=ROOT, env=env, text=True).strip()


def elf_sections(data):
    if data[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<HH", data, 16) != (2, 183):
        raise ValueError("Expected a static ARM64 ELF64 executable")
    program_offset = struct.unpack_from("<Q", data, 32)[0]
    program_size, program_count = struct.unpack_from("<HH", data, 54)
    if any(struct.unpack_from("<I", data, program_offset + i * program_size)[0] == 3
           for i in range(program_count)):
        raise ValueError("The executable requires a dynamic interpreter")
    offset = struct.unpack_from("<Q", data, 40)[0]
    size, count, names_index = struct.unpack_from("<HHH", data, 58)
    headers = [struct.unpack_from("<IIQQQQIIQQ", data, offset + i * size) for i in range(count)]
    names_header = headers[names_index]
    names = data[names_header[4]:names_header[4] + names_header[5]]
    sections = {names[item[0]:].split(b"\0", 1)[0].decode(): item[5] for item in headers}
    if ".symtab" in sections or any(name.startswith(".debug") for name in sections):
        raise ValueError("Release still contains debug information or local symbols")
    if not sections.get(".eh_frame") or not sections.get(".gcc_except_table"):
        raise ValueError("Exception unwinding sections must be preserved")
    return sections


def zip_size(data):
    output = io.BytesIO()
    with zipfile.ZipFile(output, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as archive:
        archive.writestr("siboot-aarch64", data)
        return archive.getinfo("siboot-aarch64").compress_size


def measure(units, output):
    env = dict(os.environ, CARGO_TARGET_DIR=str(ROOT / "bootstrap/target"),
               CARGO_PROFILE_RELEASE_CODEGEN_UNITS=str(units),
               RUSTFLAGS="-C target-feature=+crt-static -C relocation-model=static")
    subprocess.run(["cargo", "zigbuild", "--manifest-path", "bootstrap/Cargo.toml",
                    "--release", "--locked", "--target", TARGET], cwd=ROOT, env=env,
                   check=True, timeout=2400)
    source = ROOT / "bootstrap/target" / TARGET / "release/siboot"
    data = source.read_bytes()
    destination = output / f"siboot-cgu{units}-aarch64"
    destination.write_bytes(data)
    destination.chmod(0o755)
    smoke = {}
    for option in ("--version", "--help"):
        result = subprocess.run(["qemu-aarch64", str(destination), option], cwd=ROOT,
                                capture_output=True, text=True, check=True, timeout=30)
        smoke[option] = result.stdout + result.stderr
    if "--certificate" not in smoke["--help"]:
        raise ValueError("Certificate import is missing from the bootstrap CLI")
    return {"codegen_units": units, "bytes": len(data), "zip_deflate9_bytes": zip_size(data),
            "sha256": hashlib.sha256(data).hexdigest(), "sections": elf_sections(data), "smoke": smoke}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    report = {"source_commit": run("git", "rev-parse", "HEAD"),
              "rustc": run("rustc", "--version", "--verbose"),
              "cargo_zigbuild": version("cargo-zigbuild"),
              "zig": version("ziglang"),
              "profile": {"opt_level": 3, "lto": "thin", "strip": True},
              "lock_sha256": hashlib.sha256((ROOT / "bootstrap/Cargo.lock").read_bytes()).hexdigest(),
              "measurements": []}
    for units in (16, 1):
        report["measurements"].append(measure(units, output))
        (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    baseline, candidate = report["measurements"]
    if baseline["smoke"] != candidate["smoke"]:
        raise ValueError("The two executables disagree on their CLI output")
    report["saved_bytes"] = baseline["bytes"] - candidate["bytes"]
    report["saved_zip_bytes"] = baseline["zip_deflate9_bytes"] - candidate["zip_deflate9_bytes"]
    report["smoke_outputs_identical"] = True
    report["real_device_tested"] = False
    (output / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps({key: report[key] for key in ("source_commit", "saved_bytes", "saved_zip_bytes")}))


if __name__ == "__main__":
    main()
