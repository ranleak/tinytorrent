#!/usr/bin/env python3
"""Verify the staged payload would actually start on Windows.

There is no Windows machine (and no Wine) in the build environment, so this is
the structural half of the smoke test: the stdlib zip holds every module the GUI
touches, every extension module it needs is either a `.pyd` or built into
`python313.dll`, Tcl/Tk's script libraries and data files are present, and the
launcher, engine DLL and licences all landed.

    python3 tests/check_payload.py [build/app]
"""

import os, re, struct, sys, zipfile

stage = sys.argv[1] if len(sys.argv) > 1 else "build/app"
py = os.path.join(stage, "python")
z = zipfile.ZipFile(os.path.join(py, "python313.zip"))
zn = set()
for n in z.namelist():
    if not n.endswith(".py"):
        continue
    mod = n[:-3].replace("/", ".")
    if mod.endswith(".__init__"):
        mod = mod[: -len(".__init__")]
    zn.add(mod)
loose = set()
for root, _dirs, files in os.walk(os.path.join(py, "Lib")):
    rel = os.path.relpath(root, os.path.join(py, "Lib")).replace(os.sep, ".")
    rel = "" if rel == "." else rel + "."
    for f in files:
        if f.endswith(".py"):
            mod = rel + f[:-3]
            if mod.endswith(".__init__"):
                mod = mod[: -len(".__init__")]
            loose.add(mod)
toplevel = set(os.listdir(py))
toplevel_mods = set()
def add_tree(path, prefix, acc):
    for name in os.listdir(path):
        full = os.path.join(path, name)
        if name.endswith(".py"):
            mod = prefix + name[:-3]
            acc.add(mod[: -len(".__init__")] if mod.endswith(".__init__") else mod)
        elif os.path.isdir(full):
            add_tree(full, prefix + name + ".", acc)

add_tree(py, "", toplevel_mods)
dlls = set(os.listdir(os.path.join(py, "DLLs")))

def inittab(dll):
    data = open(os.path.join(py, dll), "rb").read()
    return set(m.decode() for m in re.findall(rb"\b(_?[a-z][a-z0-9_]{1,20})\x00\x00", data))

builtin = inittab("python313.dll")
# Extension modules are registered in a table of {name, PyInit_*} entries; the
# regex above only sees names that happen to be NUL-padded, so check the
# mangled init symbol too.
_dll = open(os.path.join(py, "python313.dll"), "rb").read()
builtin |= {m.decode() for m in re.findall(rb"PyInit_([A-Za-z0-9_]+)", _dll)}
builtin |= {m.decode().lstrip("_") for m in re.findall(rb"PyInit_([A-Za-z0-9_]+)", _dll)}
have_ext = {os.path.splitext(n)[0] for n in dlls if n.endswith(".pyd")}
have_ext |= {os.path.splitext(n)[0] for n in toplevel if n.endswith(".pyd")}

problems = []
for mod in ("tkinter", "tkinter.ttk", "tkinter.font", "tkinter.filedialog",
            "tkinter.messagebox", "tkinter.simpledialog", "tkinter.colorchooser",
            "tkinter.scrolledtext", "json", "ctypes", "pathlib", "urllib.request",
            "threading", "zipfile", "logging", "webbrowser", "dataclasses"):
    if mod not in zn | loose | toplevel_mods:
        problems.append(f"missing stdlib module {mod}")
for ext in ("_tkinter", "_ctypes", "_socket", "_json", "_sha2", "_sre", "zlib",
            "_random", "math", "_struct", "_overlapped", "select", "_uuid",
            "_queue", "unicodedata", "_hashlib"):
    if ext in have_ext:
        continue
    if ext.lstrip("_") in builtin or ext in builtin:
        continue
    if ext == "_hashlib":  # optional: hashlib degrades without OpenSSL
        continue
    problems.append(f"missing extension module {ext}")
for asset in ("tcl/tcl8.6/init.tcl", "tcl/tk8.6/tk.tcl", "tkinter/__init__.py",
              "tcl86t.dll", "tk86t.dll", "_tkinter.pyd", "python313.dll",
              "pythonw.exe", "tcl/tcl8.6/encoding/cp1252.enc"):
    if not os.path.exists(os.path.join(py, asset)):
        problems.append(f"missing {asset}")
for entry in ("tinytorrent.exe", "tinytorrent_engine.dll", "app/app.py",
              "UNINSTALL.txt", "licenses/TINYTORRENT.txt", "python/licenses/PYTHON.txt"):
    if not os.path.exists(os.path.join(stage, entry)):
        problems.append(f"missing {entry}")

size = sum(os.path.getsize(os.path.join(r, f))
           for r, _d, fs in os.walk(stage) for f in fs)
files = sum(len(fs) for _r, _d, fs in os.walk(stage))
print(f"payload: {size/1024/1024:.1f} MiB, {files} files, "
      f"{len(zn)} zipped modules, {len(builtin & {'_json','zlib','_sha2','_sre','_socket'})} of 5 "
      "extensions built into python313.dll")
if problems:
    print("PROBLEMS:")
    for p in problems:
        print(" -", p)
    raise SystemExit(1)
print("payload looks complete")
