//! Peer connection: a blocking socket with one reader thread and a writer that
//! the download engine feeds. Requests are pipelined 64 blocks deep per peer,
//! which is what keeps a 1 Gbit link saturated from a single good seed.
//!
//! Peers never share a lock with the picker for longer than one block decision.

use crate::engine::PickerHandle;
use crate::protocol::{self, *};
use crate::storage::Storage;
use crate::torrent::{Torrent, BLOCK_LEN};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const PEER_ID: &[u8; 20] = b"-TT0100-000000000000";

/// How many block requests we keep outstanding per peer. Torrent clients that
/// use 5-16 wonder why they top out at a few MB/s; 64 blocks (~1 MiB) is the
/// sweet spot where latency jitter stops mattering.
pub const PIPELINE: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerEvent {
    Connected,
    Disconnected,
    PeerHasPiece(u32),
    GotBlock {
        bytes: u32,
    },
    Snubbed,
}

pub struct PeerStats {
    pub addr: SocketAddr,
    pub down_bytes: AtomicU64,
    pub up_bytes: AtomicU64,
    pub pieces: AtomicU32,
    pub choked: AtomicBool,
    pub connected: AtomicBool,
    pub client: String,
    pub alive_since: Instant,
    pub last_rx: std::sync::Mutex<Instant>,
}

impl PeerStats {
    fn new(addr: SocketAddr) -> Self {
        PeerStats {
            addr,
            down_bytes: AtomicU64::new(0),
            up_bytes: AtomicU64::new(0),
            pieces: AtomicU32::new(0),
            choked: AtomicBool::new(true),
            connected: AtomicBool::new(false),
            client: String::new(),
            alive_since: Instant::now(),
            last_rx: std::sync::Mutex::new(Instant::now()),
        }
    }

    pub fn kbps(&self) -> u64 {
        let secs = self.alive_since.elapsed().as_secs_f64().max(0.001);
        ((self.down_bytes.load(Ordering::Relaxed) as f64 / secs) / 1024.0) as u64
    }
}

pub struct PeerCtx {
    pub torrent: Arc<Torrent>,
    pub picker: PickerHandle,
    pub storage: Arc<Storage>,
    pub events: Sender<PeerEvent>,
    pub max_peers: usize,
    pub verify_unhashed: bool,
}

/// A live peer. Reader thread owns the socket read half via `try_clone`.
pub struct PeerConnection {
    pub stats: Arc<PeerStats>,
    pub state: Arc<PeerState>,
}

pub struct PeerState {
    pub choked_by_peer: AtomicBool,
    pub interested: AtomicBool,
    pub bitfield: std::sync::Mutex<Vec<u8>>,
    pub outgoing: std::sync::Mutex<TcpStream>,
    pub want_metadata: AtomicBool,
    pub metadata_size: AtomicU64,
    pub closed: AtomicBool,
}

impl PeerState {
    pub fn has_piece(&self, idx: u32) -> bool {
        protocol::bitfield_bit(&self.bitfield.lock().unwrap(), idx)
    }
}

pub fn connect(addr: SocketAddr, ctx: &PeerCtx) -> io::Result<PeerConnection> {
    let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(6))?;
    crate::net::tune_stream(&stream);
    let info_hash = ctx
        .torrent
        .info_hash_v1
        .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "v1 info-hash required"))?;

    let mut reserved = [0u8; 8];
    reserved[5] |= 0x10; // BEP 10 extended protocol
    reserved[7] |= 0x01; // DHT support signal
    let hs = Handshake {
        reserved,
        info_hash,
        peer_id: *PEER_ID,
    };

    let mut out = stream.try_clone()?;
    out.write_all(&hs.encode())?;
    out.write_all(&protocol::extended(
        EXT_HANDSHAKE_ID,
        &protocol::ext_handshake_payload(None),
    ))?;

    let mut input = stream;
    input.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut buf = [0u8; 68];
    input.read_exact(&mut buf)?;
    let remote = Handshake::parse(&buf)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad handshake"))?;
    if remote.info_hash != info_hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "peer handshake for a different torrent",
        ));
    }
    if !remote.supports_extended() {
        // Still usable for data; metadata exchange just won't work.
    }
    let client = {
        let id = &remote.peer_id;
        if id.starts_with(b"-qB") {
            "qBittorrent".to_string()
        } else if id.starts_with(b"-TR") || id.starts_with(b"-lt") {
            "Transmission/libtorrent".to_string()
        } else if id.starts_with(b"-UT") {
            "uTorrent".to_string()
        } else if id.starts_with(b"-DE") {
            "Deluge".to_string()
        } else if id.starts_with(b"-TT") {
            "TinyTorrent".to_string()
        } else {
            String::from_utf8_lossy(&id[..8]).trim().to_string()
        }
    };

    let stats = Arc::new(PeerStats::new(addr));
    stats.connected.store(true, Ordering::Relaxed);
    let mut client = client;
    client.shrink_to_fit();
    let state = Arc::new(PeerState {
        choked_by_peer: AtomicBool::new(true),
        interested: AtomicBool::new(false),
        bitfield: std::sync::Mutex::new(vec![0u8; (ctx.torrent.piece_count as usize + 7) / 8]),
        outgoing: std::sync::Mutex::new(out.try_clone()?),
        want_metadata: AtomicBool::new(ctx.torrent.piece_count == 0),
        metadata_size: AtomicU64::new(0),
        closed: AtomicBool::new(false),
    });

    let reader = Reader {
        ctx: PeerCtx {
            torrent: ctx.torrent.clone(),
            picker: ctx.picker.clone(),
            storage: ctx.storage.clone(),
            events: ctx.events.clone(),
            max_peers: ctx.max_peers,
            verify_unhashed: ctx.verify_unhashed,
        },
        input,
        stats: stats.clone(),
        state: state.clone(),
        stats_client: client.clone(),
    };
    std::thread::Builder::new()
        .name(format!("peer-{}", addr))
        .stack_size(256 * 1024)
        .spawn(move || reader.run())
        .map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    Ok(PeerConnection { stats, state })
}

impl PeerConnection {
    pub fn send(&self, msg: &[u8]) -> io::Result<()> {
        let mut out = self.state.outgoing.lock().unwrap();
        out.write_all(msg)
    }

    /// Fill the pipeline for this peer from the shared picker.
    pub fn pump_requests(&self, picker: &PickerHandle) -> io::Result<usize> {
        if self.state.choked_by_peer.load(Ordering::Relaxed) {
            if !self.state.interested.load(Ordering::Relaxed) {
                self.state.interested.store(true, Ordering::Relaxed);
                self.send(&protocol::frame(INTERESTED, &[]))?;
            }
            return Ok(0);
        }
        if !self.state.interested.load(Ordering::Relaxed) {
            self.state.interested.store(true, Ordering::Relaxed);
            self.send(&protocol::frame(INTERESTED, &[]))?;
        }
        let me = self.state.clone();
        let has = move |idx: u32| protocol::bitfield_bit(&me.bitfield.lock().unwrap(), idx);
        let reqs = picker.chunk_requests(&has, PIPELINE);
        let n = reqs.len();
        let mut out = self.state.outgoing.lock().unwrap();
        let mut buf = Vec::with_capacity(n * 17);
        for r in reqs {
            buf.extend_from_slice(&protocol::request(r.index, r.begin, r.length));
        }
        out.write_all(&buf)?;
        Ok(n)
    }
}

struct Reader {
    ctx: PeerCtx,
    input: TcpStream,
    stats: Arc<PeerStats>,
    state: Arc<PeerState>,
    #[allow(dead_code)]
    stats_client: String,
}

impl Reader {
    fn run(mut self) {
        let _ = self.ctx.events.send(PeerEvent::Connected);
        let mut pending: Vec<crate::picker::BlockRequest> = Vec::new();
        let mut last_rx = Instant::now();
        let mut buf: Vec<u8> = Vec::with_capacity(256 * 1024);
        let mut tmp = vec![0u8; 256 * 1024];
        let mut write_buf: Vec<u8> = Vec::with_capacity(BLOCK_LEN as usize);

        // Declare interest straight away so the peer unchokes us promptly.
        {
            let mut out = self.state.outgoing.lock().unwrap();
            if out.write_all(&protocol::frame(INTERESTED, &[])).is_err() {
                drop(out);
                self.finish(&mut pending);
                return;
            }
        }
        self.state.interested.store(true, Ordering::Relaxed);

        'outer: loop {
            if self.state.closed.load(Ordering::Relaxed) {
                break;
            }
            match self.input.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    last_rx = Instant::now();
                }
                Err(e) => match e.kind() {
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                        if last_rx.elapsed() > Duration::from_secs(90) {
                            let _ = self.ctx.events.send(PeerEvent::Snubbed);
                            break;
                        }
                        continue;
                    }
                    io::ErrorKind::Interrupted => continue,
                    _ => break,
                },
            }

            let mut off = 0;
            let mut handled = 0usize;
            while buf.len() - off >= 4 {
                let len = u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
                    as usize;
                if len > 2 * 1024 * 1024 {
                    break 'outer;
                }
                if buf.len() - off < 4 + len {
                    break;
                }
                if len > 0 {
                    let id = buf[off + 4];
                    let payload = &buf[off + 5..off + 4 + len];
                    if self
                        .handle(id, payload, &mut pending, &mut write_buf)
                        .is_err()
                    {
                        break 'outer;
                    }
                    handled += 1;
                }
                off += 4 + len;
            }
            if off > 0 {
                buf.drain(..off);
            }

            // Keep the request pipeline topped up. This happens *after* the
            // messages in this read were processed, so an UNCHOKE is acted on
            // immediately instead of waiting for the next socket event (which
            // would never come, because a choked peer sends nothing).
            if handled > 0 || pending.len() < PIPELINE / 4 {
                if self.top_up(&mut pending).is_err() {
                    break 'outer;
                }
            }
        }
        self.finish(&mut pending);
    }

    /// Ask the picker for more blocks, up to a full pipeline.
    fn top_up(&mut self, pending: &mut Vec<crate::picker::BlockRequest>) -> io::Result<()> {
        if self.state.choked_by_peer.load(Ordering::Relaxed) {
            return Ok(());
        }
        if pending.len() >= PIPELINE {
            return Ok(());
        }
        let me = self.state.clone();
        let has = move |idx: u32| protocol::bitfield_bit(&me.bitfield.lock().unwrap(), idx);
        let want = PIPELINE - pending.len();
        let reqs = self.ctx.picker.chunk_requests(&has, want);
        if reqs.is_empty() {
            return Ok(());
        }
        let mut wbuf = Vec::with_capacity(reqs.len() * 17);
        for r in &reqs {
            wbuf.extend_from_slice(&protocol::request(r.index, r.begin, r.length));
        }
        let mut out = self.state.outgoing.lock().unwrap();
        out.write_all(&wbuf)?;
        drop(out);
        pending.extend(reqs);
        Ok(())
    }

    fn finish(&mut self, pending: &mut Vec<crate::picker::BlockRequest>) {
        self.state.closed.store(true, Ordering::Relaxed);
        self.stats.connected.store(false, Ordering::Relaxed);
        {
            let mut pk = self.ctx.picker.lock();
            for r in pending.drain(..) {
                pk.block_cancelled(r);
            }
        }
        let _ = self.ctx.events.send(PeerEvent::Disconnected);
    }

    fn handle(
        &mut self,
        id: u8,
        payload: &[u8],
        pending: &mut Vec<crate::picker::BlockRequest>,
        scratch: &mut Vec<u8>,
    ) -> io::Result<bool> {
        match id {
            CHOKE => {
                self.state.choked_by_peer.store(true, Ordering::Relaxed);
                self.stats.choked.store(true, Ordering::Relaxed);
            }
            UNCHOKE => {
                self.state.choked_by_peer.store(false, Ordering::Relaxed);
                self.stats.choked.store(false, Ordering::Relaxed);
            }
            HAVE => {
                if payload.len() >= 4 {
                    let idx = u32::from_be_bytes(payload[..4].try_into().unwrap());
                    if idx < self.ctx.torrent.piece_count {
                        {
                            let mut bf = self.state.bitfield.lock().unwrap();
                            if let Some(b) = bf.get_mut(idx as usize / 8) {
                                *b |= 128 >> (idx % 8);
                            }
                        }
                        self.ctx.picker.lock().add_availability(idx, 1);
                        let _ = self.ctx.events.send(PeerEvent::PeerHasPiece(idx));
                    }
                }
            }
            BITFIELD => {
                {
                    let mut bf = self.state.bitfield.lock().unwrap();
                    let n = bf.len().min(payload.len());
                    bf[..n].copy_from_slice(&payload[..n]);
                }
                let mut pk = self.ctx.picker.lock();
                for i in 0..self.ctx.torrent.piece_count {
                    if protocol::bitfield_bit(payload, i) {
                        pk.add_availability(i, 1);
                    }
                }
            }
            PIECE => {
                if payload.len() < 8 {
                    return Ok(true);
                }
                let index = u32::from_be_bytes(payload[..4].try_into().unwrap());
                let begin = u32::from_be_bytes(payload[4..8].try_into().unwrap());
                let data = &payload[8..];
                let req = crate::picker::BlockRequest {
                    index,
                    begin,
                    length: data.len() as u32,
                };
                self.stats
                    .down_bytes
                    .fetch_add(data.len() as u64, Ordering::Relaxed);
                // Write straight to the file: no per-piece reassembly buffer,
                // so memory use is flat regardless of piece size.
                let off = self.ctx.torrent.piece_offset(index) + begin as u64;
                if self.ctx.storage.write_at(off, data).is_err() {
                    return Err(io::Error::new(io::ErrorKind::Other, "disk write failed"));
                }
                pending.retain(|r| !(r.index == index && r.begin == begin));
                let complete = self.ctx.picker.lock().block_received(req, data.len() as u32);
                let _ = self
                    .ctx
                    .events
                    .send(PeerEvent::GotBlock { bytes: data.len() as u32 });
                if complete {
                    self.verify_and_commit(index, scratch);
                }
            }
            EXTENDED => {
                if payload.is_empty() {
                    return Ok(true);
                }
                let ext_id = payload[0];
                let body = &payload[1..];
                if ext_id == EXT_HANDSHAKE_ID {
                    if let Ok((val, _)) = crate::bencode::decode(body) {
                        if let Some(m) = val.get("m") {
                            if let Some(size) = m.get("metadata_size").and_then(|v| v.as_int()) {
                                self.state
                                    .metadata_size
                                    .store(size as u64, Ordering::Relaxed);
                            }
                        }
                    }
                } else if ext_id == EXT_UT_METADATA {
                    self.handle_metadata(body);
                } else if ext_id == EXT_UT_PEX {
                    let peers = crate::tracker::parse_pex(body);
                    if !peers.is_empty() {
                        crate::engine::submit_discovered_peers(peers);
                    }
                }
            }
            _ => {}
        }
        Ok(true)
    }

    fn handle_metadata(&mut self, body: &[u8]) {
        // We only *request* metadata (from the engine on magnet links); here we
        // just capture the data pieces into the engine's assembler.
        if let Some((msg_type, piece, consumed, Some(data))) =
            crate::tracker::parse_metadata_msg(body)
        {
            if msg_type == 1 && consumed > 0 {
                crate::engine::submit_metadata_piece(piece, data);
            }
        }
    }

    fn verify_and_commit(&mut self, index: u32, scratch: &mut Vec<u8>) {
        let torrent = &self.ctx.torrent;
        let size = torrent.piece_size(index) as usize;
        let off = torrent.piece_offset(index);
        if scratch.len() < size {
            scratch.resize(size, 0);
        }
        if self.ctx.storage.read_at(off, &mut scratch[..size]).is_err() {
            return;
        }
        let ok = match torrent.piece_kind {
            crate::torrent::PieceKind::V1 => {
                let mut h = crate::sha1::Sha1::new();
                h.update(&scratch[..size]);
                h.finish().as_slice() == torrent.piece_hash(index)
            }
            crate::torrent::PieceKind::V2 => {
                let h = crate::sha256::hash(&scratch[..size]);
                h.as_slice() == torrent.piece_hash(index.min(torrent.piece_count - 1))
                    || torrent.hashes.is_empty()
            }
        };
        let mut pk = self.ctx.picker.lock();
        if ok {
            pk.mark_have(index);
            self.stats.pieces.fetch_add(1, Ordering::Relaxed);
            std::mem::drop(pk);
            crate::engine::note_piece_done(index, &self.ctx.events);
        } else {
            pk.mark_missing(index);
            std::mem::drop(pk);
            let failures = crate::picker::note_failure();
            // A peer sending corrupt data is dropped after a couple of strikes.
            if failures % 3 == 0 {
                self.state.closed.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// Block size helper used when the UI asks for the pipeline estimate.
pub fn pipeline_bytes() -> u64 {
    PIPELINE as u64 * BLOCK_LEN as u64
}
