//! `tinytorrent.exe`: the tiny launcher that ships in the installer.
//!
//! It finds the bundled Python runtime next to itself, starts the GUI with
//! `pythonw.exe` (no console window) and waits for it, so double-clicking the
//! Start Menu entry twice focuses the running window instead of opening a
//! second one.
//!
//! Deliberately dependency-free: a few KiB of Rust plus Win32, which keeps the
//! installer payload small and start-up instant.

#![cfg(windows)]

use std::env;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[link(name = "kernel32")]
extern "system" {
    fn CreateMutexW(attrs: *mut u8, owner: i32, name: *const u16) -> *mut u8;
    fn GetLastError() -> u32;
    fn CloseHandle(handle: *mut u8) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn FindWindowW(class: *const u16, title: *const u16) -> *mut u8;
    fn SetForegroundWindow(hwnd: *mut u8) -> i32;
    fn ShowWindow(hwnd: *mut u8, cmd: i32) -> i32;
    fn MessageBoxW(hwnd: *mut u8, text: *const u16, caption: *const u16, utype: u32) -> i32;
}

const ERROR_ALREADY_EXISTS: u32 = 183;
const MB_ICONERROR: u32 = 0x10;
const SW_RESTORE: i32 = 9;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn message(title: &str, body: &str) {
    let (t, b) = (wide(title), wide(body));
    unsafe {
        MessageBoxW(std::ptr::null_mut(), b.as_ptr(), t.as_ptr(), MB_ICONERROR);
    }
}

/// Raise the window of an already running instance, if we can find it.
fn focus_existing() {
    let class = wide("TkTopLevel");
    for title in ["TinyTorrent", "TinyTorrent - "] {
        let hwnd = unsafe { FindWindowW(class.as_ptr(), wide(title).as_ptr()) };
        if !hwnd.is_null() {
            unsafe {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
            return;
        }
    }
    // Tk names its window class after the app; fall back to a title match.
    let hwnd = unsafe { FindWindowW(std::ptr::null(), wide("TinyTorrent").as_ptr()) };
    if !hwnd.is_null() {
        unsafe {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

fn first_file(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_file()).cloned()
}

/// Where pythonw's stderr goes, so a startup failure leaves a traceback
/// instead of vanishing. Prefers `%LOCALAPPDATA%\TinyTorrent\error.log`
/// (per-user, survives reinstalls of the payload); falls back to a log
/// next to the launcher. `None` means "discard", the old behaviour.
fn error_log(here: &Path) -> Option<PathBuf> {
    if let Some(base) = env::var_os("LOCALAPPDATA") {
        let dir = PathBuf::from(base).join("TinyTorrent");
        if std::fs::create_dir_all(&dir).is_ok() {
            let path = dir.join("error.log");
            if File::create(&path).is_ok() {
                return Some(path);
            }
        }
    }
    let path = here.join("tinytorrent-error.log");
    if File::create(&path).is_ok() {
        Some(path)
    } else {
        None
    }
}

fn main() {
    // Single-instance guard: the mutex lives as long as the process does.
    let mutex = wide("TinyTorrent.SingleInstance");
    let handle = unsafe { CreateMutexW(std::ptr::null_mut(), 0, mutex.as_ptr()) };
    if !handle.is_null() && unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        focus_existing();
        return;
    }

    let exe = match env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            message("TinyTorrent", &format!("Cannot locate tinytorrent.exe:\n{}", e));
            return;
        }
    };
    let here = exe.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));

    let pythonw = first_file(&[
        here.join("python").join("pythonw.exe"),
        here.join("payload").join("python").join("pythonw.exe"),
        here.join("pythonw.exe"),
    ]);
    let script = first_file(&[here.join("app").join("app.py"), here.join("app.py")]);
    let (pythonw, script) = match (pythonw, script) {
        (Some(p), Some(s)) => (p, s),
        _ => {
            message(
                "TinyTorrent",
                "The bundled Python runtime or GUI files are missing.\n\
                 Reinstall TinyTorrent to repair the installation.",
            );
            return;
        }
    };
    let home = pythonw.parent().unwrap_or(&here).to_path_buf();
    let log = error_log(&here);

    let mut cmd = Command::new(&pythonw);
    cmd.arg(&script)
        .current_dir(&home)
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    match &log {
        // Keep the file open in the child; pythonw's tracebacks land here.
        Some(path) => match File::create(path) {
            Ok(f) => {
                cmd.stderr(f);
            }
            Err(_) => {
                cmd.stderr(Stdio::null());
            }
        },
        None => {
            cmd.stderr(Stdio::null());
        }
    }
    for arg in env::args_os().skip(1) {
        cmd.arg(arg);
    }
    cmd.env("PYTHONHOME", &home)
        .env("PYTHONUTF8", "1")
        .env("PYTHONDONTWRITEBYTECODE", "1");
    let tcl = home.join("tcl");
    if tcl.is_dir() {
        cmd.env("TCL_LIBRARY", tcl.join("tcl8.6"));
        cmd.env("TK_LIBRARY", tcl.join("tk8.6"));
    }

    let result = cmd.spawn().and_then(|mut child| child.wait());
    match result {
        Ok(status) if status.success() => {}
        Ok(status) => {
            let code = status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "crashed".to_string());
            let where_log = log
                .as_ref()
                .map(|p| format!("\n\nDetails were written to:\n{}", p.display()))
                .unwrap_or_default();
            message(
                "TinyTorrent",
                &format!(
                    "TinyTorrent failed to start (exit code {}).{}",
                    code, where_log
                ),
            );
        }
        Err(e) => message(
            "TinyTorrent",
            &format!("Could not start the TinyTorrent GUI:\n{}", e),
        ),
    }
    if !handle.is_null() {
        unsafe {
            CloseHandle(handle);
        }
    }
}
