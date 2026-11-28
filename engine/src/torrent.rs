//! `.torrent` metainfo parsing: BEP 3 (v1), BEP 52 (v2 / hybrid) and
//! magnet URI parsing (BEP 9 / BEP 53).

use crate::bencode::{self, Value};
use crate::sha1::Sha1;

pub const BLOCK_LEN: u32 = 16 * 1024;

#[derive(Debug, Clone)]
pub struct FileInfo {
    /// Path components relative to the download directory.
    pub path: Vec<String>,
    pub length: u64,
    /// Offset inside the single concatenated torrent byte stream.
    pub offset: u64,
    /// Byte range of each piece that touches this file.
    pub first_piece: u32,
    pub last_piece: u32,
    pub pad: bool,
}

impl FileInfo {
    pub fn display_path(&self) -> String {
        self.path.join("/")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceKind {
    /// SHA-1, 20 bytes, used by v1 torrents.
    V1,
    /// SHA-256, 32 bytes, used by v2 torrents.
    V2,
}

#[derive(Debug, Clone)]
pub struct Torrent {
    pub name: String,
    /// Raw info dict bytes (used verbatim for the info-hash).
    pub info_bytes: Vec<u8>,
    pub info_hash_v1: Option<[u8; 20]>,
    pub info_hash_v2: Option<[u8; 32]>,
    pub piece_len: u32,
    pub piece_count: u32,
    pub hashes: Vec<u8>,
    pub piece_kind: PieceKind,
    pub files: Vec<FileInfo>,
    pub total_len: u64,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
    pub private: bool,
    pub creation_date: Option<i64>,
    pub comment: Option<String>,
}

impl Torrent {
    pub fn hash_len(&self) -> usize {
        if self.piece_kind == PieceKind::V2 {
            32
        } else {
            20
        }
    }

    pub fn piece_hash(&self, idx: u32) -> &[u8] {
        let hl = self.hash_len();
        let start = idx as usize * hl;
        &self.hashes[start..start + hl]
    }

    /// Size of piece `idx` in bytes (the final piece is usually short).
    pub fn piece_size(&self, idx: u32) -> u32 {
        let start = idx as u64 * self.piece_len as u64;
        (self.total_len - start).min(self.piece_len as u64) as u32
    }

    /// Byte offset of the first block inside the torrent stream.
    pub fn piece_offset(&self, idx: u32) -> u64 {
        idx as u64 * self.piece_len as u64
    }

    /// Display name of the root payload (single file or folder).
    pub fn root_name(&self) -> &str {
        &self.name
    }
}

fn sanitize_component(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.').to_string();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "_".to_string()
    } else {
        trimmed
    }
}

/// Decode a v1 `pieces` blob, handling padding files (BEP 47).
fn build_files_v1(root: &[Value], name: &str, piece_len: u32) -> Result<(Vec<FileInfo>, u64), bencode::Error> {
    let mut files = Vec::new();
    let mut offset = 0u64;

    for entry in root {
        let dict = entry.as_dict().ok_or("file entry must be a dict")?;
        let len = entry.get("length").and_then(|v| v.as_int()).unwrap_or(0) as u64;
        let attr = entry
            .get("attr")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let pad = attr.contains('p');
        let path: Vec<String> = entry
            .get("path")
            .and_then(|v| v.as_list())
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.as_str())
                    .map(sanitize_component)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let path = if path.is_empty() {
            vec![format!(".pad/{}", offset)]
        } else {
            path
        };
        let _ = dict;
        let first_piece = (offset / piece_len as u64) as u32;
        let last_piece = if len == 0 {
            first_piece
        } else {
            ((offset + len - 1) / piece_len as u64) as u32
        };
        files.push(FileInfo {
            path: if root.len() == 1 {
                // Single file torrent: name is the file name itself.
                vec![sanitize_component(name)]
            } else {
                path
            },
            length: len,
            offset,
            first_piece,
            last_piece,
            pad,
        });
        offset += len;
    }
    Ok((files, offset))
}

pub fn parse(data: &[u8]) -> Result<Torrent, bencode::Error> {
    let (root, _) = bencode::decode(data)?;
    if root.as_dict().is_none() {
        return Err("torrent root must be a dictionary".into());
    }
    let info = root.get("info").ok_or("missing info dictionary")?;

    // Locate the raw info span so the info-hash is exactly what the author wrote.
    let info_start = find_info_span(data)?;
    let info_bytes = data[info_start.0..info_start.1].to_vec();

    let name = info
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or("missing info.name")?
        .to_string();
    let v1_name = info
        .get("name.utf-8")
        .and_then(|v| v.as_str())
        .unwrap_or(&name)
        .to_string();

    let piece_len = info
        .get("piece length")
        .and_then(|v| v.as_int())
        .ok_or("missing info.piece length")? as u32;
    if piece_len == 0 {
        return Err("piece length must be positive".into());
    }

    let info_hash_v1;
    let mut info_hash_v2 = None;
    let mut hashes: Vec<u8> = Vec::new();

    let meta_version = info.get("meta version").and_then(|v| v.as_int());

    // Trackers, seeds, flags shared by every path below.
    let trackers = collect_trackers(&root);
    let web_seeds = collect_web_seeds(&root);
    let is_private = info.get("private").and_then(|v| v.as_int()) == Some(1);
    let creation_date = root.get("creation date").and_then(|v| v.as_int());
    let comment = root.get("comment").and_then(|v| v.as_str()).map(String::from);

    if meta_version == Some(2) {
        let f = info
            .get("file tree")
            .ok_or("v2 torrent missing info.file tree")?;
        info_hash_v2 = Some(crate::sha256::hash(&info_bytes));
        let mut flat = Vec::new();
        flatten_v2_tree(f, &mut Vec::new(), &mut flat);
        let (files, total) = build_files_v2(flat, &v1_name, piece_len)?;
        let piece_count = total.div_ceil(piece_len as u64) as u32;
        return Ok(Torrent {
            name,
            info_bytes,
            info_hash_v1: None,
            info_hash_v2,
            piece_len,
            piece_count,
            hashes: Vec::new(),
            piece_kind: PieceKind::V2,
            files,
            total_len: total,
            trackers,
            web_seeds,
            private: is_private,
            creation_date,
            comment,
        });
    }

    let pieces = info
        .get("pieces")
        .and_then(|v| v.as_bytes())
        .ok_or("missing info.pieces")?;
    hashes.extend_from_slice(pieces);
    let mut h = Sha1::new();
    h.update(&info_bytes);
    info_hash_v1 = Some(h.finish());

    // Hybrid torrents carry both; the v2 hash also applies.
    if info.get("file tree").is_some() {
        info_hash_v2 = Some(crate::sha256::hash(&info_bytes));
    }

    let (files, total_len) = if let Some(Value::List(entries)) = info.get("files") {
        build_files_v1(entries, &v1_name, piece_len)?
    } else {
        let len = info
            .get("length")
            .and_then(|v| v.as_int())
            .ok_or("missing info.length")? as u64;
        (
            vec![FileInfo {
                path: vec![sanitize_component(&v1_name)],
                length: len,
                offset: 0,
                first_piece: 0,
                last_piece: if len == 0 {
                    0
                } else {
                    ((len - 1) / piece_len as u64) as u32
                },
                pad: false,
            }],
            len,
        )
    };

    let piece_count = total_len.div_ceil(piece_len as u64) as u32;
    if hashes.len() < piece_count as usize * 20 {
        return Err(format!(
            "pieces blob holds {} hashes, torrent needs {}",
            hashes.len() / 20,
            piece_count
        )
        .into());
    }

    Ok(Torrent {
        name: v1_name,
        info_bytes,
        info_hash_v1,
        info_hash_v2,
        piece_len,
        piece_count,
        hashes,
        piece_kind: PieceKind::V1,
        files,
        total_len,
        trackers,
        web_seeds,
        private: is_private,
        creation_date,
        comment,
    })
}

fn find_info_span(data: &[u8]) -> Result<(usize, usize), bencode::Error> {
    // Walk the top-level dict keys so we find the literal `4:info` value span.
    let mut i = 0;
    if data.get(0) != Some(&b'd') {
        return Err("not a dictionary".into());
    }
    i += 1;
    while i < data.len() && data[i] != b'e' {
        let key_start = i;
        while i < data.len() && data[i].is_ascii_digit() {
            i += 1;
        }
        let key_len: usize = core::str::from_utf8(&data[key_start..i])
            .map_err(|_| "bad key")?
            .parse()
            .map_err(|_| bencode::Error::from("bad key length"))?;
        if data.get(i) != Some(&b':') {
            return Err("malformed dict key".into());
        }
        i += 1;
        let key = &data[i..i + key_len];
        i += key_len;
        let val_start = i;
        let (_, consumed) = bencode::decode(&data[val_start..])?;
        let val_end = val_start + consumed;
        if key == b"info" {
            return Ok((val_start, val_end));
        }
        i = val_end;
    }
    Err("missing info dictionary".into())
}

fn collect_trackers(root: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(announce) = root.get("announce").and_then(|v| v.as_str()) {
        out.push(announce.to_string());
    }
    if let Some(Value::List(tiers)) = root.get("announce-list") {
        for tier in tiers {
            if let Some(list) = tier.as_list() {
                for t in list {
                    if let Some(s) = t.as_str() {
                        if !out.iter().any(|x| x == s) {
                            out.push(s.to_string());
                        }
                    }
                }
            }
        }
    }
    out
}

fn collect_web_seeds(root: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::List(list)) = root.get("url-list") {
        for u in list {
            if let Some(s) = u.as_str() {
                out.push(s.to_string());
            }
        }
    } else if let Some(s) = root.get("url-list").and_then(|v| v.as_str()) {
        out.push(s.to_string());
    }
    out
}

// ---------------------------------------------------------------- v2 support

struct V2File {
    path: Vec<String>,
    length: u64,
}

fn flatten_v2_tree(node: &Value, prefix: &mut Vec<String>, out: &mut Vec<V2File>) {
    let Some(items) = node.as_dict() else { return };
    for (k, v) in items {
        let key = String::from_utf8_lossy(k).to_string();
        if key.is_empty() {
            // Leaf: this dict describes the file itself.
            if let Some(len) = v.get("length").and_then(|x| x.as_int()) {
                out.push(V2File {
                    path: prefix.iter().map(|s| sanitize_component(s)).collect(),
                    length: len as u64,
                });
            }
            continue;
        }
        prefix.push(key);
        flatten_v2_tree(v, prefix, out);
        prefix.pop();
    }
}

fn build_files_v2(
    files: Vec<V2File>,
    name: &str,
    piece_len: u32,
) -> Result<(Vec<FileInfo>, u64), bencode::Error> {
    let mut offset = 0u64;
    let single = files.len() == 1;
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let first_piece = (offset / piece_len as u64) as u32;
        let last_piece = if f.length == 0 {
            first_piece
        } else {
            ((offset + f.length - 1) / piece_len as u64) as u32
        };
        out.push(FileInfo {
            path: if single {
                vec![sanitize_component(name)]
            } else {
                f.path
            },
            length: f.length,
            offset,
            first_piece,
            last_piece,
            pad: false,
        });
        offset += f.length;
    }
    Ok((out, offset))
}

// ------------------------------------------------------------- magnet links

#[derive(Debug, Clone, Default)]
pub struct Magnet {
    pub info_hash_v1: Option<[u8; 20]>,
    pub info_hash_v2: Option<[u8; 32]>,
    pub name: Option<String>,
    pub trackers: Vec<String>,
    pub web_seeds: Vec<String>,
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn url_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => match (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 3;
                }
                _ => {
                    out.push(b[i]);
                    i += 1;
                }
            },
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.trim();
    if s.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    for i in 0..N {
        let h = hex_val(*s.as_bytes().get(i * 2)?)?;
        let l = hex_val(*s.as_bytes().get(i * 2 + 1)?)?;
        out[i] = h << 4 | l;
    }
    Some(out)
}

pub fn parse_magnet(uri: &str) -> Result<Magnet, String> {
    let rest = uri
        .strip_prefix("magnet:?")
        .ok_or_else(|| "not a magnet link".to_string())?;
    let mut m = Magnet::default();
    for pair in rest.split('&') {
        let (k, v) = match pair.split_once('=') {
            Some(kv) => kv,
            None => continue,
        };
        match k {
            "xt" => {
                let decoded = String::from_utf8_lossy(&url_decode(v)).to_string();
                if let Some(h) = decoded.strip_prefix("urn:btih:") {
                    if h.len() == 40 {
                        m.info_hash_v1 = parse_hex::<20>(h);
                    } else if h.len() == 32 {
                        // Base32 info-hash (BEP 9 allows it, rare but legal).
                        if let Some(raw) = base32_decode(h) {
                            let mut a = [0u8; 20];
                            a.copy_from_slice(&raw[..20]);
                            m.info_hash_v1 = Some(a);
                        }
                    }
                } else if let Some(h) = decoded.strip_prefix("urn:btmh:1220") {
                    m.info_hash_v2 = parse_hex::<32>(h);
                }
            }
            "dn" => {
                m.name = Some(String::from_utf8_lossy(&url_decode(v)).to_string());
            }
            "tr" => {
                let t = String::from_utf8_lossy(&url_decode(v)).to_string();
                if !m.trackers.contains(&t) {
                    m.trackers.push(t);
                }
            }
            "ws" => m
                .web_seeds
                .push(String::from_utf8_lossy(&url_decode(v)).to_string()),
            _ => {}
        }
    }
    if m.info_hash_v1.is_none() && m.info_hash_v2.is_none() {
        return Err("magnet link has no btih/btmh info-hash".into());
    }
    Ok(m)
}

fn base32_decode(s: &str) -> Option<Vec<u8>> {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = 0u32;
    let mut nbits = 0;
    let mut out = Vec::new();
    for c in s.bytes() {
        let c = c.to_ascii_uppercase();
        let v = ALPHA.iter().position(|&x| x == c)? as u32;
        bits = (bits << 5) | v;
        nbits += 5;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
            bits &= (1 << nbits) - 1;
        }
    }
    Some(out)
}

pub fn hex_info_hash(h: &[u8]) -> String {
    h.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magnet_parsing() {
        let m = parse_magnet(
            "magnet:?xt=urn:btih:c12fe1c06bba254a9dc9f519b335aa7c1367a88a&dn=Test+File&tr=http%3A%2F%2Ftracker.example%2Fannounce",
        )
        .unwrap();
        assert_eq!(
            hex_info_hash(&m.info_hash_v1.unwrap()),
            "c12fe1c06bba254a9dc9f519b335aa7c1367a88a"
        );
        assert_eq!(m.name.as_deref(), Some("Test File"));
        assert_eq!(m.trackers, vec!["http://tracker.example/announce"]);
    }

    #[test]
    fn sanitizes_paths() {
        assert_eq!(sanitize_component(".."), "_");
        assert_eq!(sanitize_component("a/b"), "a_b");
    }
}
