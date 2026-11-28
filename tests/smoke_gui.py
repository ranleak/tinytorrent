#!/usr/bin/env python3
"""Drive the GUI code without a display.

The window itself needs Tk (and an X server / Windows desktop), but everything
below the widgets can be exercised anywhere: the JSON request builder, the
engine fallback, and the ctypes signatures the GUI relies on. Run after
`cargo test` on any machine.

    python3 tests/smoke_gui.py
"""
from __future__ import annotations

import ctypes
import importlib.util
import json
import os
import sys
import types

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
APP = os.path.join(ROOT, "gui", "tinytorrent", "app.py")

# `app.py` imports tkinter at module level; stub it out so the log-free parts can
# be tested on a build machine without Tk. Anything that would actually draw is
# never reached here.
for name in ("tkinter", "tkinter.ttk", "tkinter.font", "tkinter.filedialog",
             "tkinter.messagebox"):
    mod = types.ModuleType(name)
    mod.__getattr__ = lambda attr: type(attr, (), {})  # type: ignore[attr-defined]
    sys.modules.setdefault(name, mod)
sys.modules["tkinter"].Tk = object  # type: ignore[attr-defined]

spec = importlib.util.spec_from_file_location("tt_app", APP)
app = importlib.util.module_from_spec(spec)
assert spec.loader
spec.loader.exec_module(app)

failures = []


def check(desc, cond):
    print(("ok   " if cond else "FAIL ") + desc)
    if not cond:
        failures.append(desc)


# ---------------------------------------------------------------- formatting
check("human_size 1536 -> 1.50 KiB", app.human_size(1536) == "1.50 KiB")
check("human_size 0 -> 0 B", app.human_size(0) == "0 B")
check("human_size GiB", app.human_size(3 * 1024 ** 3) == "3.00 GiB")
check("human_rate", app.human_rate(1024 ** 2) == "1.00 MiB/s")
check("human_eta 0 -> --", app.human_eta(0) == "--")
check("human_eta 90s", app.human_eta(90) == "1m 30s")
check("human_eta 3d", app.human_eta(3 * 86400 + 3600) == "3d 1h")

# ------------------------------------------------------------ JSON escaping
escaped = app.json_escape('C:\\Users\\a "b"\\c\n\td')
parsed = json.loads('{"p":"%s"}' % escaped)
check("json_escape round-trips", parsed["p"] == 'C:\\Users\\a "b"\\c\n\td')

# ------------------------------------------------------------------- ABI use
bridge = app.EngineBridge()
if bridge.simulated:
    print(f"note: engine library not loaded ({bridge.error}); testing the fallback")
check("bridge exposes call()", hasattr(bridge, "call"))
res = bridge.call('{"cmd":"stats"}')
check("stats returns a dict", isinstance(res, dict))

# ------------------------------------------------------- simulated engine
sim = app.SimulatedEngine()
check("simulated ping", sim.call('{"cmd":"ping"}')["ok"])
stats = sim.call('{"cmd":"stats"}')["data"]
for key in ("state", "name", "done", "total", "pieces_done", "pieces_total",
            "down_rate", "up_rate", "peers", "seeds", "eta", "files",
            "trackers", "error"):
    check(f"simulated stats.{key}", key in stats)
check("simulated peers", sim.call('{"cmd":"peers"}')["data"] == [])
check("simulated unknown cmd", not sim.call('{"cmd":"nope"}')["ok"])

if bridge.simulated is False:
    # Real engine: the four C entry points must have the signatures the GUI
    # assigns, and the commands the GUI sends must all be answered.
    lib = bridge._lib
    check("tt_call argtypes", lib.tt_call.argtypes == [ctypes.c_void_p, ctypes.c_char_p])
    for cmd in ('{"cmd":"ping"}', '{"cmd":"version"}', '{"cmd":"stats"}',
                '{"cmd":"peers"}', '{"cmd":"pause"}', '{"cmd":"resume"}',
                '{"cmd":"set_max_peers","n":80}', '{"cmd":"set_port","port":6881}'):
        check(f"engine answers {cmd}", bridge.call(cmd).get("ok") is True)

bridge.close()

print()
if failures:
    print(f"{len(failures)} failure(s)")
    raise SystemExit(1)
print("gui smoke test passed")
