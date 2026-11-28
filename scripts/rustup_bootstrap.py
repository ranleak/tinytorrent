#!/usr/bin/env python3
"""Install a Rust toolchain that can cross-compile to `x86_64-pc-windows-gnu`.

Two paths, tried in order:

1. **rustup** (normal machines, CI). Uses `rustup toolchain install` with the
   `x86_64-pc-windows-gnu` target. This is what you want on a real dev box.
2. **Pinned npm components** (restricted networks). Mirrors of the official
   `rust-std` / `rustc` / `cargo` distribution tarballs are published to npm as
   `@rustbin/rustc-<ver>-<host>`, `@rustbin/cargo-...` and
   `@rustbin/rust-std-<ver>-<target>`. We unpack them into a self-contained
   prefix. Same bits as rustup would install, minus the installer.

The result is a directory with the usual layout:

    <dest>/bin/rustc, <dest>/bin/cargo
    <dest>/lib/rustlib/{x86_64-unknown-linux-gnu,x86_64-pc-windows-gnu}

so it can be used with a plain `PATH`/`RUSTFLAGS` environment; no rustup needed.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
import tarfile
import urllib.parse
import urllib.request
from pathlib import Path

RUST_VERSION = "1.88.0"
TARGET = "x86_64-pc-windows-gnu"
HOST = "x86_64-unknown-linux-gnu"
USER_AGENT = "TinyTorrent-build/1.0"


def log(msg: str) -> None:
    print(f"[rust] {msg}", flush=True)


def have(cmd: str) -> bool:
    return shutil.which(cmd) is not None


def try_rustup(dest: Path) -> bool:
    if not have("rustup"):
        log("rustup not found")
        return False
    log(f"using rustup (toolchain {RUST_VERSION}, target {TARGET})")
    try:
        subprocess.run(
            ["rustup", "toolchain", "install", RUST_VERSION, "--profile", "minimal", "--no-self-update"],
            check=True,
        )
        subprocess.run(
            [
                "rustup",
                "target",
                "add",
                "--toolchain",
                RUST_VERSION,
                TARGET,
            ],
            check=True,
        )
        sysroot = subprocess.run(
            ["rustup", "run", RUST_VERSION, "rustc", "--print", "sysroot"],
            check=True,
            capture_output=True,
            text=True,
        ).stdout.strip()
    except subprocess.CalledProcessError as exc:
        log(f"rustup failed ({exc}); falling back to pinned components")
        return False
    sysroot_path = Path(sysroot)
    if dest.exists():
        shutil.rmtree(dest)
    dest.parent.mkdir(parents=True, exist_ok=True)
    # Copy, do not symlink, so the toolchain can be cached and moved freely.
    shutil.copytree(sysroot_path, dest, symlinks=False)
    log(f"toolchain installed at {dest}")
    return True


def npm_meta(package: str, version: str) -> dict:
    quoted = urllib.parse.quote(package, safe="")
    url = f"https://registry.npmjs.org/{quoted}/{version}"
    req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=60) as resp:
        return json.load(resp)


def npm_fetch(package: str, version: str, dest_dir: Path) -> Path:
    meta = npm_meta(package, version)
    tarball = meta["dist"]["tarball"]
    name = Path(urllib.parse.urlparse(tarball).path).name
    out = dest_dir / name
    if out.exists():
        return out
    dest_dir.mkdir(parents=True, exist_ok=True)
    log(f"fetching {package}@{version}")
    req = urllib.request.Request(tarball, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=600) as resp, open(out, "wb") as fh:
        shutil.copyfileobj(resp, fh, 1 << 20)
    return out


def extract_component(tgz: Path, workdir: Path) -> Path:
    stage = workdir / (tgz.stem.replace(".tar", ""))
    if stage.exists():
        shutil.rmtree(stage)
    stage.mkdir(parents=True)
    with tarfile.open(tgz) as tf:
        for member in tf.getmembers():
            target = (stage / member.name).resolve()
            if not str(target).startswith(str(stage.resolve())):
                raise SystemExit(f"unsafe path in {tgz.name}: {member.name}")
        tf.extractall(stage)
    return stage / "package"


def npm_bootstrap(dest: Path) -> bool:
    try:
        work = dest.parent / "_rust-work"
        work.mkdir(parents=True, exist_ok=True)
        dl = dest.parent / "_rust-downloads"

        rustc_tgz = npm_fetch(f"@rustbin/rustc-{RUST_VERSION}-{HOST}", RUST_VERSION, dl)
        cargo_tgz = npm_fetch(f"@rustbin/cargo-{RUST_VERSION}-{HOST}", "0.89.0", dl)
        have_dl = False
        if (dl / "cargo-ok").exists():
            have_dl = True
        std_host = npm_fetch(f"@rustbin/rust-std-{RUST_VERSION}-{HOST}", RUST_VERSION, dl)
        std_win = npm_fetch(f"@rustbin/rust-std-{RUST_VERSION}-{TARGET}", RUST_VERSION, dl)
        del have_dl

        if dest.exists():
            shutil.rmtree(dest)
        dest.mkdir(parents=True, exist_ok=True)

        rustc_root = extract_component(rustc_tgz, work)
        shutil.copytree(rustc_root / "rustc" / "bin", dest / "bin", dirs_exist_ok=True)
        for item in (rustc_root / "rustc" / "lib").iterdir():
            if item.is_dir():
                shutil.copytree(item, dest / "lib" / item.name, dirs_exist_ok=True)
            else:
                (dest / "lib").mkdir(parents=True, exist_ok=True)
                shutil.copy2(item, dest / "lib" / item.name)

        cargo_root = extract_component(cargo_tgz, work)
        shutil.copytree(cargo_root / "cargo" / "bin", dest / "bin", dirs_exist_ok=True)

        for tgz, target in ((std_host, HOST), (std_win, TARGET)):
            root = extract_component(tgz, work)
            src = root / f"rust-std-{target}" / "lib" / "rustlib" / target
            if not src.exists():
                # Some mirrors flatten the layout.
                src = next(root.rglob(f"rustlib/{target}"))
            shutil.copytree(src, dest / "lib" / "rustlib" / target, dirs_exist_ok=True)

        for exe in (dest / "bin").iterdir():
            exe.chmod(0o755)
        log(f"toolchain assembled at {dest}")
        return True
    except Exception as exc:  # pragma: no cover - network dependent
        log(f"npm bootstrap failed: {exc}")
        return False


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--dest", required=True, help="prefix to install the toolchain into")
    ap.add_argument("--force-npm", action="store_true", help="skip rustup even if present")
    args = ap.parse_args(argv)
    dest = Path(args.dest).expanduser().resolve()

    if not args.force_npm and try_rustup(dest):
        return 0
    if npm_bootstrap(dest):
        return 0
    log("ERROR: could not install a Rust toolchain.")
    log("Install rustup (https://rustup.rs) and re-run, or allow access to registry.npmjs.org.")
    return 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
