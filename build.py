#!/usr/bin/env python3
"""TinyTorrent build: one command, runs on Linux, produces a Windows installer.

    python3 build.py                  # full build -> dist/TinyTorrent-Setup-<ver>.exe
    python3 build.py --skip-installer # stop after staging the app directory
    python3 build.py --clean          # wipe build output first
    python3 build.py --only engine    # iterate on one piece

Pieces, and where they come from:

  engine    Rust crate `engine/` -> tinytorrent_engine.dll (x86_64-pc-windows-gnu)
  launcher  Rust bin `engine/src/bin/launcher.rs` -> tinytorrent.exe
  runtime   Windows CPython + Tcl/Tk, pinned and trimmed (scripts/provision.py)
  gui       gui/tinytorrent/*.py, plus the standard-library zip the runtime uses
  installer NSIS, compiled here with a host makensis (scripts/build_nsis.py)

Nothing here needs Windows, MinGW or Wine: Zig provides the mingw-w64 target,
and makensis is built for the build host. Everything downloads once into
.tt-cache/, so later builds work offline.
"""

from __future__ import annotations

import argparse
import os
import platform
import re
import shutil
import subprocess
import sys
import time
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
CACHE = ROOT / ".tt-cache"
TOOLCHAIN = CACHE / "toolchain"
BUILD = ROOT / "build"
STAGE = BUILD / "app"
DIST = ROOT / "dist"
VERSION_FILE = ROOT / "engine" / "Cargo.toml"
WIN_TARGET = "x86_64-pc-windows-gnu"
ZIG_TARGET = "x86_64-windows-gnu"


def log(msg: str) -> None:
    print(f"\033[36m[build]\033[0m {msg}", flush=True)


def step(msg: str) -> None:
    print(f"\n\033[1;35m==> {msg}\033[0m", flush=True)


def fail(msg: str) -> None:
    print(f"\033[31m[error]\033[0m {msg}", flush=True)
    raise SystemExit(1)


def run(cmd: list, env: dict | None = None, cwd: Path | None = None, quiet: bool = False) -> None:
    if not quiet:
        log(" ".join(str(c) for c in cmd))
    proc = subprocess.run(
        [str(c) for c in cmd],
        cwd=str(cwd) if cwd else None,
        env=env,
        stdout=subprocess.DEVNULL if quiet else None,
    )
    if proc.returncode != 0:
        fail(f"command failed ({proc.returncode}): {' '.join(str(c) for c in cmd)}")


def du(path: Path) -> str:
    total = files = 0
    for item in path.rglob("*"):
        if item.is_file():
            total += item.stat().st_size
            files += 1
    return f"{total / (1024 * 1024):.1f} MiB in {files} files"


# --------------------------------------------------------------------- version


def project_version() -> str:
    text = VERSION_FILE.read_text()
    m = re.search(r'^version\s*=\s*"([^"]+)"', text, re.M)
    return m.group(1) if m else "0.0.0"


# ------------------------------------------------------------------- toolchain


class Toolchain:
    """Paths and environment for a hermetic cross build."""

    def __init__(self) -> None:
        self.rust = TOOLCHAIN / "rust"
        self.zig = TOOLCHAIN / "zig" / "zig"
        self.python = TOOLCHAIN / "python"
        self.tk = TOOLCHAIN / "tk"
        self.nsis = CACHE / "nsis" / "compiler"
        self.winunwind = CACHE / "winunwind" / "libwinunwind.a"

    def env(self) -> dict:
        env = dict(os.environ)
        env["PATH"] = f"{self.rust / 'bin'}{os.pathsep}{env.get('PATH', '')}"
        env["CARGO_HOME"] = str(CACHE / "cargo-home")
        env["CARGO_TARGET_DIR"] = str(BUILD / "cargo")
        # Zig is the linker: it bundles mingw-w64 headers/libs and lld, so the
        # build machine needs no MinGW, no MSVC and no Windows SDK.
        env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER"] = str(ROOT / "scripts" / "winlink")
        env["ZIG"] = str(self.zig)
        env["TT_CACHE"] = str(CACHE)
        env.pop("PYTHONPATH", None)
        env.pop("RUSTFLAGS", None)
        return env


def missing_prerequisites(tc: Toolchain) -> list[str]:
    checks = {
        "rust toolchain": tc.rust / "bin" / "cargo",
        "rust std for windows": tc.rust / "lib" / "rustlib" / WIN_TARGET,
        "zig": tc.zig,
        "windows python runtime": tc.python / "python.exe",
        "makensis": tc.nsis / "bin" / "makensis",
    }
    return [name for name, path in checks.items() if not Path(path).exists()]


def ensure_prerequisites(tc: Toolchain, allow_download: bool) -> None:
    missing = missing_prerequisites(tc)
    if missing:
        if not allow_download:
            fail("missing prerequisites: " + ", ".join(missing) + " (rerun without --skip-provision)")
        log(f"missing: {', '.join(missing)} - provisioning")
        run([sys.executable, ROOT / "scripts" / "provision.py"])

    # Check NSIS' cached stub revision on every build. Previously an existing
    # makensis binary bypassed build_nsis.py entirely, leaving old, broken
    # stdcall import libraries in place even after the linker fix.
    run([sys.executable, ROOT / "scripts" / "build_nsis.py"])
    still = missing_prerequisites(tc)
    if still:
        fail("prerequisites still missing after setup: " + ", ".join(still))


def build_winunwind(tc: Toolchain, env: dict) -> None:
    """Build the `_Unwind_*` shim archive that Rust's windows-gnu std expects.

    Rust std references libgcc's unwinder; Zig ships mingw-w64 but no libgcc_eh.
    TinyTorrent builds with `panic = "abort"`, so stubs that abort if they are
    ever reached are both correct and tiny.
    """
    src = ROOT / "scripts" / "winunwind.c"
    archive = tc.winunwind
    if archive.exists() and archive.stat().st_mtime >= src.stat().st_mtime:
        return
    archive.parent.mkdir(parents=True, exist_ok=True)
    obj = archive.parent / "winunwind.o"
    run([tc.zig, "cc", "-target", ZIG_TARGET, "-O2", "-c", src, "-o", obj], env=env)
    archive.unlink(missing_ok=True)
    run([tc.zig, "ar", "rcs", archive, obj], env=env)


# ---------------------------------------------------------------------- engine


def cargo_build(tc: Toolchain, args: list[str]) -> Path:
    env = tc.env()
    build_winunwind(tc, env)
    run([tc.rust / "bin" / "cargo", "build", *args], env=env, cwd=ROOT / "engine")
    return BUILD / "cargo" / WIN_TARGET / "release"


def build_engine(tc: Toolchain) -> Path:
    """The engine DLL plus the CLI/harness binary."""
    step("Compiling the Rust engine for Windows")
    out = cargo_build(
        tc,
        ["--release", "--target", WIN_TARGET, "--lib", "--bin", "tt-cli"],
    )
    for name in ("tinytorrent_engine.dll", "tt-cli.exe"):
        path = out / name
        if not path.exists():
            fail(f"{name} missing at {path}")
        log(f"{name}: {path.stat().st_size / 1024:.1f} KiB")
    return out


def build_launcher(tc: Toolchain) -> Path:
    """The GUI entry point: a ~400 KiB static Rust exe, no DLLs of its own."""
    step("Compiling the launcher")
    env = tc.env()
    build_winunwind(tc, env)
    run(
        [tc.rust / "bin" / "cargo", "build", "--profile", "launcher",
         "--target", WIN_TARGET, "--features", "launcher", "--bin", "tinytorrent"],
        env=env,
        cwd=ROOT / "engine",
    )
    out = BUILD / "cargo" / WIN_TARGET / "launcher"
    exe = out / "tinytorrent.exe"
    if not exe.exists():
        fail(f"launcher missing at {exe}")
    log(f"tinytorrent.exe: {exe.stat().st_size / 1024:.1f} KiB")
    return exe


# --------------------------------------------------------------------- runtime

# Directories that only exist for CPython's own test suite, packaging history or
# a full desktop install. A torrent client needs none of them.
JUNK_DIRS = {
    "test", "tests", "idlelib", "ensurepip", "lib2to3", "pydoc_data",
    "turtledemo", "site-packages", "__pycache__", "dist-info", "venv",
    "multiprocessing", "asyncio", "wsgiref", "curses", "dbm", "xmlrpc",
    "_pyrepl", "sqlite3", "tcl8", "demos", "images", "msgs", "tzdata",
}
# The standard library becomes a zip. Skipping CPython's own test suite and the
# abandoned packaging bits keeps it inside ~2 MB while never risking a missing
# import in a corner of the stdlib the GUI touches indirectly (pydoc, traceback,
# inspect and friends all pull surprising things in).
STDLIB_SKIP = {
    "test", "tests", "idlelib", "ensurepip", "lib2to3", "pydoc_data",
    "turtledemo", "site-packages", "unittest", "__pycache__", "distutils",
    "venv", "sqlite3", "xmlrpc", "curses", "dbm", "wsgiref",
}
# Kept as loose files: `site.py` is executed by path before the zip is usable,
# and sitecustomize is the hook that points Tcl/Tk at the bundled scripts.
STDLIB_LOOSE = {
    # `site` and `sitecustomize` are executed by path, before any import.
    "site.py", "sitecustomize.py", "os.py",
    # The encodings package is imported by `_bootstrap_external` while the
    # interpreter is still finding its feet; keep it unpacked.
    "encodings",
}
# CPython extension modules the GUI never reaches. The TLS + sqlite stack alone
# is 12 MiB of the runtime, and the engine speaks plain HTTP to trackers.
DROP_DLLS = {
    "_sqlite3.pyd", "sqlite3.dll",
    # OpenSSL: 9 MiB. hashlib falls back to the content of python313.dll (which
    # carries _sha2/_md5/_sha1), and nothing in the GUI speaks TLS.
    "_ssl.pyd", "libssl-3-x64.dll", "libcrypto-3-x64.dll", "_hashlib.pyd",
    "_decimal.pyd", "_bz2.pyd", "_lzma.pyd", "_wmi.pyd", "_elementtree.pyd",
    "pyexpat.pyd", "_multiprocessing.pyd", "_asyncio.pyd", "winsound.pyd",
}

# Tcl encoding tables worth keeping: the multi-byte and Windows code pages a
# non-English Windows install will ask for, plus the three Tcl needs itself.
TCL_ENCODINGS = (
    "ascii.enc", "cp1250.enc", "cp1251.enc", "cp1252.enc", "cp1253.enc",
    "cp1254.enc", "cp1255.enc", "cp1256.enc", "cp1257.enc", "cp1258.enc",
    "cp437.enc", "cp850.enc", "cp852.enc", "cp866.enc", "cp874.enc",
    "cp932.enc", "cp936.enc", "cp949.enc", "cp950.enc",
    "iso8859-1.enc", "iso8859-2.enc", "iso8859-5.enc", "iso8859-7.enc",
    "iso8859-9.enc", "iso8859-15.enc", "koi8-r.enc", "macRoman.enc",
    "unicode.enc", "utf-8.enc",
)

SITECUSTOMIZE = '''"""TinyTorrent runtime bootstrap (installed by build.py)."""
import os
import sys

_here = os.path.dirname(sys.executable)
_tcl = os.path.join(_here, "tcl")
if os.path.isdir(_tcl):
    os.environ.setdefault("TCL_LIBRARY", os.path.join(_tcl, "tcl8.6"))
    os.environ.setdefault("TK_LIBRARY", os.path.join(_tcl, "tk8.6"))
'''


def _copy_tree(src: Path, dest: Path, skip_names: set[str] = frozenset(),
               skip_suffixes: tuple[str, ...] = ()) -> None:
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    for item in src.rglob("*"):
        rel = item.relative_to(src)
        if any(part in skip_names or part in JUNK_DIRS for part in rel.parts):
            continue
        if item.is_dir():
            continue
        if skip_suffixes and item.suffix.lower() in skip_suffixes:
            continue
        target = dest / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(item, target)


def stage_runtime(tc: Toolchain) -> None:
    """Assemble payload/python: a flat, self-contained Windows interpreter."""
    step("Staging the Python runtime, Tcl/Tk and standard library")
    py = STAGE / "python"
    _copy_tree(tc.python, py, skip_names={"licenses"},
               skip_suffixes=(".pdb", ".lib", ".map", ".n"))
    # Licence texts: CPython itself plus every bundled component. They ship
    # with the runtime, and the payload already dropped the ones for libraries
    # it no longer carries, so copy whatever survives into the payload root.
    lic = py / "licenses"
    lic.mkdir(exist_ok=True)
    shutil.copy2(tc.python / "LICENSE.txt", lic / "PYTHON.txt")
    src_lic = tc.python / "licenses"
    if src_lic.is_dir():
        for item in src_lic.iterdir():
            if item.is_file():
                shutil.copy2(item, lic / item.name)

    # Tcl/Tk: the two DLLs, zlib (tcl86t.dll imports it), _tkinter, the
    # Python package and the script library. provision.py keeps this tree
    # separate; if the Python payload already carries them (a
    # pre-assembled runtime) there is nothing to merge.
    tk = tc.tk
    if (tk / "tcl86t.dll").exists():
        for name in ("tcl86t.dll", "tk86t.dll", "zlib.dll", "_tkinter.pyd"):
            src = tk / name
            if src.exists():
                shutil.copy2(src, py / name)
        for src, dest in ((tk / "tkinter", py / "tkinter"), (tk / "tcl", py / "tcl")):
            if dest.exists():
                shutil.rmtree(dest)
            shutil.copytree(src, dest)
    # Tcl/Tk trim: demos, message catalogues for 30+ languages and the full
    # IANA timezone database are several MiB of a client that shows one window
    # in one language. The encoding tables and ttk themes stay: Tk needs them.
    for sub in ("tcl8.6", "tk8.6"):
        for junk in ("demos", "images", "msgs", "tzdata", "encoding", "encodings"):
            shutil.rmtree(py / "tcl" / sub / junk, ignore_errors=True)
    enc = py / "tcl" / "tcl8.6" / "encoding"
    enc.mkdir(parents=True, exist_ok=True)
    # The encoding tables come from whichever tree carries them: a separately
    # provisioned tk/ directory, or the Python runtime as shipped.
    enc_src = (tk if (tk / "tcl").is_dir() else tc.python) / "tcl" / "tcl8.6" / "encoding"
    for name in TCL_ENCODINGS:
        src = enc_src / name
        if src.exists():
            shutil.copy2(src, enc / name)

    # Drop native modules the GUI cannot reach.
    for dlls in [py / "DLLs"]:
        for item in dlls.iterdir():
            if item.name in DROP_DLLS or item.name.startswith("_test"):
                item.unlink()
    # sitecustomize is imported from disk (not from the zip), so it lives in
    # Lib/ and is excluded from the archive below.
    (py / "Lib" / "sitecustomize.py").write_text(SITECUSTOMIZE, encoding="utf-8")

    # `tkinter` lives next to the interpreter, matching CPython's Windows
    # layout: Lib/ is mostly zipped, and a package outside the zip would not be
    # importable from there.
    if (py / "Lib" / "tkinter").is_dir():
        shutil.rmtree(py / "tkinter", ignore_errors=True)
        shutil.move(str(py / "Lib" / "tkinter"), str(py / "tkinter"))

    # The standard library becomes one zip: ~350 files instead of ~550, one
    # contiguous read at start-up, and far fewer directory entries for the NSIS
    # installer to write.
    lib = py / "Lib"
    _build_stdlib_zip(lib, py / "python313.zip")

    log(f"python runtime staged: {du(py)}")


def _build_stdlib_zip(lib: Path, dest: Path) -> None:
    """Pack the standard library, and leave behind what must stay on disk.

    Two rules make this safe:

    * the zip is written with the *zipimport* search order in mind, which is
      `zip` first and `Lib/` second;
    * anything CPython loads by path rather than by import (`site.py`,
      `os.py`, the `encodings` tables) is left alone, because a zip on
      `sys.path` is only consulted for real imports.

    Everything else is removed from `Lib/` afterwards, so the installer carries
    each module exactly once.
    """
    keep_loose = set(STDLIB_LOOSE)
    written = 0
    with zipfile.ZipFile(dest, "w", zipfile.ZIP_DEFLATED) as zf:
        for item in sorted(lib.rglob("*")):
            if not item.is_file() or item.suffix != ".py":
                continue
            rel = item.relative_to(lib)
            if rel.parts[0] in STDLIB_SKIP or rel.parts[0] in keep_loose:
                continue
            if rel.as_posix() in keep_loose:
                continue
            zf.write(item, rel.as_posix())
            written += 1

    for entry in sorted(lib.iterdir()):
        if entry.name in STDLIB_LOOSE or entry.name in {"site-packages"}:
            continue
        if entry.is_dir():
            shutil.rmtree(entry, ignore_errors=True)
        else:
            entry.unlink(missing_ok=True)
    log(f"stdlib zip: {written} modules, {dest.stat().st_size / 1024:.0f} KiB")


def stage_app(tc: Toolchain, engine_out: Path, launcher: Path) -> None:
    step("Staging the application")
    if STAGE.exists():
        shutil.rmtree(STAGE)
    STAGE.mkdir(parents=True)
    stage_runtime(tc)
    shutil.copy2(engine_out / "tinytorrent_engine.dll", STAGE / "tinytorrent_engine.dll")
    shutil.copy2(launcher, STAGE / "tinytorrent.exe")
    app_dir = STAGE / "app"
    app_dir.mkdir(parents=True, exist_ok=True)
    for item in (ROOT / "gui" / "tinytorrent").glob("*.py"):
        shutil.copy2(item, app_dir / item.name)
    (STAGE / "licenses").mkdir(exist_ok=True)
    shutil.copy2(ROOT / "LICENSE", STAGE / "licenses" / "TINYTORRENT.txt")
    shutil.copy2(ROOT / "gui" / "UNINSTALL.txt", STAGE / "UNINSTALL.txt")
    log(f"payload staged: {du(STAGE)}")


# ------------------------------------------------------------------- installer


def app_icon() -> Path | None:
    """The multi-size .ico for the installer, shortcuts and the EXE.

    Checked in as `gui/tinytorrent.ico` (16/32/48/64/256 px) so no build machine
    needs an image toolchain; `gui/icon.png` is the source it was rendered from.
    """
    ico = ROOT / "gui" / "tinytorrent.ico"
    return ico if ico.exists() else None


def build_installer(tc: Toolchain, version: str) -> Path:
    step("Compiling the NSIS installer (on Linux)")
    DIST.mkdir(parents=True, exist_ok=True)
    out = DIST / f"TinyTorrent-Setup-{version}.exe"
    out.unlink(missing_ok=True)
    env = dict(os.environ)
    env["PATH"] = f"{tc.nsis / 'bin'}{os.pathsep}{env.get('PATH', '')}"
    cmd = [
        tc.nsis / "bin" / "makensis",
        "-V2",
        f"-DAPP_VERSION={version}",
        f"-DSTAGE_DIR={STAGE}",
        f"-DOUTFILE={out}",
    ]
    icon = app_icon()
    if icon:
        cmd.append(f"-DICON_FILE={icon}")
    run([*cmd, ROOT / "installer" / "tinytorrent.nsi"], env=env)
    log(f"installer: {out.name} ({out.stat().st_size / (1024 * 1024):.2f} MiB)")
    # The stub is cross-linked here, and a stub that crashes on launch looks
    # exactly like a working one on Linux. Check the image before shipping it.
    run([sys.executable, ROOT / "tests" / "check_installer.py", out])
    return out


# ------------------------------------------------------------------------ main

ALL_PIECES = ("engine", "launcher", "stage", "installer")


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--clean", action="store_true", help="remove build output first")
    ap.add_argument("--skip-installer", action="store_true", help="stop after staging")
    ap.add_argument("--skip-provision", action="store_true", help="never download anything")
    ap.add_argument("--only", choices=ALL_PIECES, help="run a single step (debugging)")
    args = ap.parse_args(argv)

    started = time.time()
    version = project_version()
    print(f"\033[1mTinyTorrent {version} - cross build for Windows on {platform.system()}\033[0m")

    if args.clean:
        for path in (BUILD, DIST):
            shutil.rmtree(path, ignore_errors=True)
        log("build output removed")
    BUILD.mkdir(parents=True, exist_ok=True)
    DIST.mkdir(parents=True, exist_ok=True)

    tc = Toolchain()
    ensure_prerequisites(tc, allow_download=not args.skip_provision)

    if args.only == "engine":
        build_engine(tc)
        return 0
    if args.only == "launcher":
        build_launcher(tc)
        return 0

    engine_out = build_engine(tc)
    launcher = build_launcher(tc)
    stage_app(tc, engine_out, launcher)
    step("Checking the staged payload")
    run([sys.executable, ROOT / "tests" / "check_payload.py", STAGE])
    if args.only == "stage" or args.skip_installer:
        print(f"\n\033[32mDone in {time.time() - started:.1f}s\033[0m -> {STAGE}")
        return 0

    out = build_installer(tc, version)
    total = out.stat().st_size / (1024 * 1024)
    print(f"\n\033[32mDone in {time.time() - started:.1f}s\033[0m -> {out} ({total:.2f} MiB)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
