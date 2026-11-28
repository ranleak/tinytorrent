#!/usr/bin/env python3
"""Verify the finished installer would actually start on Windows.

`tests/check_payload.py` checks what the installer carries; this checks the
installer itself. Nothing here can run a Windows binary, so it reads the image
makensis produced and asserts the handful of properties that decide whether
the setup window opens or the process dies before it draws anything:

* 32-bit i386 code with no 16-bit address-size prefixes at the entry point
  (a stub compiled for x86_64 and down-switched with `-m32` mis-encodes every
  memory operand, and `call dword ptr [IAT]` becomes `call dword ptr [di]`);
* no base relocations, because makensis grows `.ndata` and slides the sections
  behind it while only repairing the resource directory - a relocatable image
  is then relocated by ASLR through a dangling table;
* the `.ndata` variable block was actually reserved, the resource directory
  still points at `.rsrc`, and `SizeOfImage` covers every section.

Each of those has shipped as an installer that crashed with `c0000005` before
showing a window, with only a Windows Error Reporting entry to debug from.

    python3 tests/check_installer.py [dist/TinyTorrent-Setup-1.0.0.exe]
"""

import glob
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "scripts"))

import pecheck  # noqa: E402  (needs the path above)


def find_default():
    candidates = sorted(glob.glob(os.path.join("dist", "TinyTorrent-Setup-*.exe")))
    if not candidates:
        raise SystemExit("no installer found in dist/; pass one as an argument")
    return candidates[-1]


def main(argv):
    path = argv[1] if len(argv) > 1 else find_default()
    if not os.path.exists(path):
        raise SystemExit(f"no such installer: {path}")
    pe = pecheck.read_pe(path)
    problems = pecheck.check_installer(pe)

    size = os.path.getsize(path)
    print(f"installer: {os.path.basename(path)}, {size / (1024 * 1024):.2f} MiB")
    print(f"  {pecheck.describe(pe)}")
    for section in pe.sections:
        print(f"  {section.name:<10} rva 0x{section.virtual_address:06x} "
              f"vsize 0x{section.virtual_size:06x} raw 0x{section.raw_size:06x}")
    if problems:
        print("PROBLEMS:")
        for problem in problems:
            print(" -", problem)
        return 1
    print("installer image looks launchable")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
