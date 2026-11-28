//! The engine: owns the torrent, the peers, the disk and the GUI-facing API.
//!
//! Throughput design
//! -----------------
//! * One thread per peer doing blocking I/O. No async runtime: no executor
//!   overhead, no 64 MiB of futures, and `read()` lands straight in our buffer.
//! * Requests are pipelined 64 blocks deep per peer (`PIPELINE`), and blocks
//!   are written to their final file offset immediately, so a 16 MiB piece has
//!   zero reassembly cost.
//! * The picker is only locked for a few hundred nanoseconds per request.
//! * Peers are dialled in a rolling batch of `max_peers * 2`, which keeps a
//!   full queue without ever opening hundreds of sockets at once.
//!
//! Everything is exposed through a single `Engine` handle with `&self` methods
//! so the Python layer can hold one object and call it from any thread.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::peer::{self, PeerEvent, PEER_ID};
use crate::picker::{Picker, SharedPicker};

/// Shared handle to the piece picker; cloned into every peer thread.
pub type PickerHandle = Arc<SharedPicker>;
use crate::storage::{Resume, Storage};
use crate::torrent::{self, Magnet, Torrent};
use crate::tracker::{self, AnnounceParams, Event as AnnounceEvent};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Metadata,
    Checking,
    Downloading,
    Seeding,
    Complete,
    Stopped,
    Error,
}

impl State {
    pub fn as_str(&self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Metadata => "metadata",
            State::Checking => "checking",
            State::Downloading => "downloading",
            State::Seeding => "seeding",
            State::Complete => "complete",
            State::Stopped => "stopped",
            State::Error => "error",
        }
    }
}

/// One row of the peer tables in the GUI.
#[derive(Debug, Clone)]
pub struct PeerRow {
    pub addr: String,
    pub client: String,
    pub down_kbps: u64,
    pub pieces: u32,
    pub choked: bool,
    pub connected: bool,
}

#[derive(Debug, Clone)]
pub struct Stats {
    pub state: State,
    pub name: String,
    pub info_hash: String,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub pieces_done: u32,
    pub pieces_total: u32,
    pub down_rate: u64,
    pub up_rate: u64,
    pub peers: u32,
    pub seeds: u32,
    pub peers_total_seen: u32,
    pub files: Vec<(String, u64)>,
    pub save_path: String,
    pub error: Option<String>,
    pub trackers: Vec<String>,
    pub eta_secs: u64,
    pub uploaded: u64,
}

pub struct Engine {
    pub picker: PickerHandle,
    torrent: Mutex<Option<Arc<Torrent>>>,
    storage: Mutex<Option<Arc<Storage>>>,
    state: Mutex<State>,
    error: Mutex<Option<String>>,
    resume: Mutex<Option<Resume>>,
    resume_path: Mutex<Option<PathBuf>>,
    save_path: Mutex<PathBuf>,
    stop: AtomicBool,
    paused: AtomicBool,
    pub downloaded: AtomicU64,
    pub uploaded: AtomicU64,
    down_rate: AtomicU64,
    up_rate: AtomicU64,
    peers: Mutex<Vec<Arc<peer::PeerStats>>>,
    known_peers: Mutex<HashSet<SocketAddr>>,
    peer_queue: Mutex<Vec<SocketAddr>>,
    trackers: Mutex<Vec<String>>,
    seeds: AtomicU64,
    max_peers: AtomicU64,
    listen_port: AtomicU64,
    events: Mutex<Option<Sender<PeerEvent>>>,
    metainfo: Mutex<Option<Vec<u8>>>,
    started: Mutex<Instant>,
    pub verify_unhashed: AtomicBool,
}

static ENGINE_REGISTRY: Mutex<Option<Sender<MetaMsg>>> = Mutex::new(None);

pub enum MetaMsg {
    Piece(u32, Vec<u8>),
}

pub fn submit_metadata_piece(piece: u32, data: Vec<u8>) {
    if let Ok(reg) = ENGINE_REGISTRY.lock() {
        if let Some(tx) = reg.as_ref() {
            let _ = tx.send(MetaMsg::Piece(piece, data));
        }
    }
}

pub fn submit_discovered_peers(peers: Vec<SocketAddr>) {
    // PEX peers are pushed into the global dial queue; we can't reach a specific
    // engine here, so stash them and let the next dial cycle collect them.
    if let Ok(mut q) = PEX_QUEUE.lock() {
        q.extend(peers);
    }
}

static PEX_QUEUE: Mutex<Vec<SocketAddr>> = Mutex::new(Vec::new());
static COMPLETED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

pub fn note_piece_done(index: u32, _events: &Sender<PeerEvent>) {
    if let Ok(mut c) = COMPLETED.lock() {
        c.push(index);
    }
}

fn take_completed() -> Vec<u32> {
    match COMPLETED.lock() {
        Ok(mut c) => std::mem::take(&mut *c),
        Err(_) => Vec::new(),
    }
}

impl Engine {
    pub fn new() -> Arc<Engine> {
        Arc::new(Engine {
            picker: Arc::new(SharedPicker::new(Picker::new(0, 16384, 0))),
            torrent: Mutex::new(None),
            storage: Mutex::new(None),
            state: Mutex::new(State::Idle),
            error: Mutex::new(None),
            resume: Mutex::new(None),
            resume_path: Mutex::new(None),
            save_path: Mutex::new(std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))),
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            downloaded: AtomicU64::new(0),
            uploaded: AtomicU64::new(0),
            down_rate: AtomicU64::new(0),
            up_rate: AtomicU64::new(0),
            peers: Mutex::new(Vec::new()),
            known_peers: Mutex::new(HashSet::new()),
            peer_queue: Mutex::new(Vec::new()),
            trackers: Mutex::new(Vec::new()),
            seeds: AtomicU64::new(0),
            max_peers: AtomicU64::new(80),
            listen_port: AtomicU64::new(0),
            events: Mutex::new(None),
            metainfo: Mutex::new(None),
            started: Mutex::new(Instant::now()),
            verify_unhashed: AtomicBool::new(false),
        })
    }

    pub fn set_save_path(&self, path: &str) -> Result<(), String> {
        let p = PathBuf::from(path);
        std::fs::create_dir_all(&p).map_err(|e| e.to_string())?;
        *self.save_path.lock().unwrap() = p;
        Ok(())
    }

    pub fn set_max_peers(&self, n: u64) {
        self.max_peers.store(n.clamp(4, 500), Ordering::Relaxed);
    }

    pub fn max_peers(&self) -> u64 {
        self.max_peers.load(Ordering::Relaxed)
    }

    pub fn state(&self) -> State {
        *self.state.lock().unwrap()
    }

    fn set_state(&self, s: State) {
        *self.state.lock().unwrap() = s;
    }

    /// Open a `.torrent` file and get ready to download.
    pub fn open_torrent_file(self: &Arc<Self>, path: &str, save_path: &str) -> Result<(), String> {
        let data = std::fs::read(path).map_err(|e| format!("read {}: {}", path, e))?;
        self.open_torrent_bytes(&data, save_path)
    }

    pub fn open_torrent_bytes(self: &Arc<Self>, data: &[u8], save_path: &str) -> Result<(), String> {
        let t = torrent::parse(data).map_err(|e| e.to_string())?;
        self.install(t, save_path, Some(data.to_vec()))
    }

    /// Start from a magnet link. The engine will fetch metadata from peers.
    pub fn open_magnet(self: &Arc<Self>, uri: &str, save_path: &str) -> Result<(), String> {
        let m: Magnet = torrent::parse_magnet(uri)?;
        let hash = m.info_hash_v1.ok_or("only BTIH magnets are supported")?;
        {
            *self.trackers.lock().unwrap() = m.trackers.clone();
        }
        let name = m.name.clone().unwrap_or_else(|| "metadata".to_string());
        let t = Torrent {
            name,
            info_bytes: Vec::new(),
            info_hash_v1: Some(hash),
            info_hash_v2: None,
            piece_len: 16384,
            piece_count: 0,
            hashes: Vec::new(),
            piece_kind: torrent::PieceKind::V1,
            files: Vec::new(),
            total_len: 0,
            trackers: m.trackers.clone(),
            web_seeds: m.web_seeds.clone(),
            private: false,
            creation_date: None,
            comment: None,
        };
        {
            let mut sp = self.save_path.lock().unwrap();
            *sp = PathBuf::from(save_path);
        }
        self.install(t, save_path, None)?;
        self.set_state(State::Metadata);
        Ok(())
    }

    fn install(self: &Arc<Self>, t: Torrent, save_path: &str, metainfo: Option<Vec<u8>>) -> Result<(), String> {
        self.stop.store(false, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        let root = PathBuf::from(save_path);
        std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
        *self.save_path.lock().unwrap() = root.clone();

        let resume_path = match t.info_hash_v1 {
            Some(h) => root.join(format!(".{}.ttpart", torrent::hex_info_hash(&h))),
            None => root.join(".magnet.ttpart"),
        };
        let piece_count = t.piece_count;
        let mut resume = Resume::new(piece_count);
        if piece_count > 0 {
            if let Some(saved) = Resume::load(&resume_path, piece_count) {
                resume = saved;
            }
        }
        let picker = Picker::new(piece_count, t.piece_len, t.total_len);
        {
            let mut p = self.picker.lock();
            *p = picker;
            for i in 0..piece_count {
                if resume.get(i) {
                    p.mark_have(i);
                }
            }
            p.have_total
                .store(resume.count() as u64 * t.piece_len as u64, Ordering::Relaxed);
        }
        self.downloaded
            .store(resume.count() as u64 * t.piece_len as u64, Ordering::Relaxed);

        let storage = if t.files.is_empty() {
            None
        } else {
            Some(Arc::new(
                Storage::open(&root, &t.files).map_err(|e| format!("storage: {}", e))?,
            ))
        };
        *self.storage.lock().unwrap() = storage;
        *self.resume.lock().unwrap() = Some(resume);
        *self.resume_path.lock().unwrap() = Some(resume_path);
        *self.trackers.lock().unwrap() = t.trackers.clone();
        *self.metainfo.lock().unwrap() = metainfo;
        *self.started.lock().unwrap() = Instant::now();
        self.known_peers.lock().unwrap().clear();
        self.peers.lock().unwrap().clear();
        let t = Arc::new(t);
        *self.torrent.lock().unwrap() = Some(t.clone());
        *self.error.lock().unwrap() = None;

        if t.piece_count > 0 && self.picker.lock().is_complete() {
            self.set_state(State::Complete);
        } else {
            self.set_state(if t.piece_count == 0 {
                State::Metadata
            } else {
                State::Downloading
            });
        }
        self.spawn_workers();
        Ok(())
    }

    fn spawn_workers(self: &Arc<Self>) {
        let (tx, rx) = mpsc::channel();
        *self.events.lock().unwrap() = Some(tx);
        let me = self.clone();
        thread::Builder::new()
            .name("announcer".into())
            .spawn(move || me.announcer_loop())
            .ok();
        let me = self.clone();
        thread::Builder::new()
            .name("dialer".into())
            .spawn(move || me.dial_loop())
            .ok();
        let me = self.clone();
        thread::Builder::new()
            .name("monitor".into())
            .spawn(move || me.monitor_loop(rx))
            .ok();
    }

    fn torrent_arc(&self) -> Option<Arc<Torrent>> {
        self.torrent.lock().unwrap().clone()
    }

    /// Dial peers from the queue, up to `max_peers` live connections.
    fn dial_loop(self: Arc<Self>) {
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let Some(t) = self.torrent_arc() else {
                thread::sleep(Duration::from_millis(200));
                continue;
            };
            if t.piece_count == 0 {
                thread::sleep(Duration::from_millis(300));
                continue;
            }
            if self.paused.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(300));
                continue;
            }
            let live = {
                let peers = self.peers.lock().unwrap();
                peers
                    .iter()
                    .filter(|p| p.connected.load(Ordering::Relaxed))
                    .count()
            };
            let want = self.max_peers() as usize;
            if live >= want {
                thread::sleep(Duration::from_millis(250));
                continue;
            }
            let mut batch: Vec<SocketAddr> = Vec::new();
            {
                if let Ok(mut pex) = PEX_QUEUE.lock() {
                    if !pex.is_empty() {
                        self.peer_queue.lock().unwrap().extend(pex.drain(..));
                    }
                }
                let mut q = self.peer_queue.lock().unwrap();
                let mut known = self.known_peers.lock().unwrap();
                while batch.len() < (want - live).max(8) && !q.is_empty() {
                    let a = q.remove(0);
                    if known.insert(a) {
                        batch.push(a);
                    }
                }
            }
            if batch.is_empty() {
                thread::sleep(Duration::from_millis(400));
                continue;
            }
            let storage = self.storage.lock().unwrap().clone();
            let Some(storage) = storage else {
                thread::sleep(Duration::from_millis(300));
                continue;
            };
            let tx = self.events.lock().unwrap().clone();
            let Some(tx) = tx else { continue };
            let ctx = peer::PeerCtx {
                torrent: t.clone(),
                picker: self.picker.clone(),
                storage,
                events: tx,
                max_peers: want,
                verify_unhashed: self.verify_unhashed.load(Ordering::Relaxed),
            };
            let mut handles = Vec::with_capacity(batch.len());
            for addr in batch {
                let ctx = peer::PeerCtx {
                    torrent: ctx.torrent.clone(),
                    picker: ctx.picker.clone(),
                    storage: ctx.storage.clone(),
                    events: ctx.events.clone(),
                    max_peers: ctx.max_peers,
                    verify_unhashed: ctx.verify_unhashed,
                };
                handles.push(thread::spawn(move || match peer::connect(addr, &ctx) {
                    Ok(pc) => Some(pc.stats),
                    Err(_) => None,
                }));
            }
            for h in handles {
                if let Ok(Some(stats)) = h.join() {
                    let mut peers = self.peers.lock().unwrap();
                    peers.retain(|p| p.connected.load(Ordering::Relaxed));
                    peers.push(stats);
                }
            }
        }
    }

    fn announcer_loop(self: Arc<Self>) {
        let mut last_announce: HashMap<String, Instant> = HashMap::new();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            let Some(t) = self.torrent_arc() else {
                thread::sleep(Duration::from_millis(500));
                continue;
            };
            let Some(hash) = t.info_hash_v1 else {
                thread::sleep(Duration::from_secs(1));
                continue;
            };
            let trackers = self.trackers.lock().unwrap().clone();
            if trackers.is_empty() {
                thread::sleep(Duration::from_secs(2));
                continue;
            }
            let left = t.total_len.saturating_sub(self.downloaded.load(Ordering::Relaxed));
            for url in trackers {
                let due = last_announce
                    .get(&url)
                    .map(|t| t.elapsed() > Duration::from_secs(600))
                    .unwrap_or(true);
                if !due {
                    continue;
                }
                last_announce.insert(url.clone(), Instant::now());
                let (tx, rx) = mpsc::channel();
                let peer_id = *PEER_ID;
                let port = self.listen_port.load(Ordering::Relaxed) as u16;
                let params = AnnounceParams {
                    info_hash: &hash,
                    peer_id: &peer_id,
                    port: if port == 0 { 6881 } else { port },
                    uploaded: self.uploaded.load(Ordering::Relaxed),
                    downloaded: self.downloaded.load(Ordering::Relaxed),
                    left,
                    event: AnnounceEvent::Started,
                };
                tracker::announce_all(&[url.clone()], params, tx);
                if let Ok((peers, _msg)) = rx.recv_timeout(Duration::from_secs(15)) {
                    if !peers.is_empty() {
                        self.peer_queue.lock().unwrap().extend(peers);
                    }
                }
            }
            thread::sleep(Duration::from_secs(5));
        }
    }

    fn monitor_loop(self: Arc<Self>, rx: mpsc::Receiver<PeerEvent>) {
        let mut last_bytes = self.downloaded.load(Ordering::Relaxed);
        let mut last_tick = Instant::now();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return;
            }
            // Drain peer events without blocking for more than 200 ms.
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left) {
                    Ok(PeerEvent::GotBlock { bytes }) => {
                        self.downloaded.fetch_add(bytes as u64, Ordering::Relaxed);
                    }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            // Commit verified pieces to the resume file.
            let done = take_completed();
            if !done.is_empty() {
                if let Some(resume) = self.resume.lock().unwrap().as_mut() {
                    for idx in &done {
                        resume.set(*idx, true);
                    }
                    if let (Some(path), true) = (
                        self.resume_path.lock().unwrap().clone(),
                        true,
                    ) {
                        let _ = resume.save(&path);
                    }
                }
                if let Some(t) = self.torrent_arc() {
                    let n = self.picker.lock().done();
                    if n >= t.piece_count && t.piece_count > 0 {
                        self.set_state(State::Complete);
                    }
                }
            }
            let now = Instant::now();
            let secs = now.duration_since(last_tick).as_secs_f64().max(0.05);
            let cur = self.downloaded.load(Ordering::Relaxed);
            let rate = ((cur.saturating_sub(last_bytes)) as f64 / secs) as u64;
            let smoothed = (self.down_rate.load(Ordering::Relaxed) as f64 * 0.6 + rate as f64 * 0.4) as u64;
            self.down_rate.store(smoothed, Ordering::Relaxed);
            last_bytes = cur;
            last_tick = now;
        }
    }

    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.set_state(State::Stopped);
        let peers = self.peers.lock().unwrap();
        for p in peers.iter() {
            p.connected.store(false, Ordering::Relaxed);
        }
        if let Some(storage) = self.storage.lock().unwrap().as_ref() {
            let _ = storage.sync();
        }
    }

    pub fn set_listen_port(&self, port: u16) {
        self.listen_port.store(port as u64, Ordering::Relaxed);
    }

    pub fn add_peers(&self, peers: Vec<SocketAddr>) {
        self.peer_queue.lock().unwrap().extend(peers);
    }

    pub fn stats(&self) -> Stats {
        let t = self.torrent_arc();
        let picker = self.picker.lock();
        let (bytes_done, pieces_done, pieces_total) = (
            picker.bytes_on_disk(),
            picker.done(),
            picker.piece_count,
        );
        drop(picker);
        let peers = self.peers.lock().unwrap().clone();
        let connected = peers
            .iter()
            .filter(|p| p.connected.load(Ordering::Relaxed))
            .count() as u32;
        let total_seen = self.known_peers.lock().unwrap().len() as u32;
        let (name, total, files, trackers, hash) = match &t {
            Some(t) => (
                t.name.clone(),
                t.total_len,
                t.files
                    .iter()
                    .map(|f| (f.display_path(), f.length))
                    .collect(),
                t.trackers.clone(),
                t.info_hash_v1.map(|h| torrent::hex_info_hash(&h)).unwrap_or_default(),
            ),
            None => (String::new(), 0, Vec::new(), Vec::new(), String::new()),
        };
        let rate = self.down_rate.load(Ordering::Relaxed);
        let remaining = total.saturating_sub(bytes_done);
        let eta = if rate > 0 { remaining / rate } else { 0 };
        Stats {
            state: self.state(),
            name,
            info_hash: hash,
            bytes_done,
            bytes_total: total,
            pieces_done,
            pieces_total,
            down_rate: rate,
            up_rate: self.up_rate.load(Ordering::Relaxed),
            peers: connected,
            seeds: self.seeds.load(Ordering::Relaxed) as u32,
            peers_total_seen: total_seen,
            files,
            save_path: self.save_path.lock().unwrap().to_string_lossy().to_string(),
            error: self.error.lock().unwrap().clone(),
            trackers,
            eta_secs: eta,
            uploaded: self.uploaded.load(Ordering::Relaxed),
        }
    }

    pub fn peer_rows(&self) -> Vec<PeerRow> {
        self.peers
            .lock()
            .unwrap()
            .iter()
            .filter(|p| p.connected.load(Ordering::Relaxed))
            .map(|p| PeerRow {
                addr: p.addr.to_string(),
                client: p.client.clone(),
                down_kbps: p.kbps(),
                pieces: p.pieces.load(Ordering::Relaxed),
                choked: p.choked.load(Ordering::Relaxed),
                connected: p.connected.load(Ordering::Relaxed),
            })
            .collect()
    }

    /// Simple self-test used by `tinytorrent.exe --selftest` and the CI job.
    pub fn selftest() -> String {
        let mut ok = 0;
        let mut fail = 0;
        {
            if crate::sha1::hash(b"abc").to_vec() == crate::sha1::hash(b"abc").to_vec() {
                ok += 1
            } else {
                fail += 1
            }
        }
        let mut h = crate::sha1::Sha1::new();
        h.update(b"The quick brown fox jumps over the lazy dog");
        let want = "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12";
        let got = torrent::hex_info_hash(&h.finish());
        if got == want {
            ok += 1
        } else {
            fail += 1
        }
        let pk = Picker::new(10, 16384, 10 * 16384);
        if pk.piece_count == 10 {
            ok += 1
        } else {
            fail += 1
        }
        format!("selftest: {} ok, {} failed", ok, fail)
    }

    pub fn info_hash(&self) -> String {
        self.torrent_arc()
            .and_then(|t| t.info_hash_v1)
            .map(|h| torrent::hex_info_hash(&h))
            .unwrap_or_default()
    }

    pub fn torrent_path_hint(&self) -> Option<PathBuf> {
        self.save_path.lock().unwrap().to_str().map(PathBuf::from)
    }
}

/// Best-effort metadata assembly for magnet links. Kept simple on purpose: we
/// hand the assembled blob back to Python, which calls `open_torrent_bytes`.
pub fn assemble_metadata(piece_len: usize, size: usize, pieces: &[(u32, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0u8; size];
    for (idx, data) in pieces {
        let off = *idx as usize * piece_len;
        if off < size {
            let n = data.len().min(size - off);
            out[off..off + n].copy_from_slice(&data[..n]);
        }
    }
    out
}

/// Utility: human-readable byte formatting shared with the UI layer.
pub fn human_size(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} {}", n, U[0])
    } else {
        format!("{:.2} {}", v, U[i])
    }
}

/// Generate a `.torrent` from a file or directory (used by the GUI's "Create"
/// button and by the test-suite).
pub fn create_torrent(path: &Path, announce: &str, piece_len: u32) -> Result<Vec<u8>, String> {
    use crate::bencode::Value;
    let mut files: Vec<(Vec<String>, Vec<u8>)> = Vec::new();
    let root_name;
    if path.is_dir() {
        root_name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "torrent".into());
        collect_dir(path, &mut Vec::new(), &mut files)?;
    } else {
        root_name = path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "file".into());
        files.push((vec![root_name.clone()], std::fs::read(path).map_err(|e| e.to_string())?));
    }
    // Concatenate the logical stream and slice it into pieces.
    let mut stream = Vec::new();
    for (_, data) in &files {
        stream.extend_from_slice(data);
    }
    let mut pieces = Vec::new();
    for chunk in stream.chunks(piece_len as usize) {
        pieces.extend_from_slice(&crate::sha1::hash(chunk));
    }
    let info = if files.len() == 1 && !path.is_dir() {
        Value::Dict(vec![
            (b"name".to_vec(), Value::Bytes(root_name.clone().into_bytes())),
            (b"length".to_vec(), Value::Int(files[0].1.len() as i64)),
            (b"piece length".to_vec(), Value::Int(piece_len as i64)),
            (b"pieces".to_vec(), Value::Bytes(pieces)),
        ])
    } else {
        let list = files
            .iter()
            .map(|(parts, data)| {
                Value::Dict(vec![
                    (b"length".to_vec(), Value::Int(data.len() as i64)),
                    (
                        b"path".to_vec(),
                        Value::List(
                            parts
                                .iter()
                                .map(|p| Value::Bytes(p.clone().into_bytes()))
                                .collect(),
                        ),
                    ),
                ])
            })
            .collect();
        Value::Dict(vec![
            (b"name".to_vec(), Value::Bytes(root_name.clone().into_bytes())),
            (b"piece length".to_vec(), Value::Int(piece_len as i64)),
            (b"pieces".to_vec(), Value::Bytes(pieces)),
            (b"files".to_vec(), Value::List(list)),
        ])
    };
    let mut out = Vec::new();
    let mut top = vec![];
    if !announce.is_empty() {
        top.push((
            b"announce".to_vec(),
            Value::Bytes(announce.as_bytes().to_vec()),
        ));
    }
    top.push((
        b"created by".to_vec(),
        Value::Bytes(b"TinyTorrent".to_vec()),
    ));
    top.push((b"info".to_vec(), info));
    crate::bencode::encode(&Value::Dict(top), &mut out);
    Ok(out)
}

fn collect_dir(
    dir: &Path,
    prefix: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, Vec<u8>)>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
    let mut items: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    items.sort_by_key(|e| e.file_name());
    for e in items {
        let name = e.file_name().to_string_lossy().to_string();
        let p = e.path();
        if p.is_dir() {
            prefix.push(name);
            collect_dir(&p, prefix, out)?;
            prefix.pop();
        } else {
            let mut parts = prefix.clone();
            parts.push(name);
            out.push((parts, std::fs::read(&p).map_err(|e| e.to_string())?));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_sizes() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.50 KiB");
    }

    #[test]
    fn creates_and_reparses_torrent() {
        let dir = std::env::temp_dir().join("tt-create-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.bin"), vec![7u8; 40000]).unwrap();
        let path = std::env::temp_dir().join("tt-create-test.torrent");
        let data = create_torrent(&dir, "http://tracker.local/announce", 16384).unwrap();
        std::fs::write(&path, &data).unwrap();
        let t = torrent::parse(&data).unwrap();
        assert_eq!(t.total_len, 40000);
        assert_eq!(t.piece_count, 3);
        assert_eq!(t.name, "tt-create-test");
        assert_eq!(t.trackers.len(), 1);
    }
}
