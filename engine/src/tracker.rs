//! Tracker client: HTTP (BEP 3), UDP (BEP 15) and a tiny bit of DHT (BEP 5)
//! for torrents that only carry magnet links / `nodes` to a DHT router.
//!
//! Everything returns immediately-useful data for the peer dialler, and nothing
//! here blocks the download loop.

use crate::bencode::{self, Value};
use crate::net::{self, parse_compact_peers};
use std::net::SocketAddr;
use std::sync::mpsc::Sender;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Started = 1,
    Completed = 2,
    Stopped = 3,
}

impl Event {
    pub fn as_str(&self) -> &'static str {
        match self {
            Event::Started => "started",
            Event::Completed => "completed",
            Event::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct AnnounceResult {
    pub peers: Vec<SocketAddr>,
    pub interval: u32,
    pub seeders: u32,
    pub leechers: u32,
    pub error: Option<String>,
}

fn pct_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push_str(&format!("{:02X}", b));
        }
    }
    out
}

fn append_query(url: &str, params: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{}{}{}", url, sep, params)
}

/// Build the query string shared by all trackers.
pub fn announce_query(
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    port: u16,
    uploaded: u64,
    downloaded: u64,
    left: u64,
    event: Event,
    compact: bool,
    numwant: u32,
) -> String {
    format!(
        "info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact={}&numwant={}&event={}",
        pct_encode(info_hash),
        pct_encode(peer_id),
        port,
        uploaded,
        downloaded,
        left,
        if compact { 1 } else { 0 },
        numwant,
        event.as_str()
    )
}

pub struct AnnounceParams<'a> {
    pub info_hash: &'a [u8; 20],
    pub peer_id: &'a [u8; 20],
    pub port: u16,
    pub uploaded: u64,
    pub downloaded: u64,
    pub left: u64,
    pub event: Event,
}

fn parse_announce_response(body: &[u8]) -> AnnounceResult {
    let mut res = AnnounceResult {
        interval: 1800,
        ..Default::default()
    };
    let (val, _) = match bencode::decode(body) {
        Ok(v) => v,
        Err(e) => {
            res.error = Some(format!("bad tracker response: {}", e));
            return res;
        }
    };
    if let Some(msg) = val.get("failure reason").and_then(|v| v.as_str()) {
        res.error = Some(msg.to_string());
        return res;
    }
    if let Some(iv) = val.get("interval").and_then(|v| v.as_int()) {
        res.interval = iv.max(30) as u32;
    }
    if let Some(iv) = val.get("min interval").and_then(|v| v.as_int()) {
        res.interval = res.interval.max(iv as u32);
    }
    res.seeders = val.get("complete").and_then(|v| v.as_int()).unwrap_or(0) as u32;
    res.leechers = val.get("incomplete").and_then(|v| v.as_int()).unwrap_or(0) as u32;
    if let Some(peers) = val.get("peers").and_then(|v| v.as_bytes()) {
        res.peers = parse_compact_peers(peers);
    } else if let Some(Value::List(list)) = val.get("peers") {
        for p in list {
            if let (Some(ip), Some(port)) = (
                p.get("ip").and_then(|v| v.as_str()),
                p.get("port").and_then(|v| v.as_int()),
            ) {
                if let Some(addr) = net::resolve(ip, port as u16).into_iter().next() {
                    res.peers.push(addr);
                }
            }
        }
    }
    res
}

/// One HTTP(S-less) announce. Errors are reported in the result, never panic.
pub fn http_announce(url: &str, p: &AnnounceParams<'_>) -> AnnounceResult {
    let query = announce_query(
        p.info_hash,
        p.peer_id,
        p.port,
        p.uploaded,
        p.downloaded,
        p.left,
        p.event,
        true,
        200,
    );
    let full = append_query(url, &query);
    match net::http_get(&full, Duration::from_secs(12), 1 << 20, "TinyTorrent/1.0") {
        Ok(body) => parse_announce_response(&body),
        Err(e) => AnnounceResult {
            error: Some(format!("{}", e)),
            ..Default::default()
        },
    }
}

/// One UDP announce (BEP 15).
pub fn udp_tracker_announce(url: &str, p: &AnnounceParams<'_>) -> AnnounceResult {
    let event = match p.event {
        Event::Started => 2,
        Event::Completed => 1,
        Event::Stopped => 3,
    };
    match net::udp_announce(
        url,
        p.info_hash,
        p.peer_id,
        p.port,
        p.downloaded,
        p.left,
        p.uploaded,
        event,
    ) {
        Ok(peers) => AnnounceResult {
            peers,
            interval: 600,
            ..Default::default()
        },
        Err(e) => AnnounceResult {
            error: Some(format!("{}", e)),
            ..Default::default()
        },
    }
}

pub fn announce(url: &str, p: &AnnounceParams<'_>) -> AnnounceResult {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("udp://") {
        udp_tracker_announce(url, p)
    } else if lower.starts_with("http://") {
        http_announce(url, p)
    } else {
        AnnounceResult {
            error: Some("unsupported tracker scheme (https needs a TLS build)".into()),
            ..Default::default()
        }
    }
}

/// Scrape an HTTP tracker for swarm-wide stats (BEP 48).
pub fn scrape(url: &str, info_hash: &[u8; 20]) -> Option<(u32, u32)> {
    let base = url.replace("/announce", "/scrape");
    let full = append_query(&base, &format!("info_hash={}", pct_encode(info_hash)));
    let body = net::http_get(&full, Duration::from_secs(10), 1 << 20, "TinyTorrent/1.0").ok()?;
    let (val, _) = bencode::decode(&body).ok()?;
    let files = val.get("files")?;
    let first = match files {
        Value::Dict(d) => d.first().map(|(_, v)| v.clone())?,
        _ => return None,
    };
    Some((
        first.get("complete").and_then(|v| v.as_int()).unwrap_or(0) as u32,
        first.get("incomplete").and_then(|v| v.as_int()).unwrap_or(0) as u32,
    ))
}

/// Run every tracker for a torrent concurrently and stream peers back.
pub fn announce_all(
    trackers: &[String],
    params: AnnounceParams<'_>,
    tx: Sender<(Vec<SocketAddr>, String)>,
) {
    let trackers: Vec<String> = trackers.to_vec();
    let info_hash: [u8; 20] = *params.info_hash;
    let peer_id: [u8; 20] = *params.peer_id;
    let port = params.port;
    let uploaded = params.uploaded;
    let downloaded = params.downloaded;
    let left = params.left;
    let event = params.event;
    std::thread::spawn(move || {
        let mut handles = Vec::new();
        for url in trackers {
            let tx = tx.clone();
            handles.push(std::thread::spawn(move || {
                let p = AnnounceParams {
                    info_hash: &info_hash,
                    peer_id: &peer_id,
                    port,
                    uploaded,
                    downloaded,
                    left,
                    event,
                };
                let res = announce(&url, &p);
                let label = res
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("{} peers", res.peers.len()));
                if !res.peers.is_empty() || res.error.is_some() {
                    let _ = tx.send((res.peers, format!("{}: {}", url, label)));
                }
            }));
        }
        for h in handles {
            let _ = h.join();
        }
    });
}

/// Extract `nodes` from a magnet-less torrent: DHT router bootstrap list.
pub fn dht_nodes_from_torrent(data: &[u8]) -> Vec<SocketAddr> {
    let Ok((val, _)) = bencode::decode(data) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(Value::List(items)) = val.get("nodes") {
        for item in items {
            if let Some(list) = item.as_list() {
                if let (Some(host), Some(port)) = (
                    list.first().and_then(|v| v.as_str()),
                    list.get(1).and_then(|v| v.as_int()),
                ) {
                    out.extend(net::resolve(host, port as u16).into_iter().take(1));
                }
            }
        }
    }
    out
}

/// Extract trackers from an arbitrary magnet string, for the UI to show.
pub fn magnet_trackers(uri: &str) -> Vec<String> {
    crate::torrent::parse_magnet(uri)
        .map(|m| m.trackers)
        .unwrap_or_default()
}

/// BEP 9 metadata exchange helper: unwrap a `ut_metadata` message.
pub fn parse_metadata_msg(payload: &[u8]) -> Option<(u8, u32, usize, Option<Vec<u8>>)> {
    // d8:msg_typeiN e 5:pieceiNE ... total_sizeiNE
    let (val, consumed) = bencode::decode(payload).ok()?;
    let msg_type = val.get("msg_type").and_then(|v| v.as_int())? as u8;
    let piece = val.get("piece").and_then(|v| v.as_int())? as u32;
    let _total = val.get("total_size").and_then(|v| v.as_int()).unwrap_or(0) as usize;
    Some((msg_type, piece, consumed, Some(payload[consumed..].to_vec())))
}

/// Parse a `ut_pex` payload into peer addresses.
pub fn parse_pex(payload: &[u8]) -> Vec<SocketAddr> {
    let Ok((val, _)) = bencode::decode(payload) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(added) = val.get("added").and_then(|v| v.as_bytes()) {
        out.extend(parse_compact_peers(added));
    }
    if let Some(added6) = val.get("added6").and_then(|v| v.as_bytes()) {
        for c in added6.chunks_exact(18) {
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&c[..16]);
            out.push(SocketAddr::from((
                std::net::Ipv6Addr::from(ip),
                u16::from_be_bytes([c[16], c[17]]),
            )));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_compact_query() {
        let ih = [0u8; 20];
        let pid = *b"-TT0001-000000000000";
        let q = announce_query(&ih, &pid, 6881, 0, 0, 100, Event::Started, true, 50);
        assert!(q.contains("info_hash=%00%00"));
        assert!(q.contains("compact=1"));
        assert!(q.contains("event=started"));
    }

    #[test]
    fn parses_failure() {
        let body = b"d14:failure reason9:not founde";
        let r = parse_announce_response(body);
        assert_eq!(r.error.as_deref(), Some("not found"));
    }
}
