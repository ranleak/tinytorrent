#!/usr/bin/env python3
"""A tiny PE reader, plus the invariants an NSIS stub and installer must meet.

Nothing in the build environment can *run* a Windows binary, so the only way to
catch a stub that crashes on launch is to check the image we produced. Two
mistakes are cheap to make when cross-linking the exehead with Zig/lld and
impossible to notice on Linux; both of them end as `c0000005` the moment the
installer starts, before any window appears:

1. **Wrong compiler target.** `clang -target x86_64-windows-gnu -m32` emits an
   i386 object whose memory operands keep the 64-bit encoding with a `0x67`
   address-size override. Decoded as real 32-bit code, `call dword ptr [IAT]`
   becomes `call dword ptr [di]`, so the first import call jumps through a
   garbage pointer. See `address_size_prefix_at_entry()`.
2. **A base relocation table.** `makensis` grows the `.ndata` section to hold
   the script's variables (`CResourceEditor::SetPESectionVirtualSize`) and
   slides every later section up, but only repairs the *resource* data
   directory. A `.reloc` section left in the stub therefore ends up with a
   dangling `IMAGE_DIRECTORY_ENTRY_BASERELOC`, and because makensis also sets
   `IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE`, Windows relocates the image using
   that garbage table: every absolute address in the installer is then wrong.
   NSIS' own build avoids this with `-Wl,--disable-reloc-section`; with lld the
   equivalent is `-fixed`. See `check_relocations()`.

Used by `scripts/build_nsis.py` for every stub it links and by
`tests/check_installer.py` for the finished installer. Standard library only.
"""

from __future__ import annotations

import struct
from pathlib import Path

IMAGE_FILE_MACHINE_I386 = 0x014C
IMAGE_FILE_RELOCS_STRIPPED = 0x0001
IMAGE_FILE_EXECUTABLE_IMAGE = 0x0002

IMAGE_SCN_CNT_UNINITIALIZED_DATA = 0x00000080
IMAGE_SCN_MEM_EXECUTE = 0x20000000
IMAGE_SCN_MEM_READ = 0x40000000
IMAGE_SCN_MEM_WRITE = 0x80000000

DIR_RESOURCE = 2
DIR_BASERELOC = 5
DIR_NAMES = {0: "export", 1: "import", 2: "resource", 3: "exception",
             4: "security", 5: "basereloc", 6: "debug", 9: "tls",
             10: "load config", 12: "IAT", 13: "delay import"}

NDATA_SECTION = ".ndata"
SUBSYSTEM_WINDOWS_GUI = 2


class Section:
    __slots__ = ("name", "virtual_size", "virtual_address", "raw_size",
                 "raw_pointer", "characteristics")

    def __init__(self, name, vsize, vaddr, rsize, rptr, chars):
        self.name = name
        self.virtual_size = vsize
        self.virtual_address = vaddr
        self.raw_size = rsize
        self.raw_pointer = rptr
        self.characteristics = chars

    @property
    def mapped_size(self) -> int:
        return max(self.virtual_size, self.raw_size)

    def contains(self, rva: int) -> bool:
        return self.virtual_address <= rva < self.virtual_address + self.mapped_size

    def __repr__(self) -> str:
        return (f"<{self.name} rva=0x{self.virtual_address:x} "
                f"vsize=0x{self.virtual_size:x} raw=0x{self.raw_size:x}>")


class PEImage:
    """Just enough of a PE32 image for the checks below."""

    def __init__(self, path: Path, data: bytes):
        self.path = Path(path)
        self.data = data
        if data[:2] != b"MZ":
            raise ValueError(f"{path}: not a PE file (no MZ signature)")
        pe = struct.unpack_from("<I", data, 0x3C)[0]
        if data[pe:pe + 4] != b"PE\0\0":
            raise ValueError(f"{path}: not a PE file (no PE signature)")
        fh = pe + 4
        (self.machine, nsections, _ts, _psym, _nsym, optsize,
         self.characteristics) = struct.unpack_from("<HHIIIHH", data, fh)
        opt = fh + 20
        self.magic = struct.unpack_from("<H", data, opt)[0]
        if self.magic != 0x10B:
            raise ValueError(f"{path}: expected a PE32 image, got magic 0x{self.magic:x}")
        (self.size_of_code, self.size_of_initialized_data,
         self.size_of_uninitialized_data, self.entry_point,
         _base_of_code) = struct.unpack_from("<IIIII", data, opt + 4)
        self.image_base = struct.unpack_from("<I", data, opt + 28)[0]
        self.section_alignment, self.file_alignment = struct.unpack_from("<II", data, opt + 32)
        self.size_of_image, self.size_of_headers = struct.unpack_from("<II", data, opt + 56)
        self.subsystem, self.dll_characteristics = struct.unpack_from("<HH", data, opt + 68)
        ndirs = struct.unpack_from("<I", data, opt + 92)[0]
        self.directories = []
        for i in range(ndirs):
            self.directories.append(struct.unpack_from("<II", data, opt + 96 + 8 * i))
        sh = opt + optsize
        self.sections = []
        for i in range(nsections):
            raw = data[sh + 40 * i: sh + 40 * i + 40]
            name = raw[:8].rstrip(b"\0").decode("latin-1")
            vsize, vaddr, rsize, rptr = struct.unpack_from("<IIII", raw, 8)
            chars = struct.unpack_from("<I", raw, 36)[0]
            self.sections.append(Section(name, vsize, vaddr, rsize, rptr, chars))

    # -- lookups ---------------------------------------------------------

    def section(self, name: str) -> Section | None:
        for sec in self.sections:
            if sec.name == name:
                return sec
        return None

    def section_at(self, rva: int) -> Section | None:
        for sec in self.sections:
            if sec.contains(rva):
                return sec
        return None

    def directory(self, index: int) -> tuple[int, int]:
        if index < len(self.directories):
            return self.directories[index]
        return (0, 0)

    def read_rva(self, rva: int, size: int) -> bytes:
        sec = self.section_at(rva)
        if sec is None:
            return b""
        off = rva - sec.virtual_address
        if off >= sec.raw_size:  # mapped but not backed by file data
            return b""
        start = sec.raw_pointer + off
        return self.data[start:start + min(size, sec.raw_size - off)]


def read_pe(path: str | Path) -> PEImage:
    path = Path(path)
    return PEImage(path, path.read_bytes())


# ------------------------------------------------------- instruction check

def _instruction_starts(code: bytes):
    """Yield instruction offsets for the handful of encodings clang emits in
    the exehead prologue, stopping at the first opcode this does not model.

    Deliberately tiny: it exists only to find the boundary of the first
    instruction with a memory operand, which is where a stray address-size
    prefix shows up. Anything it cannot decode ends the walk, so it never
    guesses (and never reports a byte that is really part of an operand).
    """
    i = 0
    while i < len(code):
        yield i
        op = code[i]
        rest = len(code) - i
        if 0x50 <= op <= 0x5F:  # push/pop reg32
            i += 1
        elif op in (0x88, 0x89, 0x8A, 0x8B, 0x31, 0x29, 0x01, 0x09, 0x21, 0x85) \
                and rest >= 2 and code[i + 1] >> 6 == 3:  # op reg, reg
            i += 2
        elif op in (0x81, 0xC7) and rest >= 6 and code[i + 1] >> 6 == 3:  # op reg, imm32
            i += 6
        elif op == 0x83 and rest >= 3 and code[i + 1] >> 6 == 3:  # op reg, imm8
            i += 3
        elif op == 0x68:  # push imm32
            i += 5
        elif op == 0x6A:  # push imm8
            i += 2
        elif op == 0x90:  # nop
            i += 1
        else:
            return


def address_size_prefix_at_entry(pe: PEImage, window: int = 64) -> int | None:
    """Offset of a 16-bit address-size override (0x67) at the entry point.

    Real 32-bit compiler output never starts an instruction with 0x67: the
    prefix means "use 16-bit addressing", so `ff 15 <abs32>` (call through the
    import table) decodes as `call dword ptr [di]`. That is precisely what
    `clang -target x86_64-windows-gnu -m32` produces, and precisely the
    `c0000005` the installer dies with.
    """
    code = pe.read_rva(pe.entry_point, window)
    for off in _instruction_starts(code):
        if code[off] == 0x67:
            return off
    return None


# -------------------------------------------------------------- invariants

def check_relocations(pe: PEImage) -> list[str]:
    """makensis can only post-process an image without base relocations."""
    problems = []
    reloc = pe.section(".reloc")
    reloc_dir_rva, reloc_dir_size = pe.directory(DIR_BASERELOC)
    stripped = bool(pe.characteristics & IMAGE_FILE_RELOCS_STRIPPED)
    if reloc is not None or reloc_dir_size or not stripped:
        where = reloc.name if reloc is not None else f"directory rva 0x{reloc_dir_rva:x}"
        problems.append(
            f"image carries base relocations ({where}); makensis slides the "
            "sections after .ndata without repairing the relocation directory, "
            "so Windows applies a dangling table after ASLR and the process "
            "dies at its first absolute address. Link with -fixed "
            "(NSIS' own build uses -Wl,--disable-reloc-section)")
    return problems


def check_common(pe: PEImage) -> list[str]:
    problems = []
    if pe.machine != IMAGE_FILE_MACHINE_I386:
        problems.append(f"machine is 0x{pe.machine:04x}, expected 0x014c (i386)")
    if pe.subsystem != SUBSYSTEM_WINDOWS_GUI:
        problems.append(f"subsystem is {pe.subsystem}, expected 2 (Windows GUI)")
    ndata = pe.section(NDATA_SECTION)
    if ndata is None:
        problems.append(f"no {NDATA_SECTION} section: makensis stores the script's "
                        "variables there and refuses the stub without it")
    elif not ndata.characteristics & IMAGE_SCN_MEM_WRITE:
        problems.append(f"{NDATA_SECTION} is not writable")
    entry_section = pe.section_at(pe.entry_point)
    if entry_section is None:
        problems.append(f"entry point 0x{pe.entry_point:x} is outside every section")
    elif not entry_section.characteristics & IMAGE_SCN_MEM_EXECUTE:
        problems.append(f"entry point 0x{pe.entry_point:x} is in non-executable "
                        f"section {entry_section.name}")
    bad = address_size_prefix_at_entry(pe)
    if bad is not None:
        problems.append(
            f"16-bit address-size prefix (0x67) at entry+0x{bad:x} "
            f"(module offset 0x{pe.entry_point + bad:x}): the code was compiled "
            "for x86_64 and down-switched with -m32, so every memory operand is "
            "mis-encoded. Build the stubs with -target x86-windows-gnu")
    problems += check_relocations(pe)
    return problems


def check_stub(pe: PEImage) -> list[str]:
    """An exehead stub, straight out of the linker."""
    problems = check_common(pe)
    if pe.file_alignment != 512:
        problems.append(f"file alignment is {pe.file_alignment}, expected 512")
    return problems


def check_installer(pe: PEImage) -> list[str]:
    """A finished installer, after makensis rewrote the stub's headers."""
    problems = check_common(pe)

    # makensis expands .ndata to MaxUserVars * NSIS_MAX_STRLEN (* 2 when the
    # script is unicode). Anything near the stub's build-time size means the
    # variable block never got reserved.
    ndata = pe.section(NDATA_SECTION)
    if ndata is not None and ndata.virtual_size < 0x1000:
        problems.append(f"{NDATA_SECTION} is only 0x{ndata.virtual_size:x} bytes; "
                        "makensis did not reserve the script's variables")

    # Every directory must still point at the section that holds it: that is
    # the exact check the resource/relocation shuffle can silently break.
    for index, (rva, size) in enumerate(pe.directories):
        if not size or index in (DIR_BASERELOC,):
            continue
        if pe.section_at(rva) is None:
            name = DIR_NAMES.get(index, f"directory {index}")
            problems.append(f"{name} directory points at rva 0x{rva:x}, "
                            "which is outside every section")
    rsrc_rva, rsrc_size = pe.directory(DIR_RESOURCE)
    rsrc = pe.section(".rsrc")
    if rsrc_size and rsrc is not None and rsrc.virtual_address != rsrc_rva:
        problems.append(f"resource directory (rva 0x{rsrc_rva:x}) does not match "
                        f"the .rsrc section (rva 0x{rsrc.virtual_address:x})")

    end = max(s.virtual_address + s.mapped_size for s in pe.sections)
    if pe.size_of_image < end:
        problems.append(f"SizeOfImage 0x{pe.size_of_image:x} is smaller than the "
                        f"last mapped byte 0x{end:x}")
    return problems


def describe(pe: PEImage) -> str:
    bits = [f"{pe.path.name}: PE32 machine 0x{pe.machine:04x}",
            f"entry 0x{pe.entry_point:x}",
            f"{len(pe.sections)} sections",
            "relocs " + ("stripped" if pe.characteristics & IMAGE_FILE_RELOCS_STRIPPED
                         else "PRESENT")]
    ndata = pe.section(NDATA_SECTION)
    if ndata is not None:
        bits.append(f".ndata 0x{ndata.virtual_size:x}")
    return ", ".join(bits)


if __name__ == "__main__":
    import sys

    failed = 0
    for arg in sys.argv[1:]:
        image = read_pe(arg)
        print(describe(image))
        for section in image.sections:
            print(f"  {section.name:<10} rva 0x{section.virtual_address:06x} "
                  f"vsize 0x{section.virtual_size:06x} raw 0x{section.raw_size:06x} "
                  f"flags 0x{section.characteristics:08x}")
        for problem in check_installer(image):
            failed = 1
            print(f"  PROBLEM: {problem}")
    raise SystemExit(failed)
