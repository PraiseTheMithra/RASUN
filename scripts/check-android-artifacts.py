#!/usr/bin/env python3
"""Check native ABI packaging and ELF page alignment without contacting services."""

import os
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("Usage: check-android-artifacts.py LIBRARY.aar DEMO.apk")
    ndk = Path(os.environ["ANDROID_NDK_HOME"])
    readers = list(ndk.glob("toolchains/llvm/prebuilt/*/bin/llvm-readelf"))
    if len(readers) != 1:
        raise SystemExit("Expected exactly one NDK llvm-readelf executable")

    for filename, prefix, libraries in [
        (sys.argv[1], "jni", ["librasun_ffi.so"]),
        (sys.argv[2], "lib", ["librasun_ffi.so", "libjnidispatch.so"]),
    ]:
        with zipfile.ZipFile(filename) as archive, tempfile.TemporaryDirectory(prefix="rasun-elf-") as directory:
            for abi in ["arm64-v8a", "x86_64"]:
                for library in libraries:
                    member = f"{prefix}/{abi}/{library}"
                    if member not in archive.namelist():
                        raise SystemExit(f"Missing {member} in {filename}")
                    local = Path(directory) / f"{abi}-{library}"
                    contents = archive.read(member)
                    machine = {"arm64-v8a": 183, "x86_64": 62}[abi]
                    if (len(contents) < 20 or contents[:6] != b"\x7fELF\x02\x01"
                            or int.from_bytes(contents[18:20], "little") != machine):
                        raise SystemExit(f"{member} is not an ELF64 library for {abi}")
                    local.write_bytes(contents)
                    headers = subprocess.check_output([str(readers[0]), "--program-headers", "--wide", str(local)], text=True)
                    alignments = [int(line.split()[-1], 16) for line in headers.splitlines() if line.lstrip().startswith("LOAD ")]
                    if not alignments or any(alignment < 16384 for alignment in alignments):
                        raise SystemExit(f"{member} does not have 16 KiB ELF LOAD alignment")
                    print(f"PASS {Path(filename).name}: {member}, 16 KiB ELF alignment")


if __name__ == "__main__":
    main()
