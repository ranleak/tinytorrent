//! C ABI surface for the Python GUI.
//!
//! Exactly three entry points keep the boundary thin and the DLL small:
//!   * `tt_engine_new` / `tt_engine_free`
//!   * `tt_call(engine, json_request) -> json_response`
//!   * `tt_free_string`
//!
//! Requests are JSON so the Python side never has to marshal binary structures,
//! while the engine stays 100% Rust. The GUI polls `{"cmd":"stats"}` a few times
//! per second, which costs microseconds and keeps the UI perfectly in sync with
//! the engine (no callbacks, no threads crossing the boundary).

use crate::engine::{create_torrent, Engine};
use std::ffi::{c_char, CStr, CString};
use std::net::SocketAddr;
use std::sync::Arc;

// ---------------------------------------------------------------- tiny JSON

/// Just enough JSON to parse the GUI's flat request objects:
/// `{"cmd":"open","path":"C:\\a.torrent","save":"D:\\dl"}`.
fn json_get<'a>(src: &'a str, key: &str) -> Option<String> {
    let needle = format!("\"{}\"", key);
    let pos = src.find(&needle)?;
    let after = &src[pos + needle.len()..];
    let colon = after.find(':')?;
    let rest = after[colon + 1..].trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = stripped.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => match chars.next()? {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    'r' => out.push('\r'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'u' => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(v) = u32::from_str_radix(&hex, 16) {
                            if let Some(ch) = char::from_u32(v) {
                                out.push(ch);
                            }
                        }
                    }
                    other => out.push(other),
                },
                other => out.push(other),
            }
        }
        Some(out)
    } else {
        let end = rest
            .find(|c: char| c == ',' || c == '}')
            .unwrap_or(rest.len());
        Some(rest[..end].trim().to_string())
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn ok_json(body: &str) -> String {
    format!("{{\"ok\":true,\"data\":{}}}", body)
}

fn err_json(msg: &str) -> String {
    format!("{{\"ok\":false,\"error\":\"{}\"}}", json_escape(msg))
}

// ---------------------------------------------------------------- entry points

/// Create a new engine instance. The caller owns the returned pointer and must
/// release it with `tt_engine_free`.
#[no_mangle]
pub extern "C" fn tt_engine_new() -> *mut std::ffi::c_void {
    let engine = Engine::new();
    let boxed: Box<Arc<Engine>> = Box::new(engine);
    Box::into_raw(boxed) as *mut std::ffi::c_void
}

/// Destroy an engine instance, stopping its worker threads.
#[no_mangle]
pub extern "C" fn tt_engine_free(ptr: *mut std::ffi::c_void) {
    if ptr.is_null() {
        return;
    }
    unsafe {
        let boxed: Box<Arc<Engine>> = Box::from_raw(ptr as *mut Arc<Engine>);
        boxed.stop();
        drop(boxed);
    }
}

/// Run one command. Returns a heap-allocated UTF-8 JSON string that must be
/// released with `tt_free_string`. Never panics across the FFI boundary.
#[no_mangle]
pub extern "C" fn tt_call(ptr: *mut std::ffi::c_void, request: *const c_char) -> *mut c_char {
    let text = std::panic::catch_unwind(|| {
        if ptr.is_null() || request.is_null() {
            return err_json("null pointer");
        }
        let engine: &Arc<Engine> = unsafe { &*(ptr as *const Arc<Engine>) };
        let req = unsafe { CStr::from_ptr(request) }.to_string_lossy().to_string();
        handle(engine, &req)
    })
    .unwrap_or_else(|_| err_json("internal error in engine"));
    match CString::new(text) {
        Ok(c) => c.into_raw(),
        Err(_) => CString::new(err_json("nul byte in response"))
            .map(|c| c.into_raw())
            .unwrap_or(std::ptr::null_mut()),
    }
}

/// Free a string produced by `tt_call`.
#[no_mangle]
pub extern "C" fn tt_free_string(s: *mut c_char) {
    if !s.is_null() {
        unsafe {
            drop(CString::from_raw(s));
        }
    }
}

fn handle(engine: &Arc<Engine>, req: &str) -> String {
    let cmd = json_get(req, "cmd").unwrap_or_default();
    match cmd.as_str() {
        "ping" => ok_json("\"pong\""),
        "selftest" => ok_json(&format!("\"{}\"", json_escape(&Engine::selftest()))),
        "open" => {
            let path = json_get(req, "path").unwrap_or_default();
            let save = json_get(req, "save").unwrap_or_else(default_save);
            match engine.open_torrent_file(&path, &save) {
                Ok(()) => ok_json(&format!("{{\"save\":\"{}\"}}", json_escape(&save))),
                Err(e) => err_json(&e),
            }
        }
        "open_magnet" => {
            let uri = json_get(req, "uri").unwrap_or_default();
            let save = json_get(req, "save").unwrap_or_else(default_save);
            match engine.open_magnet(&uri, &save) {
                Ok(()) => ok_json("{}"),
                Err(e) => err_json(&e),
            }
        }
        "open_bytes" => {
            // Used by tests and by drag-and-drop of in-memory .torrent data.
            let path = json_get(req, "path").unwrap_or_default();
            let save = json_get(req, "save").unwrap_or_else(default_save);
            match std::fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|b| engine.open_torrent_bytes(&b, &save))
            {
                Ok(()) => ok_json("{}"),
                Err(e) => err_json(&e),
            }
        }
        "stats" => {
            let s = engine.stats();
            let files = s
                .files
                .iter()
                .map(|(n, l)| format!("[\"{}\",{}]", json_escape(n), l))
                .collect::<Vec<_>>()
                .join(",");
            let trackers = s
                .trackers
                .iter()
                .map(|t| format!("\"{}\"", json_escape(t)))
                .collect::<Vec<_>>()
                .join(",");
            ok_json(&format!(
                "{{\"state\":\"{}\",\"name\":\"{}\",\"info_hash\":\"{}\",\"done\":{},\"total\":{},\"pieces_done\":{},\"pieces_total\":{},\"down_rate\":{},\"up_rate\":{},\"peers\":{},\"seeds\":{},\"peers_seen\":{},\"eta\":{},\"uploaded\":{},\"save_path\":\"{}\",\"error\":{},\"files\":[{}],\"trackers\":[{}]}}",
                s.state.as_str(),
                json_escape(&s.name),
                s.info_hash,
                s.bytes_done,
                s.bytes_total,
                s.pieces_done,
                s.pieces_total,
                s.down_rate,
                s.up_rate,
                s.peers,
                s.seeds,
                s.peers_total_seen,
                s.eta_secs,
                s.uploaded,
                json_escape(&s.save_path),
                match &s.error {
                    Some(e) => format!("\"{}\"", json_escape(e)),
                    None => "null".to_string(),
                },
                files,
                trackers
            ))
        }
        "peers" => {
            let rows = engine
                .peer_rows()
                .iter()
                .map(|p| {
                    format!(
                        "{{\"addr\":\"{}\",\"client\":\"{}\",\"down\":{},\"pieces\":{},\"choked\":{}}}",
                        json_escape(&p.addr),
                        json_escape(&p.client),
                        p.down_kbps,
                        p.pieces,
                        p.choked
                    )
                })
                .collect::<Vec<_>>()
                .join(",");
            ok_json(&format!("[{}]", rows))
        }
        "pause" => {
            engine.pause();
            ok_json("{}")
        }
        "resume" => {
            engine.resume();
            ok_json("{}")
        }
        "stop" => {
            engine.stop();
            ok_json("{}")
        }
        "set_save" => {
            let path = json_get(req, "path").unwrap_or_default();
            match engine.set_save_path(&path) {
                Ok(()) => ok_json("{}"),
                Err(e) => err_json(&e),
            }
        }
        "set_max_peers" => {
            if let Some(n) = json_get(req, "n").and_then(|v| v.parse::<u64>().ok()) {
                engine.set_max_peers(n);
            }
            ok_json("{}")
        }
        "set_port" => {
            if let Some(n) = json_get(req, "port").and_then(|v| v.parse::<u16>().ok()) {
                engine.set_listen_port(n);
            }
            ok_json("{}")
        }
        "add_peer" => {
            let addr = json_get(req, "addr").unwrap_or_default();
            match addr.parse::<SocketAddr>() {
                Ok(a) => {
                    engine.add_peers(vec![a]);
                    ok_json("{}")
                }
                Err(e) => err_json(&format!("bad address: {}", e)),
            }
        }
        "create_torrent" => {
            let path = json_get(req, "path").unwrap_or_default();
            let out = json_get(req, "out").unwrap_or_default();
            let announce = json_get(req, "announce").unwrap_or_default();
            let piece_len = json_get(req, "piece_len")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(256 * 1024);
            match create_torrent(std::path::Path::new(&path), &announce, piece_len) {
                Ok(bytes) => match std::fs::write(&out, &bytes) {
                    Ok(()) => ok_json(&format!("{{\"size\":{}}}", bytes.len())),
                    Err(e) => err_json(&e.to_string()),
                },
                Err(e) => err_json(&e),
            }
        }
        "version" => ok_json(&format!("\"{}\"", env!("CARGO_PKG_VERSION"))),
        "" => err_json("missing cmd"),
        other => err_json(&format!("unknown command: {}", other)),
    }
}

fn default_save() -> String {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .map(|h| format!("{}\\Downloads", h))
        .unwrap_or_else(|_| ".".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flat_requests() {
        let req = r#"{"cmd":"open","path":"C:\\a\\b.torrent","save":"D:/dl"}"#;
        assert_eq!(json_get(req, "cmd").as_deref(), Some("open"));
        assert_eq!(json_get(req, "path").as_deref(), Some("C:\\a\\b.torrent"));
        assert_eq!(json_get(req, "save").as_deref(), Some("D:/dl"));
    }

    #[test]
    fn parses_numbers() {
        assert_eq!(json_get(r#"{"cmd":"set_max_peers","n":120}"#, "n").as_deref(), Some("120"));
    }

    #[test]
    fn handles_commands() {
        let e = Engine::new();
        let resp = handle(&e, r#"{"cmd":"ping"}"#);
        assert!(resp.contains("pong"));
        let resp = handle(&e, r#"{"cmd":"nope"}"#);
        assert!(resp.contains("unknown command"));
    }
}
