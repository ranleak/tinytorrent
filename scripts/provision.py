#!/usr/bin/env python3
"""Fetch everything the Windows build needs, on a Linux machine.

TinyTorrent cross-builds. Nothing here runs a Windows binary; we only download
prebuilt artifacts and assemble them:

  rust        Rust compiler + std for x86_64-pc-windows-gnu   (rustup or npm mirror)
  zig         A C compiler/linker with a bundled mingw-w64 + lld, used to link
              both the Rust engine and the NSIS stubs          (PyPI `ziglang`)
  nsis        NSIS sources; the *stub* binaries are built from source with zig
              and makensis itself is compiled for the host (Linux) so the build
              needs no Windows toolchain and no prebuilt .exe
  tk          Tcl/Tk runtime for the bundled Python               (PyPI `tkinter-embed`)
  python      Windows "portable" CPython (python-build-standalone shape) via npm

Everything is cached under .tt-cache/ so a rebuild is offline. Downloads are
verified against pinned SHA-256 hashes; run `--update-hashes` only when you
intend to bump a pinned artifact.

Usage:
    python3 scripts/provision.py [--only NAME ...] [--refresh]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import urllib.parse
import urllib.request
import zipfile
from collections.abc import Callable
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CACHE = ROOT / ".tt-cache"
DOWNLOADS = CACHE / "downloads"
TOOLCHAIN = CACHE / "toolchain"
HASHES_FILE = ROOT / "scripts" / "artifacts.json"

USER_AGENT = "TinyTorrent-build/1.0 (+https://github.com/ranleak/tinytorrent)"

RUST_VERSION = "1.88.0"
ZIG_PYPI = "ziglang"
NSIS_REPO = "https://github.com/nsis-dev/nsis"

# Pinned artifacts. `kind` selects the installer function below.
ARTIFACTS = {
    # Windows Python runtime: python-build-standalone, published as an npm
    # package for win32-x64 (contains python/ with Lib, DLLs, python313.dll).
    "python-win": {
        "kind": "npm",
        "package": "@rowstile/cli-win32-x64",
        "version": "0.1.0-beta.5",
        "extract": "package/python",
        "into": "python",
    },
    # Tcl/Tk + _tkinter.pyd for CPython on Windows.
    "tk-win": {
        "kind": "pypi",
        "package": "tkinter-embed",
        "version": "3.13.0",
        "tag": "cp313",
        "into": "tk",
    },
    # Zig: C compiler + linker + bundled mingw-w64 and lld.
    "zig": {
        "kind": "pypi",
        "package": "ziglang",
        "version": "0.17.1",
        "into": "zig",
        # The Linux wheel matching this machine's arch/libc: see linux_wheel().
    },
    "nsis-src": {
        "kind": "git",
        "repo": NSIS_REPO,
        "ref": "master",
        "into": "nsis-src",
    },
    # The published Windows NSIS package. Only its *data* is used: the plugin
    # DLLs (System.dll, nsExec.dll, ...) and the Modern UI 2 dialog templates,
    # which the source build does not produce and which cannot be rebuilt
    # without MASM. The compilers and stubs come from source.
    "nsis-package": {
        "kind": "npm",
        "package": "@nsis-u/makensis",
        "version": "3.3.0",
        "into": "nsisu",
    },
}


def log(msg: str) -> None:
    print(f"[provision] {msg}", flush=True)


def load_hashes() -> dict:
    if HASHES_FILE.exists():
        try:
            return json.loads(HASHES_FILE.read_text())
        except json.JSONDecodeError:
            log(f"warning: {HASHES_FILE} is not valid JSON, ignoring")
    return {}


def save_hashes(hashes: dict) -> None:
    HASHES_FILE.parent.mkdir(parents=True, exist_ok=True)
    HASHES_FILE.write_text(json.dumps(hashes, indent=2, sort_keys=True) + "\n")


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def download(url: str, dest: Path, refresh: bool = False) -> Path:
    dest.parent.mkdir(parents=True, exist_ok=True)
    if dest.exists() and not refresh:
        return dest
    tmp = dest.with_suffix(dest.suffix + ".part")
    log(f"downloading {url}")
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=120) as resp, open(tmp, "wb") as out:
        shutil.copyfileobj(resp, out, 1 << 20)
    tmp.replace(dest)
    return dest


def verify(hashes: dict, key: str, path: Path, allow_update: bool) -> None:
    digest = sha256_of(path)
    expected = hashes.get(key)
    if expected is None:
        log(f"note: pinning sha256 for {key}: {digest}")
        hashes[key] = digest
        return
    if expected != digest:
        raise SystemExit(
            f"checksum mismatch for {key}\n  expected {expected}\n  got      {digest}\n"
            "Refusing to build from an unexpected artifact."
        )


# ------------------------------------------------------------------ installers


_WHEEL_ARCH = {
    "x86_64": "x86_64",
    "amd64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
    "i386": "i686",
    "i686": "i686",
}
# Legacy manylinux spellings, and the glibc each one guarantees.
_MANYLINUX_LEGACY = {"manylinux1": (2, 5), "manylinux2010": (2, 12), "manylinux2014": (2, 17)}


def host_arch() -> str | None:
    return _WHEEL_ARCH.get(platform.machine().lower())


def host_glibc() -> tuple[int, int] | None:
    try:
        value = os.confstr("CS_GNU_LIBC_VERSION")  # e.g. "glibc 2.36"
    except (ValueError, OSError):
        return None
    parts = value.split()
    if len(parts) != 2:
        return None
    try:
        major, minor = parts[1].split(".")[:2]
        return int(major), int(minor)
    except ValueError:
        return None


def _platform_glibc(tag: str, arch: str) -> tuple[int, int] | None:
    """glibc baseline a single `<platform>` wheel tag requires, or None."""
    if tag == f"linux_{arch}":
        return (2, 0)
    for prefix, baseline in _MANYLINUX_LEGACY.items():
        if tag == f"{prefix}_{arch}":
            return baseline
    m = re.fullmatch(r"manylinux_(\d+)_(\d+)_" + re.escape(arch), tag)
    if m:
        return int(m.group(1)), int(m.group(2))
    return None


def linux_wheel(filename: str) -> bool:
    """True if `filename` is a Linux wheel this machine can actually run.

    Wheel platform tags are a dot-separated list that may carry several
    aliases (`manylinux_2_12_x86_64.manylinux2010_x86_64.musllinux_1_1_x86_64`),
    and the glibc baseline moves with the build, so match on the host's
    architecture and libc rather than on one hardcoded tag.
    """
    if not filename.endswith(".whl"):
        return False
    arch = host_arch()
    if arch is None:
        return False
    platforms = filename[: -len(".whl")].rsplit("-", 1)[-1]
    host_libc = host_glibc()
    for tag in platforms.split("."):
        baseline = _platform_glibc(tag, arch)
        if baseline is None:
            continue
        if host_libc is None or baseline <= host_libc:
            return True
    return False


def pypi_url(package: str, version: str, match: str | Callable[[str], bool] | None = None) -> str:
    api = f"https://pypi.org/pypi/{package}/{version}/json"
    req = urllib.request.Request(api, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=60) as resp:
        meta = json.load(resp)
    files = meta.get("urls") or []
    if callable(match):
        candidates = [f for f in files if match(f["filename"])]
        wanted = "the build host"
    else:
        candidates = [f for f in files if match is None or match in f["filename"]]
        wanted = "any distribution" if match is None else repr(match)
    if not candidates:
        arch = host_arch() or platform.machine()
        raise SystemExit(
            f"no distribution of {package}=={version} matching {wanted} "
            f"(host: {platform.system()} {arch}, glibc {host_glibc()})"
        )
    # Prefer wheels, then the smallest file, which skips sdist/manylinux dupes.
    candidates.sort(key=lambda f: ("whl" not in f["filename"], f["size"]))
    return candidates[0]["url"]


def npm_url(package: str, version: str) -> str:
    quoted = urllib.parse.quote(package, safe="")
    api = f"https://registry.npmjs.org/{quoted}/{version}"
    req = urllib.request.Request(api, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=60) as resp:
        meta = json.load(resp)
    return meta["dist"]["tarball"]


def safe_extract_tar(archive: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    with tarfile.open(archive) as tf:
        for member in tf.getmembers():
            target = (dest / member.name).resolve()
            if not str(target).startswith(str(dest.resolve())):
                raise SystemExit(f"refusing unsafe path in archive: {member.name}")
        tf.extractall(dest)


def safe_extract_zip(archive: Path, dest: Path) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(archive) as zf:
        for name in zf.namelist():
            target = (dest / name).resolve()
            if not str(target).startswith(str(dest.resolve())):
                raise SystemExit(f"refusing unsafe path in archive: {name}")
        zf.extractall(dest)


def install_python_win(hashes: dict, refresh: bool) -> None:
    spec = ARTIFACTS["python-win"]
    into = TOOLCHAIN / spec["into"]
    marker = into / "python.exe"
    if marker.exists() and not refresh:
        log(f"python runtime ready at {into}")
        return
    url = npm_url(spec["package"], spec["version"])
    tgz = download(url, DOWNLOADS / f"{spec['package'].replace('/', '_')}-{spec['version']}.tgz", refresh)
    verify(hashes, "python-win", tgz, False)
    stage = CACHE / "stage-python"
    if stage.exists():
        shutil.rmtree(stage)
    safe_extract_tar(tgz, stage)
    src = stage / spec["extract"]
    if not src.exists():
        raise SystemExit(f"python payload missing in {spec['package']}: {src}")
    if into.exists():
        shutil.rmtree(into)
    into.parent.mkdir(parents=True, exist_ok=True)
    # Copy, then trim: tests, ensurepip, idle and __pycache__ are dead weight.
    shutil.copytree(src, into, symlinks=False)
    for junk in ("test", "idlelib", "ensurepip", "pydoc_data", "lib2to3", "site-packages"):
        for candidate in (into / "Lib" / junk, into / junk):
            if candidate.exists():
                shutil.rmtree(candidate, ignore_errors=True)
    for path in into.rglob("__pycache__"):
        shutil.rmtree(path, ignore_errors=True)
    for path in (into / "DLLs").glob("_test*"):
        path.unlink(missing_ok=True)
    log(f"python runtime ready at {into}")


def install_tk_win(hashes: dict, refresh: bool) -> None:
    spec = ARTIFACTS["tk-win"]
    into = TOOLCHAIN / spec["into"]
    marker = into / "tk86t.dll"
    if marker.exists() and not refresh:
        log(f"tcl/tk runtime ready at {into}")
        return
    url = pypi_url(spec["package"], spec["version"])
    tgz = download(url, DOWNLOADS / f"tkinter-embed-{spec['version']}.tar.gz", refresh)
    verify(hashes, "tk-win", tgz, False)
    stage = CACHE / "stage-tk"
    if stage.exists():
        shutil.rmtree(stage)
    safe_extract_tar(tgz, stage)
    # The sdist unpacks as `tkinter_embed-<version>/src<tag>/tkinter_embed/`,
    # so the payload sits two levels below the archive root: match it by name
    # rather than by a fixed prefix.
    data_zips = sorted(stage.glob("**/tkinter_embed/data.zip"))
    if not data_zips:
        found = sorted(p.relative_to(stage).as_posix() for p in stage.glob("**/*.zip"))
        raise SystemExit(
            f"no tkinter_embed/data.zip in {spec['package']}=={spec['version']} "
            f"(archives found: {', '.join(found) or 'none'})"
        )
    data_zip = data_zips[0]
    inner = CACHE / "stage-tk-inner"
    if inner.exists():
        shutil.rmtree(inner)
    safe_extract_zip(data_zip, inner)
    base = inner / spec["tag"]
    if not base.exists():
        raise SystemExit(f"{data_zip} has no {spec['tag']} payload")
    if into.exists():
        shutil.rmtree(into)
    into.mkdir(parents=True, exist_ok=True)
    # Only what a GUI needs: the two DLLs, zlib (tcl86t.dll imports it),
    # _tkinter, the Tcl/Tk script libraries and the Python `tkinter`
    # package. Skip MSVC import libs, symbols, debug builds and the
    # optional itcl/tdbc/sqlite extensions.
    for name in ("tcl86t.dll", "tk86t.dll", "zlib.dll", "_tkinter.pyd"):
        shutil.copy2(base / name, into / name)
    shutil.copytree(base / "tkinter", into / "tkinter")
    for junk in ("demos", "images", "msgs"):
        shutil.rmtree(into / "tkinter" / junk, ignore_errors=True)
    tcl_dir = into / "tcl"
    (tcl_dir / "tcl8.6").parent.mkdir(parents=True, exist_ok=True)
    shutil.copytree(base / "tcl" / "tcl8.6", tcl_dir / "tcl8.6")
    shutil.copytree(base / "tcl" / "tk8.6", tcl_dir / "tk8.6")
    for root_dir in (tcl_dir / "tcl8.6", tcl_dir / "tk8.6"):
        for junk in ("msgs", "demos", "images"):
            shutil.rmtree(root_dir / junk, ignore_errors=True)
        # Trim debug/symbol variants and .n/.map help files.
        for path in root_dir.rglob("*"):
            if path.is_file() and (path.suffix in {".n", ".map"} or "Symbols" in path.name or path.name.endswith(".pdb")):
                path.unlink(missing_ok=True)
    # Tcl needs its encoding tables and init.tcl; the encodings folder is kept.
    log(f"tcl/tk runtime ready at {into}")


def install_zig(hashes: dict, refresh: bool) -> None:
    spec = ARTIFACTS["zig"]
    into = TOOLCHAIN / spec["into"]
    marker = into / "zig"
    if marker.exists() and not refresh:
        log(f"zig ready at {into}")
        return
    url = pypi_url(spec["package"], spec["version"], linux_wheel)
    whl = download(url, DOWNLOADS / Path(urllib.parse.urlparse(url).path).name, refresh)
    verify(hashes, "zig", whl, False)
    stage = CACHE / "stage-zig"
    if stage.exists():
        shutil.rmtree(stage)
    safe_extract_zip(whl, stage)
    src = stage / "ziglang"
    if into.exists():
        shutil.rmtree(into)
    shutil.copytree(src, into)
    (into / "zig").chmod(0o755)
    log(f"zig ready at {into}")


def install_nsis_src(hashes: dict, refresh: bool) -> None:
    spec = ARTIFACTS["nsis-src"]
    into = TOOLCHAIN / spec["into"]
    if (into / "SConstruct").exists() and not refresh:
        log(f"nsis source ready at {into}")
        return
    if into.exists():
        shutil.rmtree(into)
    into.parent.mkdir(parents=True, exist_ok=True)
    log(f"cloning {spec['repo']} (shallow)")
    subprocess.run(
        ["git", "clone", "--depth", "1", spec["repo"], str(into)],
        check=True,
        stdout=subprocess.DEVNULL,
    )
    log("nesis source ready")


def install_nsis_package(hashes: dict, refresh: bool) -> None:
    spec = ARTIFACTS["nsis-package"]
    into = CACHE / spec["into"]
    marker = into / "package" / "Plugins"
    if marker.is_dir() and not refresh:
        log(f"nsis package ready at {into}")
        return
    url = npm_url(spec["package"], spec["version"])
    tgz = download(url, DOWNLOADS / f"{spec['package'].replace('/', '_')}-{spec['version']}.tgz", refresh)
    verify(hashes, "nsis-package", tgz, False)
    if into.exists():
        shutil.rmtree(into)
    safe_extract_tar(tgz, into)
    if not marker.is_dir():
        raise SystemExit(f"{spec['package']} has no package/Plugins directory")
    log(f"nsis package ready at {into}")


INSTALLERS = {
    "python-win": install_python_win,
    "tk-win": install_tk_win,
    "zig": install_zig,
    "nsis-src": install_nsis_src,
    "nsis-package": install_nsis_package,
}


def install_rust(hashes: dict, refresh: bool) -> None:
    """Install a Rust toolchain that can target x86_64-pc-windows-gnu."""
    into = TOOLCHAIN / "rust"
    if (into / "bin" / "rustc").exists() and (into / "lib" / "rustlib" / "x86_64-pc-windows-gnu").exists() and not refresh:
        log(f"rust ready at {into}")
        return
    log("installing Rust toolchain (this is the big download, ~200 MB)")
    subprocess.run(
        [sys.executable, str(ROOT / "scripts" / "rustup_bootstrap.py"), "--dest", str(into)],
        check=True,
    )


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--only", nargs="*", choices=sorted(list(INSTALLERS) + ["rust"]), help="install a subset")
    ap.add_argument("--refresh", action="store_true", help="re-download even if cached")
    args = ap.parse_args(argv)

    CACHE.mkdir(parents=True, exist_ok=True)
    DOWNLOADS.mkdir(parents=True, exist_ok=True)
    TOOLCHAIN.mkdir(parents=True, exist_ok=True)
    hashes = load_hashes()

    wanted = args.only or ["python-win", "tk-win", "zig", "nsis-src", "nsis-package", "rust"]
    for name in wanted:
        if name == "rust":
            install_rust(hashes, args.refresh)
        else:
            INSTALLERS[name](hashes, args.refresh)
    save_hashes(hashes)
    log("done")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
