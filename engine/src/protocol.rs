//! BitTorrent peer wire protocol (BEP 3) with the pieces TinyTorrent needs:
//! handshake, bitfield/have, request/piece, extended metadata (BEP 10 + BEP 9),
//! PEX (BEP 11) and port messages (BEP 5 helper).

pub const PROTOCOL: &[u8] = b"\x13BitTorrent protocol";

pub const CHOKE: u8 = 0;
pub const UNCHOKE: u8 = 1;
pub const INTERESTED: u8 = 2;
pub const NOT_INTERESTED: u8 = 3;
pub const HAVE: u8 = 4;
pub const BITFIELD: u8 = 5;
pub const REQUEST: u8 = 6;
pub const PIECE: u8 = 7;
pub const CANCEL: u8 = 8;
pub const PORT: u8 = 9;
pub const EXTENDED: u8 = 20;

/// BEP 10 extension ids we advertise: 1 = ut_metadata (BEP 9), 2 = ut_pex.
pub const EXT_HANDSHAKE_ID: u8 = 0;
pub const EXT_UT_METADATA: u8 = 1;
pub const EXT_UT_PEX: u8 = 2;

pub const MAX_BLOCK: u32 = 64 * 1024;

#[derive(Debug)]
pub struct Handshake {
    pub reserved: [u8; 8],
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
}

impl Handshake {
    pub fn encode(&self) -> [u8; 68] {
        let mut out = [0u8; 68];
        out[..20].copy_from_slice(PROTOCOL);
        out[20..28].copy_from_slice(&self.reserved);
        out[28..48].copy_from_slice(&self.info_hash);
        out[48..68].copy_from_slice(&self.peer_id);
        out
    }

    pub fn supports_extended(&self) -> bool {
        self.reserved[5] & 0x10 != 0
    }

    pub fn supports_dht(&self) -> bool {
        self.reserved[7] & 0x01 != 0
    }

    /// Parse a 68-byte handshake. Returns `(handshake, protocol_ok)`; the caller
    /// decides whether a wrong-protocol peer is fatal.
    pub fn parse(buf: &[u8]) -> Option<Handshake> {
        if buf.len() < 68 || &buf[..20] != PROTOCOL {
            return None;
        }
        let mut reserved = [0u8; 8];
        reserved.copy_from_slice(&buf[20..28]);
        let mut info_hash = [0u8; 20];
        info_hash.copy_from_slice(&buf[28..48]);
        let mut peer_id = [0u8; 20];
        peer_id.copy_from_slice(&buf[48..68]);
        Some(Handshake {
            reserved,
            info_hash,
            peer_id,
        })
    }
}

/// Build a length-prefixed message.
pub fn frame(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.extend_from_slice(&((payload.len() + 1) as u32).to_be_bytes());
    out.push(id);
    out.extend_from_slice(payload);
    out
}

pub fn keepalive() -> [u8; 4] {
    [0, 0, 0, 0]
}

pub fn request(index: u32, begin: u32, length: u32) -> Vec<u8> {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&index.to_be_bytes());
    p[4..8].copy_from_slice(&begin.to_be_bytes());
    p[8..12].copy_from_slice(&length.to_be_bytes());
    frame(REQUEST, &p)
}

pub fn cancel(index: u32, begin: u32, length: u32) -> Vec<u8> {
    let mut p = [0u8; 12];
    p[0..4].copy_from_slice(&index.to_be_bytes());
    p[4..8].copy_from_slice(&begin.to_be_bytes());
    p[8..12].copy_from_slice(&length.to_be_bytes());
    frame(CANCEL, &p)
}

pub fn have(index: u32) -> Vec<u8> {
    frame(HAVE, &index.to_be_bytes())
}

pub fn extended(msg_id: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(1 + payload.len());
    body.push(msg_id);
    body.extend_from_slice(payload);
    frame(EXTENDED, &body)
}

/// BEP 10 extension handshake dictionary.
pub fn ext_handshake_payload(metadata_size_hint: Option<u32>) -> Vec<u8> {
    let mut d = Vec::new();
    d.extend_from_slice(b"d1:m");
    if let Some(size) = metadata_size_hint {
        // ut_metadata:1 to say we speak v1 of the metadata extension.
        let inner = format!("d8:ut_metadatai1e12:metadata_sizei{}ee", size);
        d.extend_from_slice(inner.as_bytes());
    } else {
        // We can't serve metadata, only request it.
        d.extend_from_slice(b"d8:ut_metadatai1ee");
    }
    d.extend_from_slice(b"1:p");
    d.extend_from_slice(b"e");
    d.extend_from_slice(b"1:v");
    let v = format!("{}:TinyTorrent", "TinyTorrent".len());
    d.extend_from_slice(v.as_bytes());
    d.extend_from_slice(b"4:reqqi1e");
    d.extend_from_slice(b"e");
    d
}

pub fn bitfield_bytes(piece_count: u32, have: impl Fn(u32) -> bool) -> Vec<u8> {
    let mut out = vec![0u8; (piece_count as usize + 7) / 8];
    for i in 0..piece_count {
        if have(i) {
            out[i as usize / 8] |= 128 >> (i % 8);
        }
    }
    out
}

pub fn bitfield_bit(field: &[u8], idx: u32) -> bool {
    let byte = idx as usize / 8;
    byte < field.len() && field[byte] & (128 >> (idx % 8)) != 0
}

pub fn bitfield_count(field: &[u8]) -> u32 {
    field.iter().map(|b| b.count_ones()).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshake_roundtrip() {
        let h = Handshake {
            reserved: [0, 0, 0, 0, 0, 0x10, 0, 1],
            info_hash: [7; 20],
            peer_id: *b"-TT0001-abcdefghijkl",
        };
        let buf = h.encode();
        let back = Handshake::parse(&buf).unwrap();
        assert_eq!(back.info_hash, [7; 20]);
        assert!(back.supports_extended());
        assert!(back.supports_dht());
    }

    #[test]
    fn bitfield_bits() {
        let f = bitfield_bytes(10, |i| i == 0 || i == 9);
        assert!(bitfield_bit(&f, 0));
        assert!(!bitfield_bit(&f, 1));
        assert!(bitfield_bit(&f, 9));
        assert_eq!(bitfield_count(&f), 2);
    }
}
