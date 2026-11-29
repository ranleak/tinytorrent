"""TinyTorrent GUI.

Python owns the window; the Rust engine (``tinytorrent_engine.dll``) owns the
network and the disk. The two talk through one C entry point, ``tt_call``, with
JSON requests/responses, so there is no FFI marshalling to maintain and no
callback threads poking the Tk event loop.

Everything here works with the Python standard library only: the frozen build
ships tkinter + tcl/tk and nothing else.
"""

from __future__ import annotations

import tkinter as tk
from tkinter import filedialog, messagebox, ttk
import tkinter.font as tkfont

__version__ = "1.0.0"


def human_size(n: float) -> str:
    n = float(n)
    for unit in ("B", "KiB", "MiB", "GiB", "TiB"):
        if n < 1024 or unit == "TiB":
            return f"{int(n)} {unit}" if unit == "B" else f"{n:.2f} {unit}"
        n /= 1024
    return f"{n:.2f} TiB"


def human_rate(bytes_per_sec: float) -> str:
    return human_size(bytes_per_sec) + "/s"


def human_eta(seconds: float) -> str:
    if not seconds or seconds <= 0:
        return "--"
    seconds = int(seconds)
    d, rem = divmod(seconds, 86400)
    h, rem = divmod(rem, 3600)
    m, s = divmod(rem, 60)
    if d:
        return f"{d}d {h}h"
    if h:
        return f"{h}h {m}m"
    if m:
        return f"{m}m {s}s"
    return f"{s}s"


class EngineBridge:
    """Thin wrapper over the Rust engine shared library.

    Falls back to a clearly-labelled ``SimulatedEngine`` when the DLL is not
    present (for example when running the GUI from source on Linux), so the UI
    can be developed and screenshotted without Windows.
    """

    def __init__(self, dll_path: str | None = None):
        self._lib = None
        self._engine = None
        self.simulated = False
        self.error: str | None = None
        try:
            self._load(dll_path)
        except Exception as exc:  # pragma: no cover - depends on platform
            self.error = str(exc)
            self.simulated = True
            self._sim = SimulatedEngine()

    def _load(self, dll_path: str | None) -> None:
        import ctypes
        import os
        import sys

        if dll_path is None:
            # Installed layout: tinytorrent_engine.dll sits one level above the
            # private python\ runtime that runs this file. Also cover running
            # straight from the repository during development.
            here = os.path.dirname(os.path.abspath(sys.executable))
            app_dir = os.path.dirname(os.path.abspath(__file__))
            roots = [here, os.path.dirname(here), app_dir,
                     os.path.dirname(app_dir),
                     os.path.dirname(os.path.dirname(app_dir))]
            candidates = []
            for root in roots:
                candidates += [
                    os.path.join(root, "tinytorrent_engine.dll"),
                    os.path.join(root, "tinytorrent_engine.so"),
                    os.path.join(root, "libtinytorrent_engine.so"),
                    os.path.join(root, "target", "release",
                                 "libtinytorrent_engine.so"),
                ]
            dll_path = next((c for c in candidates if os.path.exists(c)), None)
            if dll_path is None:
                raise FileNotFoundError(
                    "tinytorrent_engine shared library not found next to "
                    f"{here}"
                )

        lib = ctypes.CDLL(dll_path)
        lib.tt_engine_new.restype = ctypes.c_void_p
        lib.tt_engine_new.argtypes = []
        lib.tt_call.restype = ctypes.c_void_p
        lib.tt_call.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
        lib.tt_free_string.restype = None
        lib.tt_free_string.argtypes = [ctypes.c_void_p]
        lib.tt_engine_free.restype = None
        lib.tt_engine_free.argtypes = [ctypes.c_void_p]
        self._lib = lib
        self._engine = lib.tt_engine_new()
        if not self._engine:
            raise RuntimeError("engine failed to start")

    def call(self, request: str) -> dict:
        if self.simulated:
            return self._sim.call(request)
        import ctypes
        import json

        ptr = self._lib.tt_call(self._engine, request.encode("utf-8"))
        if not ptr:
            return {"ok": False, "error": "engine returned null"}
        try:
            raw = ctypes.string_at(ptr)
        finally:
            self._lib.tt_free_string(ptr)
        try:
            return json.loads(raw.decode("utf-8", "replace"))
        except Exception as exc:
            return {"ok": False, "error": f"bad engine response: {exc}"}

    def close(self) -> None:
        if self._lib is not None and self._engine:
            try:
                self._lib.tt_engine_free(self._engine)
            except Exception:
                pass
            self._engine = None


class SimulatedEngine:
    """Deterministic stand-in used only when the DLL is missing."""

    def __init__(self) -> None:
        self.state = "idle"
        self.name = ""
        self.total = 0
        self.done = 0
        self.rate = 0

    def call(self, request: str) -> dict:
        import json

        try:
            req = json.loads(request)
        except Exception:
            return {"ok": False, "error": "bad request"}
        cmd = req.get("cmd")
        if cmd == "ping":
            return {"ok": True, "data": "simulated"}
        if cmd == "stats":
            return {
                "ok": True,
                "data": {
                    "state": self.state,
                    "name": self.name,
                    "info_hash": "",
                    "done": self.done,
                    "total": self.total,
                    "pieces_done": 0,
                    "pieces_total": 0,
                    "down_rate": self.rate,
                    "up_rate": 0,
                    "peers": 0,
                    "seeds": 0,
                    "peers_seen": 0,
                    "eta": 0,
                    "uploaded": 0,
                    "save_path": req.get("save", ""),
                    "error": "engine library not loaded (simulated mode)",
                    "files": [],
                    "trackers": [],
                },
            }
        if cmd == "peers":
            return {"ok": True, "data": []}
        if cmd in ("pause", "resume", "stop", "set_save", "set_max_peers", "set_port"):
            return {"ok": True, "data": {}}
        return {"ok": False, "error": f"simulated engine: unsupported {cmd}"}


class TinyTorrentApp:
    """The whole window: toolbar, torrent card, peer table, status bar."""

    POLL_MS = 400

    def __init__(self, root: tk.Tk, engine: EngineBridge, initial: list | None = None):
        self.root = root
        self.engine = engine
        self.save_dir = tk.StringVar(value=str(default_save_dir()))
        self.max_peers = tk.IntVar(value=80)
        self.port = tk.IntVar(value=6881)
        self.status = tk.StringVar(value="Ready")
        self.showing_peers = False
        self._last_stats: dict = {}

        root.title("TinyTorrent")
        root.geometry("880x560")
        root.minsize(700, 440)
        self._set_icon()
        self._build_styles()
        self._build_ui()
        root.protocol("WM_DELETE_WINDOW", self.on_close)
        if initial:
            # .torrent files / magnets passed on the command line (the launcher
            # forwards them, and the installer's file association uses that).
            root.after(120, lambda: self._open_paths(initial))
        self._bind_keys()
        self.engine.call(f'{{"cmd":"set_save","path":"{json_escape(self.save_dir.get())}"}}')
        self.engine.call(f'{{"cmd":"set_max_peers","n":{self.max_peers.get()}}}')
        self.engine.call(f'{{"cmd":"set_port","port":{self.port.get()}}}')
        if self.engine.simulated:
            self.status.set(
                "Simulated engine (DLL not found) - build the Rust engine to go live"
            )
        self.poll()

    # ------------------------------------------------------------------ look

    def _set_icon(self) -> None:
        try:
            self.root.iconphoto(True, tk.PhotoImage(data=ICON_PNG_BASE64))
        except Exception:
            pass

    def _build_styles(self) -> None:
        style = ttk.Style()
        try:
            style.theme_use("vista" if "vista" in style.theme_names() else "clam")
        except Exception:
            pass
        base = ("Segoe UI", 9)
        self.font_base = base
        style.configure(".", font=base)
        style.configure("Title.TLabel", font=("Segoe UI Semibold", 13))
        style.configure("Subtle.TLabel", foreground="#5b6470")
        style.configure("Value.TLabel", font=("Segoe UI Semibold", 10))
        style.configure("Toolbar.TButton", padding=(10, 5))
        style.configure("Treeview", rowheight=22, borderwidth=0)
        style.configure("Treeview.Heading", font=("Segoe UI Semibold", 9))
        style.configure("Accent.Horizontal.TProgressbar", thickness=14)
        self.root.configure(bg="#f4f6f8")

    def _build_ui(self) -> None:
        outer = ttk.Frame(self.root, padding=10)
        outer.pack(fill="both", expand=True)

        toolbar = ttk.Frame(outer)
        toolbar.pack(fill="x", pady=(0, 8))
        ttk.Button(
            toolbar, text="Open .torrent", style="Toolbar.TButton", command=self.open_torrent
        ).pack(side="left")
        ttk.Button(
            toolbar, text="Add magnet", style="Toolbar.TButton", command=self.open_magnet
        ).pack(side="left", padx=6)
        ttk.Button(
            toolbar, text="Save to...", style="Toolbar.TButton", command=self.choose_save_dir
        ).pack(side="left")
        self.btn_pause = ttk.Button(
            toolbar, text="Pause", style="Toolbar.TButton", command=self.toggle_pause
        )
        self.btn_pause.pack(side="left", padx=6)
        ttk.Button(
            toolbar, text="Stop", style="Toolbar.TButton", command=self.stop_torrent
        ).pack(side="left")
        self.btn_peers = ttk.Button(
            toolbar, text="Peers", style="Toolbar.TButton", command=self.toggle_peers
        )
        self.btn_peers.pack(side="right")

        self.card = ttk.LabelFrame(outer, text="Torrent", padding=10)
        self.card.pack(fill="x", pady=(0, 8))

        self.lbl_name = ttk.Label(self.card, text="No torrent loaded", style="Title.TLabel")
        self.lbl_name.grid(row=0, column=0, columnspan=4, sticky="w")
        self.lbl_hash = ttk.Label(self.card, text="", style="Subtle.TLabel")
        self.lbl_hash.grid(row=1, column=0, columnspan=4, sticky="w", pady=(2, 8))

        self.progress = ttk.Progressbar(
            self.card, style="Accent.Horizontal.TProgressbar", maximum=1000
        )
        self.progress.grid(row=2, column=0, columnspan=4, sticky="ew", pady=(0, 8))

        self.lbl_pct = ttk.Label(self.card, text="0.0%", style="Value.TLabel")
        self.lbl_pct.grid(row=3, column=0, sticky="w")
        self.lbl_size = ttk.Label(self.card, text="--", style="Subtle.TLabel")
        self.lbl_size.grid(row=3, column=1, sticky="w", padx=(18, 0))
        self.lbl_rate = ttk.Label(self.card, text="--", style="Value.TLabel")
        self.lbl_rate.grid(row=3, column=2, sticky="w", padx=(18, 0))
        self.lbl_eta = ttk.Label(self.card, text="ETA --", style="Subtle.TLabel")
        self.lbl_eta.grid(row=3, column=3, sticky="e")

        self.lbl_detail = ttk.Label(
            self.card,
            text="Pieces 0/0   Peers 0   Seeds 0",
            style="Subtle.TLabel",
        )
        self.lbl_detail.grid(row=4, column=0, columnspan=4, sticky="w", pady=(6, 0))
        self.card.columnconfigure(1, weight=1)
        self.card.columnconfigure(2, weight=1)

        middle = ttk.Frame(outer)
        middle.pack(fill="both", expand=True)

        files_box = ttk.LabelFrame(middle, text="Files", padding=(8, 6))
        files_box.pack(side="left", fill="both", expand=True)
        self.files_tree = ttk.Treeview(
            files_box, columns=("size",), show="tree headings", height=8
        )
        self.files_tree.heading("#0", text="Name")
        self.files_tree.heading("size", text="Size")
        self.files_tree.column("#0", width=380, anchor="w")
        self.files_tree.column("size", width=90, anchor="e", stretch=False)
        files_scroll = ttk.Scrollbar(files_box, orient="vertical", command=self.files_tree.yview)
        self.files_tree.configure(yscrollcommand=files_scroll.set)
        self.files_tree.pack(side="left", fill="both", expand=True)
        files_scroll.pack(side="right", fill="y")

        self.peers_box = ttk.LabelFrame(middle, text="Peers", padding=(8, 6))
        self.peers_tree = ttk.Treeview(
            self.peers_box,
            columns=("client", "rate", "pieces"),
            show="tree headings",
            height=8,
        )
        self.peers_tree.heading("#0", text="Address")
        self.peers_tree.heading("client", text="Client")
        self.peers_tree.heading("rate", text="Down")
        self.peers_tree.heading("pieces", text="Pieces")
        self.peers_tree.column("#0", width=150, anchor="w")
        self.peers_tree.column("client", width=110, anchor="w")
        self.peers_tree.column("rate", width=80, anchor="e", stretch=False)
        self.peers_tree.column("pieces", width=60, anchor="e", stretch=False)
        peers_scroll = ttk.Scrollbar(
            self.peers_box, orient="vertical", command=self.peers_tree.yview
        )
        self.peers_tree.configure(yscrollcommand=peers_scroll.set)
        self.peers_tree.pack(side="left", fill="both", expand=True)
        peers_scroll.pack(side="right", fill="y")

        bottom = ttk.Frame(outer)
        bottom.pack(fill="x", pady=(8, 0))
        ttk.Label(bottom, textvariable=self.status, style="Subtle.TLabel").pack(side="left")
        ttk.Label(
            bottom,
            text=f"v{__version__}",
            style="Subtle.TLabel",
        ).pack(side="right")

    def _bind_keys(self) -> None:
        self.root.bind("<Control-o>", lambda _e: self.open_torrent())
        self.root.bind("<Control-m>", lambda _e: self.open_magnet())
        self.root.bind("<space>", lambda _e: self.toggle_pause())
        self.root.bind("<F5>", lambda _e: self.poll(force=True))

    # -------------------------------------------------------------- actions

    def open_torrent(self) -> None:
        path = filedialog.askopenfilename(
            title="Open torrent",
            filetypes=[("Torrent files", "*.torrent"), ("All files", "*.*")],
        )
        if path:
            self.open_torrent_path(path)

    def _open_paths(self, paths: list) -> None:
        for path in paths:
            text = str(path)
            if text.startswith("magnet:?"):
                self.open_magnet_uri(text)
            else:
                self.open_torrent_path(text)

    def open_torrent_path(self, path: str) -> None:
        req = '{"cmd":"open","path":"%s","save":"%s"}' % (
            json_escape(path),
            json_escape(self.save_dir.get()),
        )
        res = self.engine.call(req)
        if not res.get("ok"):
            messagebox.showerror("TinyTorrent", res.get("error", "Could not open torrent"))
            return
        self.status.set(f"Loaded {path}")
        self.poll(force=True)

    def open_magnet_uri(self, uri: str) -> None:
        req = '{"cmd":"open_magnet","uri":"%s","save":"%s"}' % (
            json_escape(uri),
            json_escape(self.save_dir.get()),
        )
        res = self.engine.call(req)
        if not res.get("ok"):
            messagebox.showerror("TinyTorrent", res.get("error", "Could not add magnet"))
            return
        self.status.set("Fetching metadata from the swarm...")
        self.poll(force=True)

    def open_magnet(self) -> None:
        dlg = MagnetDialog(self.root)
        if dlg.result:
            self.open_magnet_uri(dlg.result)

    def choose_save_dir(self) -> None:
        path = filedialog.askdirectory(title="Save downloads to")
        if not path:
            return
        self.save_dir.set(path)
        self.engine.call('{"cmd":"set_save","path":"%s"}' % json_escape(path))
        self.status.set(f"Saving to {path}")

    def toggle_pause(self) -> None:
        if self.btn_pause.cget("text") == "Pause":
            self.engine.call('{"cmd":"pause"}')
            self.btn_pause.configure(text="Resume")
            self.status.set("Paused")
        else:
            self.engine.call('{"cmd":"resume"}')
            self.btn_pause.configure(text="Pause")
            self.status.set("Resumed")

    def stop_torrent(self) -> None:
        self.engine.call('{"cmd":"stop"}')
        self.btn_pause.configure(text="Pause")
        self.status.set("Stopped")

    def toggle_peers(self) -> None:
        self.showing_peers = not self.showing_peers
        if self.showing_peers:
            self.files_box_hide()
            self.peers_box.pack(side="left", fill="both", expand=True)
            self.btn_peers.configure(text="Files")
        else:
            self.peers_box.pack_forget()
            self.files_box_show()
            self.btn_peers.configure(text="Peers")

    def files_box_hide(self) -> None:
        for child in self.files_tree.master.winfo_children():
            child.pack_forget()
        self.files_tree.master.pack_forget()

    def files_box_show(self) -> None:
        self.files_tree.master.pack(side="left", fill="both", expand=True)
        self.files_tree.pack(side="left", fill="both", expand=True)

    # ----------------------------------------------------------------- poll

    def poll(self, force: bool = False) -> None:
        res = self.engine.call('{"cmd":"stats"}')
        if res.get("ok"):
            self._apply_stats(res["data"])
        if self.showing_peers:
            pres = self.engine.call('{"cmd":"peers"}')
            if pres.get("ok"):
                self._apply_peers(pres["data"])
        self.root.after(self.POLL_MS, self.poll)

    def _apply_stats(self, s: dict) -> None:
        self._last_stats = s
        total = s.get("total") or 0
        done = s.get("done") or 0
        frac = (done / total) if total else 0.0
        self.progress.configure(value=frac * 1000)
        self.lbl_pct.configure(text=f"{frac * 100:.1f}%")
        self.lbl_size.configure(
            text=f"{human_size(done)} of {human_size(total)}" if total else "--"
        )
        self.lbl_rate.configure(text=human_rate(s.get("down_rate", 0)))
        self.lbl_eta.configure(text=f"ETA {human_eta(s.get('eta', 0))}")
        name = s.get("name") or "No torrent loaded"
        self.lbl_name.configure(text=name)
        ih = s.get("info_hash") or ""
        self.lbl_hash.configure(
            text=f"info-hash {ih[:20]}..." if ih else "add a .torrent or magnet link to begin"
        )
        self.lbl_detail.configure(
            text="Pieces {}/{}   Peers {}   Seeds {}   Uploaded {}".format(
                s.get("pieces_done", 0),
                s.get("pieces_total", 0),
                s.get("peers", 0),
                s.get("seeds", 0),
                human_size(s.get("uploaded", 0)),
            )
        )
        err = s.get("error")
        if err and not self.engine.simulated:
            self.status.set(f"Engine: {err}")
        elif s.get("state") == "complete":
            self.status.set("Download complete")
        elif s.get("state") == "downloading" and not err:
            self.status.set(f"Downloading at {human_rate(s.get('down_rate', 0))}")
        self._sync_files(s.get("files") or [])

    def _sync_files(self, files: list) -> None:
        existing = self.files_tree.get_children()
        if len(existing) == len(files):
            return
        self.files_tree.delete(*existing)
        for path, size in files:
            self.files_tree.insert("", "end", text=path, values=(human_size(size),))

    def _apply_peers(self, rows: list) -> None:
        self.peers_tree.delete(*self.peers_tree.get_children())
        for p in rows[:200]:
            self.peers_tree.insert(
                "",
                "end",
                text=p.get("addr", ""),
                values=(
                    p.get("client", ""),
                    human_size(p.get("down", 0) * 1024) + "/s",
                    p.get("pieces", 0),
                ),
            )

    # ----------------------------------------------------------------- exit

    def on_close(self) -> None:
        try:
            self.engine.call('{"cmd":"stop"}')
            self.engine.close()
        finally:
            self.root.destroy()


class MagnetDialog:
    """Small modal for pasting a magnet URI."""

    def __init__(self, parent: tk.Tk):
        self.result = None
        top = tk.Toplevel(parent)
        top.title("Add magnet link")
        top.transient(parent)
        top.resizable(False, False)
        frame = ttk.Frame(top, padding=12)
        frame.pack(fill="both", expand=True)
        ttk.Label(frame, text="magnet:?xt=urn:btih:...").pack(anchor="w")
        entry = ttk.Entry(frame, width=72)
        entry.pack(fill="x", pady=8)
        entry.focus_set()
        try:
            entry.insert(0, parent.clipboard_get())
        except Exception:
            pass
        buttons = ttk.Frame(frame)
        buttons.pack(fill="x", pady=(6, 0))

        def accept() -> None:
            text = entry.get().strip()
            if text.startswith("magnet:?"):
                self.result = text
            top.destroy()

        ttk.Button(buttons, text="Add", command=accept).pack(side="right")
        ttk.Button(buttons, text="Cancel", command=top.destroy).pack(side="right", padx=6)
        entry.bind("<Return>", lambda _e: accept())
        top.grab_set()
        parent.wait_window(top)


def json_escape(value: str) -> str:
    out = []
    for ch in value:
        if ch in ('"', "\\"):
            out.append("\\" + ch)
        elif ch == "\n":
            out.append("\\n")
        elif ch == "\t":
            out.append("\\t")
        elif ord(ch) < 0x20:
            out.append("\\u%04x" % ord(ch))
        else:
            out.append(ch)
    return "".join(out)


def default_save_dir():
    import pathlib
    import os

    home = pathlib.Path(os.path.expanduser("~"))
    downloads = home / "Downloads"
    return downloads if downloads.exists() else home


# 16x16 PNG of a small down-arrow badge, inlined so the app needs no asset
# files (and the installer stays a single directory of code).
ICON_PNG_BASE64 = (
    "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAYAAAAf8/9hAAAAt0lEQVQ4y2NgGAWjYBSMglEwCkbBKBgFo2AU"
    "jIJRMApGwSgYBaNgFIyCUTAKRsEoGAWjYBSMglEwCkbBKBgFo2AUjIJRMApGwSgYBaNgFIyCUTAKRsEoGAWj"
    "YBSMglEwCkbBKBgFo2AUjIJRMApGwSgYBaNgFIyCUTAKRsEoGAWjYBSMglEwCkbBKBgFo2AUjIJRMApGwSgY"
    "BaNgFIyCUTAKRsEoGAWjYBSMglEwCkbBKBgFo2AUjIJRMApGwSgYBaNgFAwHAAA1QAABlKvVXQAAAABJRU5E"
    "rkJggg=="
)


def _show_startup_error(title: str, body: str) -> None:
    """Show a startup failure without needing a Tk root.

    `messagebox` needs a working Tk interpreter, which is exactly what
    failed when `Tk()` raises. Fall back to the Win32 dialog so the user
    sees something instead of a silent exit (pythonw has no console).
    """
    try:
        import ctypes

        ctypes.windll.user32.MessageBoxW(0, body, title, 0x10)  # MB_ICONERROR
        return
    except Exception:
        pass
    try:
        messagebox.showerror(title, body)
    except Exception:
        pass


def main() -> int:
    import sys
    import traceback

    try:
        root = tk.Tk()
    except Exception as exc:  # pragma: no cover - needs a broken Tcl/Tk
        traceback.print_exc()
        _show_startup_error(
            "TinyTorrent",
            f"Could not start the TinyTorrent window:\n{exc}\n\n"
            "The bundled Tcl/Tk runtime may be incomplete. "
            "Try reinstalling TinyTorrent.",
        )
        return 1
    try:
        engine = EngineBridge()
    except Exception as exc:  # pragma: no cover
        messagebox.showerror("TinyTorrent", f"Could not start the engine:\n{exc}")
        return 1
    initial = [a for a in sys.argv[1:] if not a.startswith("-")]
    try:
        TinyTorrentApp(root, engine, initial)
        root.mainloop()
    except Exception as exc:  # pragma: no cover
        traceback.print_exc()
        try:
            messagebox.showerror("TinyTorrent", f"TinyTorrent failed:\n{exc}")
        except Exception:
            _show_startup_error("TinyTorrent", f"TinyTorrent failed:\n{exc}")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
