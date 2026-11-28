//! Minimal SHA-1 (RFC 3174). Torrent v1 piece hashes are SHA-1, so we need it
//! for verification as well as for `.torrent` info-hash computation.
//!
//! Written from scratch to keep the engine dependency-free: every kilobyte in
//! the installer is a design constraint for TinyTorrent.

const BLOCK: usize = 64;

#[derive(Clone)]
pub struct Sha1 {
    state: [u32; 5],
    len: u64,
    buf: [u8; BLOCK],
    used: usize,
}

impl Default for Sha1 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha1 {
    pub const fn new() -> Self {
        Sha1 {
            state: [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0],
            len: 0,
            buf: [0u8; BLOCK],
            used: 0,
        }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.len = self.len.wrapping_add(data.len() as u64);
        let mut rest = data;
        if self.used > 0 {
            let take = core::cmp::min(BLOCK - self.used, rest.len());
            self.buf[self.used..self.used + take].copy_from_slice(&rest[..take]);
            self.used += take;
            rest = &rest[take..];
            if self.used == BLOCK {
                let block = self.buf;
                self.compress(&block);
                self.used = 0;
            }
        }
        while rest.len() >= BLOCK {
            let mut block = [0u8; BLOCK];
            block.copy_from_slice(&rest[..BLOCK]);
            self.compress(&block);
            rest = &rest[BLOCK..];
        }
        if !rest.is_empty() {
            self.buf[..rest.len()].copy_from_slice(rest);
            self.used = rest.len();
        }
    }

    pub fn finish(mut self) -> [u8; 20] {
        let bitlen = self.len.wrapping_mul(8);
        let used = self.used;
        let mut tail = [0u8; BLOCK * 2];
        tail[..used].copy_from_slice(&self.buf[..used]);
        tail[used] = 0x80;
        let total = if used + 9 <= BLOCK { BLOCK } else { BLOCK * 2 };
        tail[total - 8..total].copy_from_slice(&bitlen.to_be_bytes());
        for chunk in 0..(total / BLOCK) {
            let mut block = [0u8; BLOCK];
            block.copy_from_slice(&tail[chunk * BLOCK..(chunk + 1) * BLOCK]);
            self.compress(&block);
        }
        let mut out = [0u8; 20];
        for (i, w) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_be_bytes());
        }
        out
    }

    fn compress(&mut self, block: &[u8; BLOCK]) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (
            self.state[0],
            self.state[1],
            self.state[2],
            self.state[3],
            self.state[4],
        );
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let tmp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = tmp;
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
    }
}

/// One-shot convenience helper.
pub fn hash(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(data);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(d: &[u8]) -> String {
        d.iter().map(|b| format!("{:02x}", b)).collect()
    }

    #[test]
    fn known_vectors() {
        assert_eq!(hex(&hash(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&hash(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&hash(b"The quick brown fox jumps over the lazy dog")),
            "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12"
        );
        let big = vec![0u8; 1_000_000];
        assert_eq!(hex(&hash(&big)), "bef3595266a65a2ff36b700a75e8ed95c68210b6");
        // Multi-part update must match one-shot.
        let mut h = Sha1::new();
        h.update(b"The quick brown ");
        h.update(b"fox jumps over the lazy dog");
        assert_eq!(hex(&h.finish()), "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12");
    }
}
