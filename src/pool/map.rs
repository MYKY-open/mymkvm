//! Per-disk extent map: logical byte range -> object id.
//! Sorted, non-overlapping extents. Gaps (no extent) read as zero; zeros are never stored.

use super::object::{hex, Hash, ObjectError, ObjectStore};
use std::collections::HashSet;
use std::path::Path;

pub const MAP_MAGIC: &[u8; 4] = b"MKMP";
pub const MAP_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    /// Logical byte offset.
    pub start: u64,
    /// Logical byte length (== plaintext length of the object).
    pub len: u64,
    pub hash: Hash,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskMap {
    /// Logical disk size in bytes.
    pub size: u64,
    /// Sorted by `start`, non-overlapping, all inside [0, size).
    pub extents: Vec<Extent>,
}

#[derive(Debug)]
pub enum MapError {
    Io(std::io::Error),
    Format(String),
    Object(ObjectError),
    OutOfRange { off: u64, len: u64, size: u64 },
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MapError::Io(e) => write!(f, "map io: {e}"),
            MapError::Format(s) => write!(f, "map format: {s}"),
            MapError::Object(e) => write!(f, "map object: {e}"),
            MapError::OutOfRange { off, len, size } => {
                write!(f, "read [{off}, +{len}) outside disk size {size}")
            }
        }
    }
}
impl std::error::Error for MapError {}
impl From<std::io::Error> for MapError {
    fn from(e: std::io::Error) -> Self {
        MapError::Io(e)
    }
}
impl From<ObjectError> for MapError {
    fn from(e: ObjectError) -> Self {
        MapError::Object(e)
    }
}

impl DiskMap {
    pub fn new(size: u64) -> DiskMap {
        DiskMap { size, extents: Vec::new() }
    }

    pub fn validate(&self) -> Result<(), String> {
        let mut last_end = 0u64;
        for (i, e) in self.extents.iter().enumerate() {
            if e.len == 0 {
                return Err(format!("extent {i} has zero len"));
            }
            if e.start < last_end {
                return Err(format!("extent {i} at {} overlaps previous (end {last_end})", e.start));
            }
            let end = e.start.checked_add(e.len).ok_or("extent overflow")?;
            if end > self.size {
                return Err(format!("extent {i} ends at {end} > size {}", self.size));
            }
            last_end = end;
        }
        Ok(())
    }

    /// Insert an extent keeping the list sorted; caller guarantees no overlap (use `insert_or_replace`).
    pub fn insert_sorted(&mut self, e: Extent) {
        let idx = self.extents.partition_point(|x| x.start < e.start);
        self.extents.insert(idx, e);
    }

    /// Remove all extents overlapping [start, end), clip any extent crossing the range
    /// (clipping is only meaningful when the clipped part keeps pointing at the same object —
    /// that is NOT true in general, so clipping is an error; callers pass chunk-aligned ranges).
    pub fn remove_range(&mut self, start: u64, end: u64) -> Result<(), String> {
        let mut out = Vec::with_capacity(self.extents.len());
        for e in self.extents.drain(..) {
            let ee = e.start + e.len;
            if ee <= start || e.start >= end {
                out.push(e);
                continue;
            }
            if e.start < start || ee > end {
                return Err(format!(
                    "remove_range [{start},{end}) cuts extent [{},{})",
                    e.start, ee
                ));
            }
            // fully covered -> drop
        }
        self.extents = out;
        Ok(())
    }

    /// Extents overlapping [start, end).
    pub fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = &Extent> {
        let idx = self.extents.partition_point(|e| e.start + e.len <= start);
        self.extents[idx..].iter().take_while(move |e| e.start < end)
    }

    /// Read logical bytes: extents from the object store, gaps = zero.
    pub fn read(&self, store: &ObjectStore, off: u64, buf: &mut [u8]) -> Result<(), MapError> {
        self.read_with(store, off, buf, None)
    }

    /// Like `read` but with an optional decompressed-chunk cache.
    pub fn read_with(
        &self,
        store: &ObjectStore,
        off: u64,
        buf: &mut [u8],
        cache: Option<&super::cache::ChunkCache>,
    ) -> Result<(), MapError> {
        let end = off.checked_add(buf.len() as u64).ok_or(MapError::OutOfRange { off, len: buf.len() as u64, size: self.size })?;
        if end > self.size {
            return Err(MapError::OutOfRange { off, len: buf.len() as u64, size: self.size });
        }
        buf.fill(0);
        if buf.is_empty() {
            return Ok(());
        }
        let idx = self.extents.partition_point(|e| e.start + e.len <= off);
        for e in &self.extents[idx..] {
            if e.start >= end {
                break;
            }
            let eend = e.start + e.len;
            let ov_start = off.max(e.start);
            let ov_end = end.min(eend);
            let raw = match cache {
                Some(c) => c.get(store, &e.hash)?,
                None => std::sync::Arc::new(store.get(&e.hash)?),
            };
            if raw.len() as u64 != e.len {
                return Err(MapError::Format(format!(
                    "extent len {} != object {} raw len {}",
                    e.len,
                    hex(&e.hash),
                    raw.len()
                )));
            }
            let src = (ov_start - e.start) as usize..(ov_end - e.start) as usize;
            let dst = (ov_start - off) as usize..(ov_end - off) as usize;
            buf[dst].copy_from_slice(&raw[src]);
        }
        Ok(())
    }

    pub fn referenced_hashes(&self, set: &mut HashSet<Hash>) {
        for e in &self.extents {
            set.insert(e.hash);
        }
    }

    // ---------- serialization ----------

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.extents.len() * 48);
        out.extend_from_slice(MAP_MAGIC);
        out.push(MAP_VERSION);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&(self.extents.len() as u64).to_le_bytes());
        for e in &self.extents {
            out.extend_from_slice(&e.start.to_le_bytes());
            out.extend_from_slice(&e.len.to_le_bytes());
            out.extend_from_slice(&e.hash);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<DiskMap, String> {
        if bytes.len() < 24 {
            return Err("map file too short".into());
        }
        if &bytes[0..4] != MAP_MAGIC {
            return Err("bad map magic".into());
        }
        if bytes[4] != MAP_VERSION {
            return Err(format!("unsupported map version {}", bytes[4]));
        }
        let size = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let count = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        let need = 24usize.checked_add(count.checked_mul(48).ok_or("map count overflow")?).ok_or("map size overflow")?;
        if bytes.len() != need {
            return Err(format!("map length {} != expected {need}", bytes.len()));
        }
        let mut extents = Vec::with_capacity(count);
        for i in 0..count {
            let off = 24 + i * 48;
            let start = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
            let len = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
            let mut hash = [0u8; 32];
            hash.copy_from_slice(&bytes[off + 16..off + 48]);
            extents.push(Extent { start, len, hash });
        }
        let m = DiskMap { size, extents };
        m.validate()?;
        Ok(m)
    }

    pub fn write_file(&self, path: &Path) -> Result<(), String> {
        crate::fsutil::atomic_write(path, &self.encode()).map_err(|e| e.to_string())
    }

    pub fn read_file(path: &Path) -> Result<DiskMap, String> {
        let b = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        DiskMap::decode(&b)
    }

    /// Debug dump helper.
    pub fn describe(&self) -> String {
        format!("size={} extents={}", self.size, self.extents.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(name: &str) -> (ObjectStore, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("mymkvm-map-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        (ObjectStore::new(&d), d)
    }

    #[test]
    fn encode_decode_roundtrip() {
        let mut m = DiskMap::new(1024 * 1024);
        m.insert_sorted(Extent { start: 0, len: 4096, hash: [1u8; 32] });
        m.insert_sorted(Extent { start: 8192, len: 100, hash: [2u8; 32] });
        let b = m.encode();
        let back = DiskMap::decode(&b).unwrap();
        assert_eq!(m, back);
    }

    #[test]
    fn read_sparse_with_gaps_and_partial() {
        let (s, d) = store("sparse");
        let a = b"AAAA".repeat(1024); // 4096
        let ha = s.put(&a).unwrap();
        let b = vec![0x55u8; 1000];
        let hb = s.put(&b).unwrap();
        let mut m = DiskMap::new(64 * 1024);
        m.insert_sorted(Extent { start: 4096, len: 4096, hash: ha });
        m.insert_sorted(Extent { start: 20_000, len: 1000, hash: hb });

        let mut buf = vec![0xFFu8; 32_000];
        m.read(&s, 0, &mut buf).unwrap();
        assert!(buf[..4096].iter().all(|&x| x == 0));
        assert_eq!(&buf[4096..8192], &a[..]);
        assert!(buf[8192..20_000].iter().all(|&x| x == 0));
        assert_eq!(&buf[20_000..21_000], &b[..]);
        assert!(buf[21_000..].iter().all(|&x| x == 0));

        // partial into middle of extent
        let mut small = [0u8; 10];
        m.read(&s, 4100, &mut small).unwrap();
        assert_eq!(&small[..], &a[4..14]);

        // out of range
        let mut big = vec![0u8; 64 * 1024];
        assert!(matches!(m.read(&s, 1, &mut big), Err(MapError::OutOfRange { .. })));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn validation_rejects_overlap() {
        let mut m = DiskMap::new(10000);
        m.insert_sorted(Extent { start: 100, len: 200, hash: [0; 32] });
        m.insert_sorted(Extent { start: 200, len: 200, hash: [0; 32] });
        assert!(m.validate().is_err());
    }

    #[test]
    fn remove_range_requires_full_cover() {
        let mut m = DiskMap::new(10000);
        m.insert_sorted(Extent { start: 0, len: 100, hash: [0; 32] });
        m.insert_sorted(Extent { start: 100, len: 100, hash: [0; 32] });
        m.remove_range(0, 100).unwrap();
        assert_eq!(m.extents.len(), 1);
        assert!(m.remove_range(0, 150).is_err());
    }
}
