//! TinyTorrent download engine.
//!
//! A dependency-free BitTorrent client core (v1, v2 and hybrid metainfo, HTTP
//! and UDP trackers, PEX, resume) tuned for two things: raw throughput and a
//! small binary. The Python GUI loads this crate as a plain DLL through a tiny
//! C ABI (see `ffi.rs`).

pub mod bencode;
pub mod engine;
pub mod ffi;
pub mod net;
pub mod peer;
pub mod picker;
pub mod protocol;
pub mod sha1;
pub mod sha256;
pub mod storage;
pub mod torrent;
pub mod tracker;

pub use engine::{Engine, State, Stats};
