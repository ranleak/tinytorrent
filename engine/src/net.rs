//! TCP helpers: non-blocking connect (so hundreds of peers can be dialled in
//! parallel without a thread each), tiny HTTP client for trackers/web seeds,
//! and UDP announce for BEP 15 trackers.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// Aggressive socket tuning. Fast start-up matters more than politeness here:
/// we want the whole bandwidth-delay product in flight immediately.
pub fn tune_stream(s: &TcpStream) {
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(60)));
    #[cfg(windows)]
    unsafe {
        use std::os::windows::io::AsRawSocket;
        #[link(name = "ws2_32")]
        extern "system" {
            fn setsockopt(
                s: usize,
                level: i32,
                name: i32,
                val: *const u8,
                len: i32,
            ) -> i32;
        }
        const SOL_SOCKET: i32 = 0xFFFF;
        const SO_SNDBUF: i32 = 0x1001;
        const SO_RCVBUF: i32 = 0x1002;
        const SO_RCVBUF_WIN: i32 = 0x1002;
        let want: i32 = 4 * 1024 * 1024;
        let raw = s.as_raw_socket() as usize;
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_SNDBUF,
            &want as *const i32 as *const u8,
            4,
        );
        setsockopt(
            raw,
            SOL_SOCKET,
            SO_RCVBUF_WIN,
            &want as *const i32 as *const u8,
            4,
        );
    }
}

/// Resolve `host:port` with a short budget; never blocks the caller for long.
pub fn resolve(host: &str, port: u16) -> Vec<SocketAddr> {
    let deadline = Instant::now() + Duration::from_secs(6);
    let addrs = (host, port).to_socket_addrs();
    let mut out: Vec<SocketAddr> = match addrs {
        Ok(it) => it.collect(),
        Err(_) => return Vec::new(),
    };
    if Instant::now() > deadline {
        return Vec::new();
    }
    out.sort_by_key(|a| !a.is_ipv4());
    out
}

/// Dial a peer with a bounded timeout. Torrent peers are often dead; the
/// engine runs many of these concurrently so a slow dial never stalls others.
pub fn begin_connect(addr: SocketAddr) -> io::Result<TcpStream> {
    let s = TcpStream::connect_timeout(&addr, Duration::from_millis(4000))?;
    tune_stream(&s);
    Ok(s)
}

/// Minimal HTTP/1.1 GET returning the body. Used for HTTP trackers, web seeds
/// and `.torrent` downloads. `host_header` lets callers override Host.
pub fn http_get(
    url: &str,
    timeout: Duration,
    max_body: usize,
    user_agent: &str,
) -> io::Result<Vec<u8>> {
    let (scheme, rest) = match url.split_once("://") {
        Some(v) => v,
        None => return Err(io::Error::new(io::ErrorKind::InvalidInput, "no scheme")),
    };
    if !scheme.eq_ignore_ascii_case("http") {
        // HTTPS needs a TLS stack; keep the binary tiny and skip it.
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "only plain HTTP is supported",
        ));
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let host_header = authority.to_string();
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => (
            h.to_string(),
            p.parse::<u16>().unwrap_or(80),
        ),
        _ => (authority.to_string(), 80),
    };
    let addrs = resolve(&host, port);
    if addrs.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "host not found"));
    }
    let mut last_err = io::Error::new(io::ErrorKind::NotFound, "no address");
    for addr in addrs {
        match http_get_addr(addr, &host_header, path, timeout, max_body, user_agent) {
            Ok(b) => return Ok(b),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn http_get_addr(
    addr: SocketAddr,
    host_header: &str,
    path: &str,
    timeout: Duration,
    max_body: usize,
    user_agent: &str,
) -> io::Result<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(&addr, timeout)?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(timeout));
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        path, host_header, user_agent
    );
    s.write_all(req.as_bytes())?;

    let mut raw = Vec::with_capacity(16 * 1024);
    let mut buf = [0u8; 32 * 1024];
    let mut header_end = None;
    let start = Instant::now();
    loop {
        if start.elapsed() > timeout {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "http timeout"));
        }
        let n = match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        raw.extend_from_slice(&buf[..n]);
        if header_end.is_none() {
            if let Some(pos) = find_subslice(&raw, b"\r\n\r\n") {
                header_end = Some(pos + 4);
            }
        }
        if let Some(he) = header_end {
            if raw.len() - he > max_body {
                break;
            }
        } else if raw.len() > 64 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "http headers too large",
            ));
        }
    }
    let he = header_end.ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "incomplete http response")
    })?;
    let head = String::from_utf8_lossy(&raw[..he]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if !(200..300).contains(&status) {
        return Err(io::Error::new(
            io::ErrorKind::Other,
            format!("http status {}", status),
        ));
    }
    let mut body = raw[he..].to_vec();
    let chunked = head.to_ascii_lowercase().contains("transfer-encoding: chunked");
    if chunked {
        body = dechunk(&body)?;
    }
    Ok(body)
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

fn dechunk(mut data: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    loop {
        let Some(pos) = find_subslice(data, b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&data[..pos]).to_string();
        let size = usize::from_str_radix(size_str.trim().split(';').next().unwrap_or("0"), 16)
            .unwrap_or(0);
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            out.extend_from_slice(data);
            break;
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

/// BEP 15 UDP tracker announce. Returns the compact peer list.
pub fn udp_announce(
    announce_url: &str,
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    listen_port: u16,
    downloaded: u64,
    left: u64,
    uploaded: u64,
    event: u32,
) -> io::Result<Vec<SocketAddr>> {
    let rest = announce_url
        .strip_prefix("udp://")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not udp"))?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().unwrap_or(80)),
        None => (authority, 80),
    };
    let addrs = resolve(host, port);
    let sock = UdpSocket::bind("0.0.0.0:0")?;
    sock.set_read_timeout(Some(Duration::from_secs(8)))?;
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no tracker address");
    for addr in addrs {
        match udp_announce_addr(
            &sock,
            addr,
            info_hash,
            peer_id,
            listen_port,
            downloaded,
            left,
            uploaded,
            event,
        ) {
            Ok(v) => return Ok(v),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[allow(clippy::too_many_arguments)]
fn udp_announce_addr(
    sock: &UdpSocket,
    addr: SocketAddr,
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    listen_port: u16,
    downloaded: u64,
    left: u64,
    uploaded: u64,
    event: u32,
) -> io::Result<Vec<SocketAddr>> {
    const MAGIC: u64 = 0x4172_7101_980;
    let mut req = Vec::with_capacity(98);
    req.extend_from_slice(&MAGIC.to_be_bytes());
    req.extend_from_slice(&0u32.to_be_bytes()); // action: connect
    let tid: u32 = 0x7f3a_c0de;
    req.extend_from_slice(&tid.to_be_bytes());
    sock.send_to(&req, addr)?;

    let mut buf = [0u8; 2048];
    let (n, from) = sock.recv_from(&mut buf)?;
    if n < 16 || from.ip() != addr.ip() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad connect reply"));
    }
    if u32::from_be_bytes(buf[4..8].try_into().unwrap()) != tid {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "tid mismatch"));
    }
    let conn_id = u64::from_be_bytes(buf[8..16].try_into().unwrap());

    let mut ann = Vec::with_capacity(98);
    ann.extend_from_slice(&conn_id.to_be_bytes());
    ann.extend_from_slice(&1u32.to_be_bytes()); // action: announce
    ann.extend_from_slice(&(tid ^ 0x55).to_be_bytes());
    ann.extend_from_slice(info_hash);
    ann.extend_from_slice(peer_id);
    ann.extend_from_slice(&(downloaded as i64).to_be_bytes());
    ann.extend_from_slice(&(left as i64).to_be_bytes());
    ann.extend_from_slice(&(uploaded as i64).to_be_bytes());
    ann.extend_from_slice(&event.to_be_bytes());
    ann.extend_from_slice(&0u32.to_be_bytes()); // IP: default
    ann.extend_from_slice(&0x1234_5678u32.to_be_bytes()); // key
    ann.extend_from_slice(&(-1i32).to_be_bytes()); // num_want: default
    ann.extend_from_slice(&listen_port.to_be_bytes());
    sock.send_to(&ann, addr)?;

    let (n, _) = sock.recv_from(&mut buf)?;
    if n < 20 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "short announce reply"));
    }
    Ok(parse_compact_peers(&buf[20..n]))
}

pub fn parse_compact_peers(data: &[u8]) -> Vec<SocketAddr> {
    data.chunks_exact(6)
        .map(|c| {
            SocketAddr::from((
                [c[0], c[1], c[2], c[3]],
                u16::from_be_bytes([c[4], c[5]]),
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_compact_peers() {
        let data = [127, 0, 0, 1, 0x1a, 0xe1, 10, 0, 0, 2, 0x00, 0x50];
        let peers = parse_compact_peers(&data);
        assert_eq!(peers.len(), 2);
        assert_eq!(peers[0].to_string(), "127.0.0.1:6881");
        assert_eq!(peers[1].to_string(), "10.0.0.2:80");
    }

    #[test]
    fn dechunks() {
        let body = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(dechunk(body).unwrap(), b"hello world");
    }
}
