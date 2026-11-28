//! `tinytorrent-cli`: development harness for the engine.
//!
//! The GUI never uses this; it exists so the engine can be exercised on Linux
//! (unit tests, CI, benchmarks) without Windows or Python in the loop.
//!
//! Usage:
//!   tinytorrent-cli selftest
//!   tinytorrent-cli create <path> <out.torrent> [announce]
//!   tinytorrent-cli info <file.torrent>
//!   tinytorrent-cli download <file.torrent> <save-dir> [seconds]
//!   tinytorrent-cli serve <file.torrent> <data-dir> [port]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tinytorrent_engine::engine::{create_torrent, human_size, Engine};
use tinytorrent_engine::protocol;
use tinytorrent_engine::torrent;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("help");
    match cmd {
        "selftest" => println!("{}", Engine::selftest()),
        "create" => {
            let path = args.get(1).expect("create <path> <out> [announce]");
            let out = args.get(2).expect("create <path> <out> [announce]");
            let announce = args.get(3).cloned().unwrap_or_default();
            match create_torrent(std::path::Path::new(path), &announce, 256 * 1024) {
                Ok(bytes) => {
                    std::fs::write(out, &bytes).expect("write torrent");
                    println!("wrote {} ({} bytes)", out, bytes.len());
                }
                Err(e) => {
                    eprintln!("error: {}", e);
                    std::process::exit(1);
                }
            }
        }
        "info" => {
            let path = args.get(1).expect("info <file.torrent>");
            let data = std::fs::read(path).expect("read torrent");
            match torrent::parse(&data) {
                Ok(t) => {
                    println!("name:        {}", t.name);
                    println!(
                        "info-hash:   {}",
                        t.info_hash_v1
                            .map(|h| torrent::hex_info_hash(&h))
                            .unwrap_or_default()
                    );
                    println!("size:        {}", human_size(t.total_len));
                    println!(
                        "pieces:      {} x {} (last {})",
                        t.piece_count,
                        t.piece_len,
                        t.piece_size(t.piece_count.saturating_sub(1))
                    );
                    println!("files:       {}", t.files.len());
                    for f in &t.files {
                        println!("  {:<50} {}", f.display_path(), human_size(f.length));
                    }
                    println!("trackers:    {}", t.trackers.join(", "));
                }
                Err(e) => {
                    eprintln!("error: {}", e);
                    std::process::exit(1);
                }
            }
        }
        "download" => {
            let path = args.get(1).expect("download <file.torrent> <save-dir>");
            let save = args.get(2).expect("download <file.torrent> <save-dir>");
            let secs = args
                .get(3)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30);
            let engine = Engine::new();
            engine.set_save_path(save).expect("save dir");
            engine.open_torrent_file(path, save).expect("open torrent");
            if let Some(peer) = std::env::var("TT_PEER").ok() {
                let addr: std::net::SocketAddr = peer.parse().expect("TT_PEER addr");
                engine.set_max_peers(8);
                // Keep re-adding so a peer that drops out is redialled.
                let eng = engine.clone();
                std::thread::spawn(move || loop {
                    eng.add_peers(vec![addr]);
                    std::thread::sleep(Duration::from_secs(2));
                });
            }
            let deadline = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(500));
                let s = engine.stats();
                println!(
                    "{} {:.2}% {}/s peers={} pieces={}/{}",
                    s.state.as_str(),
                    if s.bytes_total > 0 {
                        s.bytes_done as f64 * 100.0 / s.bytes_total as f64
                    } else {
                        0.0
                    },
                    human_size(s.down_rate),
                    s.peers,
                    s.pieces_done,
                    s.pieces_total
                );
                if s.state == tinytorrent_engine::State::Complete {
                    println!("complete");
                    break;
                }
            }
            engine.stop();
        }
        "serve" => {
            let path = args.get(1).expect("serve <file.torrent> <data-dir> [port]");
            let data_dir = args.get(2).expect("serve <file.torrent> <data-dir> [port]");
            let port = args
                .get(3)
                .and_then(|s| s.parse::<u16>().ok())
                .unwrap_or(7001);
            serve(path, data_dir, port);
        }
        _ => {
            println!("tinytorrent-cli: engine harness");
            println!("  selftest                                  run engine self-test");
            println!("  create <path> <out.torrent> [announce]     build a .torrent");
            println!("  info <file.torrent>                       print metainfo");
            println!("  download <file.torrent> <dir> [seconds]   download a torrent");
            println!("  serve <file.torrent> <dir> [port]         seed to one peer (tests)");
        }
    }
}

/// Seed a torrent over a single TCP connection. Deliberately minimal: it only
/// needs to satisfy the engine's request pipeline so the loopback test can
/// verify real wire + disk behaviour.
fn serve(torrent_path: &str, data_dir: &str, port: u16) {
    let data = std::fs::read(torrent_path).expect("read torrent");
    let t = torrent::parse(&data).expect("parse torrent");
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind");
    println!("serving {} on 127.0.0.1:{}", t.name, port);
    let piece_len = t.piece_len;
    let data_dir = data_dir.to_string();
    let info_hash = t.info_hash_v1.unwrap();
    let pieces: Vec<Vec<u8>> = (0..t.piece_count)
        .map(|i| {
            let size = t.piece_size(i) as usize;
            let off = t.piece_offset(i);
            let mut buf = vec![0u8; size];
            // Read from the flattened payload inside data_dir.
            read_logical(&t, &data_dir, off, &mut buf);
            buf
        })
        .collect();
    loop {
        let Ok((mut sock, peer)) = listener.accept() else {
            return;
        };
        println!("peer connected: {}", peer);
        let pieces = pieces.clone();
        let info_hash = info_hash;
        let total = t.piece_count;
        std::thread::spawn(move || {
            let mut hs = [0u8; 68];
            if sock.read_exact(&mut hs).is_err() {
                return;
            }
            let mut reserved = [0u8; 8];
            reserved[5] |= 0x10;
            let reply = protocol::Handshake {
                reserved,
                info_hash,
                peer_id: *b"-TTSERV-000000000000",
            };
            if sock.write_all(&reply.encode()).is_err() {
                return;
            }
            let field = protocol::bitfield_bytes(total, |_| true);
            let _ = sock.write_all(&protocol::frame(protocol::BITFIELD, &field));
            let _ = sock.write_all(&protocol::frame(protocol::UNCHOKE, &[]));
            let _ = sock.write_all(&protocol::extended(
                protocol::EXT_HANDSHAKE_ID,
                &protocol::ext_handshake_payload(None),
            ));
            eprintln!("[serve] handshake done, awaiting requests");
            let mut inbuf: Vec<u8> = Vec::new();
            let mut tmp = vec![0u8; 64 * 1024];
            loop {
                let n = match sock.read(&mut tmp) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                inbuf.extend_from_slice(&tmp[..n]);
                let mut off = 0;
                while inbuf.len() - off >= 4 {
                    let len =
                        u32::from_be_bytes(inbuf[off..off + 4].try_into().unwrap()) as usize;
                    if inbuf.len() - off < 4 + len {
                        break;
                    }
                    if len > 0 {
                        let id = inbuf[off + 4];
                        let payload = &inbuf[off + 5..off + 4 + len];
                        if id == protocol::REQUEST && len == 13 {
                            let idx = u32::from_be_bytes(payload[0..4].try_into().unwrap());
                            let begin = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                            let want =
                                u32::from_be_bytes(payload[8..12].try_into().unwrap()) as usize;
                            if (idx as usize) < pieces.len() {
                                let piece = &pieces[idx as usize];
                                let start = begin as usize;
                                let end = (start + want).min(piece.len());
                                if start < end {
                                    let mut out = Vec::with_capacity(9 + end - start);
                                    out.extend_from_slice(&idx.to_be_bytes());
                                    out.extend_from_slice(&begin.to_be_bytes());
                                    out.extend_from_slice(&piece[start..end]);
                                    if sock
                                        .write_all(&protocol::frame(protocol::PIECE, &out))
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                        } else {
                            eprintln!("[serve] msg id {} len {}", id, len);
                        }
                    }
                    off += 4 + len;
                }
                inbuf.drain(..off);
            }
            let _ = piece_len;
        });
    }
}

fn read_logical(t: &torrent::Torrent, dir: &str, off: u64, buf: &mut [u8]) {
    let mut written = 0usize;
    let mut pos = off;
    while written < buf.len() {
        let idx = t
            .files
            .iter()
            .position(|f| pos >= f.offset && pos < f.offset + f.length.max(1))
            .expect("offset in file");
        let f = &t.files[idx];
        let path = std::path::Path::new(dir).join(f.path.join(std::path::Component::RootDir.as_os_str().to_str().unwrap_or("")));
        let _ = path;
        let mut real = std::path::PathBuf::from(dir);
        for p in &f.path {
            real.push(p);
        }
        let data = std::fs::read(&real).expect("read payload file");
        let inner = (pos - f.offset) as usize;
        let n = (f.length as usize - inner).min(buf.len() - written);
        buf[written..written + n].copy_from_slice(&data[inner..inner + n]);
        written += n;
        pos += n as u64;
    }
}

#[allow(dead_code)]
fn unused(_: Ordering) {}
