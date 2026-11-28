//! Embeds the application icon and version info in `tinytorrent.exe`.
//!
//! Rust's `windows` targets do not attach anything themselves; a resource file
//! compiled by `zig rc` and linked in is all a launcher needs for the taskbar
//! and Explorer to show the TinyTorrent icon. Runs only for the launcher binary
//! and only when cross-compiling to Windows, so a plain `cargo test` on the
//! build machine is unaffected.

fn main() {
    println!("cargo:rerun-if-changed=../gui/tinytorrent.rc");
    println!("cargo:rerun-if-changed=../gui/tinytorrent.ico");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }
    let rc = std::path::Path::new("../gui/tinytorrent.rc");
    if !rc.exists() {
        return;
    }
    // `zig rc` is the only resource compiler guaranteed to exist here.
    let zig = std::env::var("ZIG").unwrap_or_else(|_| {
        let home = std::env::var("HOME").unwrap_or_default();
        format!("{home}/zig/zig")
    });
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("tinytorrent.res");
    let status = std::process::Command::new(&zig)
        .arg("rc")
        .arg(format!("/fo{}", out.display()))
        .arg(format!(
            "/i{}",
            std::path::Path::new("../gui").display()
        ))
        .arg(rc)
        .status();
    match status {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", out.display()),
        _ => println!("cargo:warning=could not compile the launcher icon resource"),
    }
}
