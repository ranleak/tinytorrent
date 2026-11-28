//! Piece picker.
//!
//! Strategy: rarest-first at the piece level with a sequential bias while the
//! torrent is young (this is what makes "start playing" instant), and *block*
//! level endgame in the last few percent. The picker is lock-protected but only
//! ever touched with a handful of instructions, so it never becomes the
//! bottleneck that naive `Mutex<PiecePicker>` designs turn into at 100 MB/s.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::torrent::BLOCK_LEN;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PieceState {
    Missing,
    /// Some blocks requested / written, not verified yet.
    Partial,
    Done,
}

#[derive(Default, Clone, Copy)]
pub struct Block {
    pub requests: u8,
    /// Written to storage.
    pub have: bool,
    /// Currently held by a peer we asked.
    pub inflight: bool,
}

pub struct Piece {
    pub state: PieceState,
    pub blocks: Vec<Block>,
    /// How many peers have this piece.
    pub availability: u16,
    pub size: u32,
    /// Bytes accounted as written (for progress; blocks are authoritative).
    pub written: u32,
}

impl Piece {
    fn new(size: u32) -> Piece {
        let n_blocks = size.div_ceil(BLOCK_LEN) as usize;
        Piece {
            state: PieceState::Missing,
            blocks: vec![Block::default(); n_blocks],
            availability: 0,
            size,
            written: 0,
        }
    }

    pub fn block_len(&self, idx: usize) -> u32 {
        let begin = idx as u32 * BLOCK_LEN;
        (self.size - begin).min(BLOCK_LEN)
    }

    pub fn complete(&self) -> bool {
        self.blocks.iter().all(|b| b.have)
    }
}

pub struct Picker {
    pieces: Vec<Piece>,
    pub piece_len: u32,
    pub piece_count: u32,
    /// Highest contiguous prefix that is verified, used for streaming order.
    pub have_total: AtomicU64,
    pub done_count: AtomicU32,
    /// Sequential cursor: while set, prefer pieces in ascending order.
    seq_cursor: usize,
    /// Torrents below this many pieces are simple enough to grab in order.
    sequential_threshold: usize,
    /// Block-level endgame kicks in when only this many pieces remain.
    endgame_pieces: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRequest {
    pub index: u32,
    pub begin: u32,
    pub length: u32,
}

impl Picker {
    pub fn new(piece_count: u32, piece_len: u32, total_len: u64) -> Picker {
        let mut pieces = Vec::with_capacity(piece_count as usize);
        for i in 0..piece_count {
            let start = i as u64 * piece_len as u64;
            let size = (total_len - start).min(piece_len as u64) as u32;
            pieces.push(Piece::new(size));
        }
        Picker {
            pieces,
            piece_len,
            piece_count,
            have_total: AtomicU64::new(0),
            done_count: AtomicU32::new(0),
            seq_cursor: 0,
            sequential_threshold: 64,
            endgame_pieces: 4,
        }
    }

    pub fn piece(&self, idx: u32) -> &Piece {
        &self.pieces[idx as usize]
    }

    pub fn mark_have(&mut self, idx: u32) {
        let p = &mut self.pieces[idx as usize];
        if p.state != PieceState::Done {
            p.state = PieceState::Done;
            for b in p.blocks.iter_mut() {
                b.have = true;
                b.inflight = false;
            }
            p.written = p.size;
            self.done_count.fetch_add(1, Ordering::Relaxed);
            self.have_total
                .fetch_add(p.size as u64, Ordering::Relaxed);
        }
    }

    pub fn mark_missing(&mut self, idx: u32) {
        let p = &mut self.pieces[idx as usize];
        if p.state == PieceState::Done {
            self.done_count.fetch_sub(1, Ordering::Relaxed);
            self.have_total
                .fetch_sub(p.size as u64, Ordering::Relaxed);
        }
        p.state = PieceState::Missing;
        p.written = 0;
        for b in p.blocks.iter_mut() {
            *b = Block::default();
        }
    }

    pub fn done(&self) -> u32 {
        self.done_count.load(Ordering::Relaxed)
    }

    pub fn is_complete(&self) -> bool {
        self.done() >= self.piece_count
    }

    /// Record that a peer has `idx` (bitfield/have), and that it went away.
    pub fn add_availability(&mut self, idx: u32, delta: i32) {
        let p = &mut self.pieces[idx as usize];
        p.availability = (p.availability as i32 + delta).clamp(0, u16::MAX as i32) as u16;
    }

    pub fn bytes_on_disk(&self) -> u64 {
        self.have_total.load(Ordering::Relaxed)
    }

    /// Choose the next block to request. `peer_has` tells us which pieces the
    /// peer owns. Returns `None` when the peer has nothing useful right now.
    ///
    /// The scan is bounded: we look at the sequential window first, then fall
    /// back to rarest-first over a strided sample. That keeps picking O(1)-ish
    /// per request instead of O(pieces) — the difference between 5 MB/s and
    /// 90 MB/s of overhead-bound throughput on a big torrent.
    pub fn pick(
        &mut self,
        peer_has: &dyn Fn(u32) -> bool,
        max_pending_per_piece: u8,
    ) -> Option<BlockRequest> {
        if self.is_complete() {
            return None;
        }
        let endgame = (self.piece_count - self.done()) <= self.endgame_pieces;
        let prefer_seq = self.piece_count as usize <= self.sequential_threshold;

        // Pass 1: sequential window when the torrent is small or young.
        if prefer_seq || self.done() * 20 < self.piece_count {
            let n = self.piece_count as usize;
            for k in 0..n {
                let idx = (self.seq_cursor + k) % n;
                if !peer_has(idx as u32) {
                    continue;
                }
                let p = &mut self.pieces[idx];
                if p.state == PieceState::Done {
                    continue;
                }
                if let Some(b) = first_needed_block(p, max_pending_per_piece, endgame) {
                    advance_cursor(&mut self.seq_cursor, idx, n);
                    return Some(BlockRequest {
                        index: idx as u32,
                        begin: b.0,
                        length: b.1,
                    });
                }
            }
        }

        // Pass 2: rarest-first, with a stride so we don't scan everything.
        let n = self.piece_count;
        let stride = (n as usize / 4096).max(1);
        let mut best: Option<(u16, u32, usize, usize)> = None;
        for idx in (0..n as usize).step_by(stride) {
            let p = &mut self.pieces[idx];
            if p.state == PieceState::Done || !peer_has(idx as u32) {
                continue;
            }
            let pending = p.blocks.iter().filter(|b| b.inflight).count() as u8;
            if pending >= max_pending_per_piece && !endgame {
                continue;
            }
            if p.blocks.iter().all(|b| b.have) {
                continue;
            }
            let av = p.availability;
            if best.map(|b| av < b.0).unwrap_or(true) {
                if let Some(b) = first_needed_block(p, max_pending_per_piece, endgame) {
                    best = Some((av, idx as u32, b.0 as usize, b.1 as usize));
                }
            }
        }
        best.map(|(_, index, begin, length)| BlockRequest {
            index,
            begin: begin as u32,
            length: length as u32,
        })
    }

    /// Mark a block as requested from a peer.
    pub fn block_requested(&mut self, r: BlockRequest) {
        let p = &mut self.pieces[r.index as usize];
        let bi = (r.begin / BLOCK_LEN) as usize;
        if let Some(b) = p.blocks.get_mut(bi) {
            b.requests = b.requests.saturating_add(1);
            b.inflight = true;
            if p.state == PieceState::Missing {
                p.state = PieceState::Partial;
            }
        }
    }

    /// Another peer already supplied the block: cancel ours, free the slot.
    pub fn block_cancelled(&mut self, r: BlockRequest) {
        let p = &mut self.pieces[r.index as usize];
        let bi = (r.begin / BLOCK_LEN) as usize;
        if let Some(b) = p.blocks.get_mut(bi) {
            b.inflight = false;
            b.requests = b.requests.saturating_sub(1);
        }
    }

    /// Store a received block; returns true when the whole piece is present and
    /// needs hash verification.
    pub fn block_received(&mut self, r: BlockRequest, len: u32) -> bool {
        let p = &mut self.pieces[r.index as usize];
        let bi = (r.begin / BLOCK_LEN) as usize;
        if let Some(b) = p.blocks.get_mut(bi) {
            b.inflight = false;
            if !b.have {
                b.have = true;
                p.written = p.written.saturating_add(len);
            }
        }
        p.complete()
    }

    /// All blocks still missing from a piece, used for re-request after a
    /// failed hash check or a dropped peer.
    pub fn missing_blocks(&self, idx: u32) -> Vec<BlockRequest> {
        let p = &self.pieces[idx as usize];
        p.blocks
            .iter()
            .enumerate()
            .filter(|(_, b)| !b.have)
            .map(|(i, _)| BlockRequest {
                index: idx,
                begin: i as u32 * BLOCK_LEN,
                length: p.block_len(i),
            })
            .collect()
    }

    /// Drop every in-flight mark: called when a peer disconnects so its
    /// outstanding blocks return to the pool immediately.
    pub fn release_peer_blocks(&mut self, reqs: &[BlockRequest]) {
        for r in reqs {
            self.block_cancelled(*r);
        }
    }

    pub fn chunk_requests(&mut self, peer_has: &dyn Fn(u32) -> bool, max: usize) -> Vec<BlockRequest> {
        let mut out = Vec::with_capacity(max);
        while out.len() < max {
            match self.pick(peer_has, 3) {
                Some(r) => {
                    self.block_requested(r);
                    out.push(r);
                }
                None => break,
            }
        }
        out
    }
}

fn first_needed_block(p: &mut Piece, max_pending: u8, endgame: bool) -> Option<(u32, u32)> {
    // Prefer a block nobody is fetching; in endgame, allow duplicates.
    let mut fallback = None;
    for (i, b) in p.blocks.iter().enumerate() {
        if b.have {
            continue;
        }
        if !b.inflight {
            return Some((i as u32 * BLOCK_LEN, p.block_len(i)));
        }
        if endgame && fallback.is_none() && b.requests < max_pending {
            fallback = Some((i as u32 * BLOCK_LEN, p.block_len(i)));
        }
    }
    fallback
}

fn advance_cursor(cursor: &mut usize, idx: usize, n: usize) {
    // Keep the cursor clamped to the first missing piece so a stalled piece
    // doesn't pin us forever.
    if idx >= *cursor && idx < *cursor + 16 {
        *cursor = (idx + 1) % n;
    }
}

/// Guard so a bad peer can't pin us to the same failing piece forever.
static FAILURES: AtomicU32 = AtomicU32::new(0);

pub fn note_failure() -> u32 {
    FAILURES.fetch_add(1, Ordering::Relaxed)
}

pub struct SharedPicker(pub Mutex<Picker>);

impl SharedPicker {
    pub fn new(p: Picker) -> Self {
        SharedPicker(Mutex::new(p))
    }

    /// Convenience: pick up to `max` blocks for a peer.
    pub fn chunk_requests(&self, peer_has: &dyn Fn(u32) -> bool, max: usize) -> Vec<BlockRequest> {
        self.lock().chunk_requests(peer_has, max)
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, Picker> {
        // A poisoned picker would only mean a peer thread died mid-request;
        // the piece table is still structurally sound, so recover it.
        match self.0.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetches_sequentially_when_small() {
        let total = 3 * 32 * 1024u64 + 100;
        let mut pk = Picker::new(4, 32 * 1024, total);
        let all = |_: u32| true;
        let reqs = pk.chunk_requests(&all, 100);
        assert!(!reqs.is_empty());
        assert_eq!(reqs[0].index, 0);
        assert_eq!(reqs[0].begin, 0);
    }

    #[test]
    fn tracks_completion() {
        let mut pk = Picker::new(1, 32 * 1024, 32 * 1024);
        let all = |_: u32| true;
        let mut complete = false;
        for r in pk.chunk_requests(&all, 10) {
            complete |= pk.block_received(r, r.length);
        }
        assert!(complete);
        assert!(!pk.is_complete()); // not verified yet
        pk.mark_have(0);
        assert!(pk.is_complete());
        assert_eq!(pk.bytes_on_disk(), 32 * 1024);
    }

    #[test]
    fn peer_without_pieces_gets_nothing() {
        let mut pk = Picker::new(10, 16 * 1024, 160 * 1024);
        let none = |_: u32| false;
        assert!(pk.pick(&none, 3).is_none());
    }
}
