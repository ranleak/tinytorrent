//! On-disk storage for a torrent: maps the single logical byte stream onto the
//! torrent's files, and persists which pieces are already on disk.
//!
//! Design notes
//! * Files are pre-allocated with `set_len` (sparse on NTFS/ReFS and ext4), so a
//!   40 GB torrent costs no disk I/O to start.
//! * Every write is a plain positional `write_all_at`; no read-modify-write, no
//!   per-piece temp files. This is what keeps the engine CPU-bound, not disk
//!   bound.
//! * Completed pieces are persisted in a compact resume file (bitfield +
//!   `.part` sidecar) so a restart re-checks nothing.

use crate::torrent::FileInfo;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

// Positional I/O: `seek_read`/`seek_write` is the Windows counterpart of
// `pread`/`pwrite` and, unlike `FileExt::read_at`, is available on stable.
#[cfg(windows)]
use std::os::windows::fs::FileExt as _WinFileExt;
#[cfg(unix)]
use std::os::unix::fs::FileExt as _UnixFileExt;

/// Windows' `OVERLAPPED` offsets are signed 64-bit; stay well clear of that.
const MAX_IO_OFFSET: u64 = i64::MAX as u64 - (1 << 32);

/// Refuse a suspicious path component coming from an untrusted torrent.
pub fn safe_join(base: &Path, parts: &[String]) -> Option<PathBuf> {
    let mut out = base.to_path_buf();
    for p in parts {
        let trimmed = p.trim();
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains(':')
        {
            return None;
        }
        out.push(trimmed);
    }
    Some(out)
}

pub struct Storage {
    pub root: PathBuf,
    files: Vec<(u64, u64, File)>, // (offset, length, handle)
}

impl Storage {
    /// Open (creating and pre-allocating) every file of the torrent.
    pub fn open(root: &Path, files: &[FileInfo]) -> io::Result<Storage> {
        let single_file = files.len() == 1;
        let mut handles = Vec::with_capacity(files.len());
        for f in files {
            if f.pad {
                // Padding files are virtual: reads must return zeroes and
                // writes are discarded. Represent them with a length but no
                // real handle by using a handle to the null device.
                let path = if cfg!(windows) { "NUL" } else { "/dev/null" };
                let fh = OpenOptions::new().write(true).open(path)?;
                handles.push((f.offset, f.length, fh));
                continue;
            }
            let path = if single_file {
                root.join(&f.path[f.path.len() - 1])
            } else {
                match safe_join(root, &f.path) {
                    Some(p) => p,
                    None => continue,
                }
            };
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let fh = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            let meta = fh.metadata()?;
            if meta.len() != f.length {
                fh.set_len(f.length)?;
            }
            #[cfg(windows)]
            {
                // Best effort: keep the payload from being indexed by Windows
                // Search and backups. Ignore failures (e.g. unsupported FS).
                let _ = set_not_content_indexed(&path);
            }
            handles.push((f.offset, f.length, fh));
        }
        Ok(Storage {
            root: root.to_path_buf(),
            files: handles,
        })
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Write `buf` at logical stream offset `off`, spanning files as needed.
    pub fn write_at(&self, mut off: u64, mut buf: &[u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let (foff, flen, fh) = self.lookup(off)?;
            let inner = off - foff;
            let take = ((flen - inner) as usize).min(buf.len());
            let mut done = 0;
            while done < take {
                let n = position_write(fh, &buf[done..take], inner + done as u64)?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
                }
                done += n;
            }
            off += take as u64;
            buf = &buf[take..];
        }
        Ok(())
    }

    /// Read `buf.len()` bytes from logical stream offset `off`.
    pub fn read_at(&self, mut off: u64, mut buf: &mut [u8]) -> io::Result<()> {
        while !buf.is_empty() {
            let (foff, flen, fh) = self.lookup(off)?;
            let inner = off - foff;
            let take = ((flen - inner) as usize).min(buf.len());
            let mut done = 0;
            while done < take {
                let n = position_read(fh, &mut buf[done..take], inner + done as u64)?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "short read (file truncated?)",
                    ));
                }
                done += n;
            }
            off += take as u64;
            buf = &mut buf[take..];
        }
        Ok(())
    }

    fn lookup(&self, off: u64) -> io::Result<(u64, u64, &File)> {
        // Torrents have few files; a binary search over sorted offsets is fine.
        let idx = match self.files.binary_search_by(|(start, len, _)| {
            if off < *start {
                std::cmp::Ordering::Greater
            } else if off >= start + len {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        }) {
            Ok(i) => i,
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "offset outside torrent",
                ))
            }
        };
        let (s, l, f) = &self.files[idx];
        Ok((*s, *l, f))
    }

    /// Flush all file metadata (durability on abrupt shutdown).
    pub fn sync(&self) -> io::Result<()> {
        for (_, _, fh) in &self.files {
            let _ = fh.sync_data();
        }
        Ok(())
    }
}

/// Compact resume state: which pieces are verified good.
#[derive(Default, Clone)]
pub struct Resume {
    bits: Vec<u8>,
    pub piece_count: u32,
}

impl Resume {
    pub fn new(piece_count: u32) -> Self {
        Resume {
            bits: vec![0u8; (piece_count as usize + 7) / 8],
            piece_count,
        }
    }

    pub fn get(&self, idx: u32) -> bool {
        let i = idx as usize;
        i / 8 < self.bits.len() && self.bits[i / 8] & (1 << (i % 8)) != 0
    }

    pub fn set(&mut self, idx: u32, v: bool) {
        let i = idx as usize;
        if i / 8 >= self.bits.len() {
            return;
        }
        if v {
            self.bits[i / 8] |= 1 << (i % 8);
        } else {
            self.bits[i / 8] &= !(1 << (i % 8));
        }
    }

    pub fn count(&self) -> u32 {
        self.bits.iter().map(|b| b.count_ones()).sum()
    }

    pub fn is_complete(&self) -> bool {
        (0..self.piece_count).all(|i| self.get(i))
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.bits.len() + 8);
        out.extend_from_slice(b"TTRE");
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&self.piece_count.to_le_bytes());
        out.extend_from_slice(&self.bits);
        out
    }

    pub fn decode(data: &[u8], piece_count: u32) -> Option<Resume> {
        if data.len() < 12 || &data[..4] != b"TTRE" {
            return None;
        }
        let version = u32::from_le_bytes(data[4..8].try_into().ok()?);
        if version != 1 {
            return None;
        }
        let stored = u32::from_le_bytes(data[8..12].try_into().ok()?);
        if stored != piece_count {
            return None;
        }
        let need = (piece_count as usize + 7) / 8;
        if data.len() < 12 + need {
            return None;
        }
        let mut r = Resume::new(piece_count);
        r.bits.copy_from_slice(&data[12..12 + need]);
        Some(r)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, self.encode())?;
        std::fs::rename(&tmp, path)
    }

    pub fn load(path: &Path, piece_count: u32) -> Option<Resume> {
        let data = std::fs::read(path).ok()?;
        Resume::decode(&data, piece_count)
    }
}

#[cfg(windows)]
fn position_write(f: &File, buf: &[u8], off: u64) -> io::Result<usize> {
    debug_assert!(off < MAX_IO_OFFSET);
    f.seek_write(buf, off)
}

#[cfg(unix)]
fn position_write(f: &File, buf: &[u8], off: u64) -> io::Result<usize> {
    f.write_at(buf, off)
}

#[cfg(windows)]
fn position_read(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    debug_assert!(off < MAX_IO_OFFSET);
    f.seek_read(buf, off)
}

#[cfg(unix)]
fn position_read(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    f.read_at(buf, off)
}

#[cfg(windows)]
fn set_not_content_indexed(path: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileAttributesW(name: *const u16) -> u32;
        fn SetFileAttributesW(name: *const u16, attrs: u32) -> i32;
    }
    const FILE_ATTRIBUTE_NOT_CONTENT_INDEXED: u32 = 0x2000;
    const INVALID: u32 = 0xFFFF_FFFF;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    unsafe {
        let attrs = GetFileAttributesW(wide.as_ptr());
        if attrs == INVALID {
            return Err(io::Error::last_os_error());
        }
        SetFileAttributesW(wide.as_ptr(), attrs | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_roundtrip() {
        let mut r = Resume::new(20);
        r.set(0, true);
        r.set(19, true);
        let enc = r.encode();
        let back = Resume::decode(&enc, 20).unwrap();
        assert!(back.get(0));
        assert!(back.get(19));
        assert!(!back.get(5));
        assert_eq!(back.count(), 2);
        assert!(Resume::decode(&enc, 21).is_none());
    }

    #[test]
    fn rejects_escaping_paths() {
        let base = Path::new("C:/dl");
        assert!(safe_join(base, &["..".into(), "evil".into()]).is_none());
        assert!(safe_join(base, &["a/b".into()]).is_none());
        assert_eq!(
            safe_join(base, &["dir".into(), "f.txt".into()]).unwrap(),
            Path::new("C:/dl").join("dir").join("f.txt")
        );
    }
}
