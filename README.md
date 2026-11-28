# tinytorrent

A super small, super fast torrent client for Windows.

TinyTorrent is a BitTorrent client in two halves: a **Rust download engine**
(rarest-first piece picker, pipelined block requests, multi-peer) and a
**Python/tkinter interface**. The installer bundles a private CPython + Tcl/Tk,
so a user needs nothing installed, and it is **built on Linux** — no Windows
machine, no Visual Studio, no Wine.

```
dist/TinyTorrent-Setup-1.0.0.exe    6.4 MiB   (installs ~17 MiB)
```

## Building

```sh
python3 build.py                    # -> dist/TinyTorrent-Setup-<version>.exe
python3 build.py --skip-installer   # stop after staging, for a quick look
python3 build.py --only engine      # iterate on one piece
```

The first run provisions its toolchain into `.tt-cache/` (a few hundred MB,
downloaded once): a Rust toolchain with the `x86_64-pc-windows-gnu` target, Zig
(which supplies mingw-w64, `lld` and `rc`), a Windows CPython, Tcl/Tk, and NSIS
sources. Everything after that is offline and takes ~20 s.

Requirements on the build machine: Python 3.9+, `git`, a host C compiler and
`make` (used once, to build the zlib that `makensis` links against).

## What the build does

```
engine/          Rust: torrent parsing, tracker, peer wire protocol, storage
                 -> tinytorrent_engine.dll (x86_64-pc-windows-gnu, 1.3 MiB)
                 -> tt-cli.exe (Linux/macOS dev harness + seeder)
gui/tinytorrent/ Python GUI, JSON-over-C-ABI to the engine
installer/       NSIS script (unicode, solid LZMA, per-user install)
scripts/         provisioning, the NSIS compiler/stub cross-build, linker shim
tests/           payload + GUI checks that run on the build machine
```

1. **Engine and launcher** are compiled with Cargo for
   `x86_64-pc-windows-gnu`, linked by Zig through `scripts/winlink` (Zig's lld
   plus a small `_Unwind_*` shim, because mingw-w64 ships no `libgcc_eh`).
2. **The Python runtime** is assembled flat next to `python.exe`: a trimmed
   CPython, the Tcl/Tk DLLs, `tkinter`, Tcl script libraries, and the standard
   library packed into a single `python313.zip`. Modules and DLLs a one-window
   torrent client cannot reach (sqlite, OpenSSL, the decimal/XML/email stack,
   Tcl's timezone database and message catalogues) are dropped.
3. **NSIS itself is built from source**: `makensis` for the host, and all
   twelve installer stubs (`lzma`, `bzip2`, `zlib` × solid × unicode) as
   Windows PE files, cross-compiled with Zig and linked against import
   libraries generated from `lld`. The stubs are built for
   `x86-windows-gnu` and linked `-fixed`: a 64-bit target asked for 32-bit
   output with `-m32` mis-encodes every memory operand, and a stub with base
   relocations is torn apart when `makensis` resizes `.ndata`. Both end as an
   installer that crashes before its first window, so `scripts/pecheck.py`
   checks each stub and the finished installer for them.
4. **The installer** is compiled by that `makensis`, so the whole pipeline from
   `cargo build` to `.exe` runs on the developer's Linux box.

## Installing

The installer is per-user (`%LOCALAPPDATA%\Programs\TinyTorrent`), so it needs
no administrator rights. It creates a Start Menu shortcut, offers a desktop
shortcut and an optional `.torrent` association, and registers itself in
Settings → Apps. See `gui/UNINSTALL.txt` for what it writes and how to remove
everything.

## Using it

Launch **TinyTorrent** from the Start Menu, or open a `.torrent` file / magnet
link with it. `Open .torrent` and `Add magnet` load a download; `Save to...`
picks the destination; Pause, Resume and Stop control the transfer. The Files
tab lists the torrent's contents, the Peers tab shows live peer state.

The window is a thin shell: every 400 ms it asks the engine for
`{"cmd":"stats"}` and redraws. Nothing in the GUI touches the network.

## Engine notes

* **Piece picking**: rarest-first with a sequential preference at the start of
  a torrent (first and last piece are requested first, so media players can
  begin while the rest downloads).
* **Peer protocol**: up to 32 outstanding 16 KiB block requests per peer,
  choke/unchoke with an optimistic slot, and endgame duplicate requests.
* **Storage**: pread/pwrite on the open file set, no mmap, no per-piece seeks
  beyond the file table; files are written sparsely and verified by SHA-1.
* **No dependencies**: the engine crate has no third-party crates, which keeps
  the DLL at 1.3 MiB and the attack surface small.

`tt-cli` exercises all of it on the build machine:

```sh
tt-cli selftest
tt-cli create big.iso big.torrent http://tracker/announce
tt-cli serve big.torrent /data 6881 &
TT_PEER=127.0.0.1:6881 tt-cli download big.torrent /tmp/dl
```

## Tests

```sh
cd engine && cargo test        # 23 unit tests: bencode, SHA-1, protocol, ...
python3 tests/smoke_gui.py     # GUI logic + the ctypes ABI to the engine
python3 tests/check_payload.py build/app   # the payload would start on Windows
python3 tests/check_installer.py           # the installer itself would start
```

`build.py` runs the last two automatically: `check_payload.py` after staging
and `check_installer.py` on the `.exe` it just produced.

## Licence

MIT for TinyTorrent itself. The bundled Python, Tcl/Tk and other components
keep their own licences, which ship in `licenses/` next to the program.
