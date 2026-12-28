//! Per-disk extent map: logical byte range -> data source.
//! Sorted, non-overlapping extents. Gaps (no extent) read as zero; zeros are never stored.
//!
//! Two pool modes share this map:
//!   - "chunked": extents point at content-addressed objects (`ExtentRef::Obj(hash)`),
//!   - "flat":    extents point at records in append-only segment files
//!                (`ExtentRef::Seg { seg, off, skip }`, `skip` = byte offset inside the record).

use super::object::{hex, Hash, ObjectError, ObjectStore};
use super::seg::SegStore;
use std::collections::HashSet;
use std::path::Path;

pub const MAP_MAGIC: &[u8; 4] = b"MKMP";
/// v1 = content-addressed objects only (legacy); v2 = typed extents (obj or segment record).
pub const MAP_VERSION: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtentRef {
    /// Content-addressed chunk object (chunked mode).
    Obj(Hash),
    /// Record in a flat-mode segment file: `off` = record start, `skip` = byte offset of this
    /// extent's first byte inside the record's logical payload.
    Seg { seg: u64, off: u64, skip: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    /// Logical byte offset.
    pub start: u64,
    /// Logical byte length.
    pub len: u64,
    pub eref: ExtentRef,
}

impl Extent {
    pub fn obj(start: u64, len: u64, hash: Hash) -> Extent {
        Extent { start, len, eref: ExtentRef::Obj(hash) }
    }
    pub fn seg(start: u64, len: u64, seg: u64, off: u64, skip: u64) -> Extent {
        Extent { start, len, eref: ExtentRef::Seg { seg, off, skip } }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskMap {
    /// Logical disk size in bytes.
    pub size: u64,
    /// Sorted by `start`, non-overlapping, all inside [0, size).
    pub extents: Vec<Extent>,
}

/// Everything needed to resolve an extent to bytes.
#[derive(Clone, Copy)]
pub struct Backing<'a> {
    pub objects: &'a ObjectStore,
    pub segs: &'a SegStore,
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

    /// Insert an extent keeping the list sorted; caller guarantees no overlap.
    pub fn insert_sorted(&mut self, e: Extent) {
        let idx = self.extents.partition_point(|x| x.start < e.start);
        self.extents.insert(idx, e);
    }

    /// Remove all extents overlapping [start, end).
    /// Segment extents may be trimmed/split (they reference into a record with an explicit
    /// skip); object extents must be fully covered (callers pass chunk-aligned ranges).
    pub fn remove_range(&mut self, start: u64, end: u64) -> Result<(), String> {
        if end <= start {
            return Ok(());
        }
        let mut out = Vec::with_capacity(self.extents.len() + 2);
        for e in self.extents.drain(..) {
            let ee = e.start + e.len;
            if ee <= start || e.start >= end {
                out.push(e);
                continue;
            }
            match e.eref {
                ExtentRef::Obj(_) => {
                    if e.start < start || ee > end {
                        return Err(format!(
                            "remove_range [{start},{end}) cuts extent [{},{})",
                            e.start, ee
                        ));
                    }
                    // fully covered -> drop
                }
                ExtentRef::Seg { seg, off, skip } => {
                    if e.start < start {
                        out.push(Extent { start: e.start, len: start - e.start, eref: ExtentRef::Seg { seg, off, skip } });
                    }
                    if ee > end {
                        let cut = end - e.start;
                        out.push(Extent {
                            start: end,
                            len: ee - end,
                            eref: ExtentRef::Seg { seg, off, skip: skip + cut },
                        });
                    }
                }
            }
        }
        self.extents = out;
        Ok(())
    }

    /// Extents overlapping [start, end).
    pub fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = &Extent> {
        let idx = self.extents.partition_point(|e| e.start + e.len <= start);
        self.extents[idx..].iter().take_while(move |e| e.start < end)
    }

    /// Read logical bytes through the backing (objects and/or segments); gaps = zero.
    pub fn read(&self, b: &Backing, off: u64, buf: &mut [u8]) -> Result<(), MapError> {
        self.read_with(b, off, buf, None)
    }

    /// Like `read` but with an optional decompressed-chunk cache (chunked mode only).
    pub fn read_with(
        &self,
        b: &Backing,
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
            let dst = (ov_start - off) as usize..(ov_end - off) as usize;
            match e.eref {
                ExtentRef::Obj(hash) => {
                    let raw = match cache {
                        Some(c) => c.get(b.objects, &hash)?,
                        None => std::sync::Arc::new(b.objects.get(&hash)?),
                    };
                    if raw.len() as u64 != e.len {
                        return Err(MapError::Format(format!(
                            "extent len {} != object {} raw len {}",
                            e.len,
                            hex(&hash),
                            raw.len()
                        )));
                    }
                    let src = (ov_start - e.start) as usize..(ov_end - e.start) as usize;
                    buf[dst].copy_from_slice(&raw[src]);
                }
                ExtentRef::Seg { seg, off: rec_off, skip } => {
                    let rec_pos = skip + (ov_start - e.start);
                    b.segs
                        .read_slice(seg, rec_off, rec_pos, &mut buf[dst])
                        .map_err(MapError::Format)?;
                }
            }
        }
        Ok(())
    }

    /// Object hashes referenced by this map (chunked mode).
    pub fn referenced_hashes(&self, set: &mut HashSet<Hash>) {
        for e in &self.extents {
            if let ExtentRef::Obj(h) = e.eref {
                set.insert(h);
            }
        }
    }

    // ---------- serialization ----------

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(24 + self.extents.len() * 49);
        out.extend_from_slice(MAP_MAGIC);
        out.push(MAP_VERSION);
        out.extend_from_slice(&[0u8; 3]);
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&(self.extents.len() as u64).to_le_bytes());
        for e in &self.extents {
            out.extend_from_slice(&e.start.to_le_bytes());
            out.extend_from_slice(&e.len.to_le_bytes());
            match e.eref {
                ExtentRef::Obj(h) => {
                    out.push(0);
                    out.extend_from_slice(&h);
                }
                ExtentRef::Seg { seg, off, skip } => {
                    out.push(1);
                    out.extend_from_slice(&seg.to_le_bytes());
                    out.extend_from_slice(&off.to_le_bytes());
                    out.extend_from_slice(&skip.to_le_bytes());
                }
            }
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
        let version = bytes[4];
        let size = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let count = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        let mut extents = Vec::with_capacity(count);
        if version == 1 {
            let need = 24usize.checked_add(count.checked_mul(48).ok_or("map count overflow")?).ok_or("map size overflow")?;
            if bytes.len() != need {
                return Err(format!("map length {} != expected {need}", bytes.len()));
            }
            for i in 0..count {
                let off = 24 + i * 48;
                let start = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                let len = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&bytes[off + 16..off + 48]);
                extents.push(Extent { start, len, eref: ExtentRef::Obj(hash) });
            }
        } else if version == 2 {
            let mut off = 24usize;
            for _ in 0..count {
                if off + 17 > bytes.len() {
                    return Err("map v2 truncated".into());
                }
                let start = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                let len = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                let kind = bytes[off + 16];
                off += 17;
                let eref = match kind {
                    0 => {
                        if off + 32 > bytes.len() {
                            return Err("map v2 truncated (hash)".into());
                        }
                        let mut h = [0u8; 32];
                        h.copy_from_slice(&bytes[off..off + 32]);
                        off += 32;
                        ExtentRef::Obj(h)
                    }
                    1 => {
                        if off + 24 > bytes.len() {
                            return Err("map v2 truncated (seg)".into());
                        }
                        let seg = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
                        let roff = u64::from_le_bytes(bytes[off + 8..off + 16].try_into().unwrap());
                        let skip = u64::from_le_bytes(bytes[off + 16..off + 24].try_into().unwrap());
                        off += 24;
                        ExtentRef::Seg { seg, off: roff, skip }
                    }
                    other => return Err(format!("map v2 unknown extent kind {other}")),
                };
                extents.push(Extent { start, len, eref });
            }
            if off != bytes.len() {
                return Err(format!("map v2 trailing bytes ({} left)", bytes.len() - off));
            }
        } else {
            return Err(format!("unsupported map version {version}"));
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

    fn store(name: &str) -> (ObjectStore, SegStore, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("mymkvm-map-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        (ObjectStore::new(&d), SegStore::new(&d), d)
    }

    #[test]
    fn encode_decode_roundtrip() {
        let mut m = DiskMap::new(1024 * 1024);
        m.insert_sorted(Extent::obj(0, 4096, [1u8; 32]));
        m.insert_sorted(Extent::obj(8192, 100, [2u8; 32]));
        m.insert_sorted(Extent::seg(20000, 500, 7, 1234, 0));
        let b = m.encode();
        let back = DiskMap::decode(&b).unwrap();
        assert_eq!(m, back);
    }

    #[test]
    fn decode_v1_map_still_works() {
        // legacy v1 bytes: magic, ver 1, size 4096, count 1, start 0, len 32, hash [3;32]
        let mut b = Vec::new();
        b.extend_from_slice(MAP_MAGIC);
        b.push(1);
        b.extend_from_slice(&[0u8; 3]);
        b.extend_from_slice(&4096u64.to_le_bytes());
        b.extend_from_slice(&1u64.to_le_bytes());
        b.extend_from_slice(&0u64.to_le_bytes());
        b.extend_from_slice(&32u64.to_le_bytes());
        b.extend_from_slice(&[3u8; 32]);
        let m = DiskMap::decode(&b).unwrap();
        assert_eq!(m.extents, vec![Extent::obj(0, 32, [3u8; 32])]);
    }

    #[test]
    fn read_sparse_with_gaps_and_partial() {
        let (s, segs, d) = store("sparse");
        let a = b"AAAA".repeat(1024); // 4096
        let ha = s.put(&a).unwrap();
        let b = vec![0x55u8; 1000];
        let hb = s.put(&b).unwrap();
        let mut m = DiskMap::new(64 * 1024);
        m.insert_sorted(Extent::obj(4096, 4096, ha));
        m.insert_sorted(Extent::obj(20_000, 1000, hb));
        let bk = Backing { objects: &s, segs: &segs };

        let mut buf = vec![0xFFu8; 32_000];
        m.read(&bk, 0, &mut buf).unwrap();
        assert!(buf[..4096].iter().all(|&x| x == 0));
        assert_eq!(&buf[4096..8192], &a[..]);
        assert!(buf[8192..20_000].iter().all(|&x| x == 0));
        assert_eq!(&buf[20_000..21_000], &b[..]);
        assert!(buf[21_000..].iter().all(|&x| x == 0));

        // partial into middle of extent
        let mut small = [0u8; 10];
        m.read(&bk, 4100, &mut small).unwrap();
        assert_eq!(&small[..], &a[4..14]);

        // out of range
        let mut big = vec![0u8; 64 * 1024];
        assert!(matches!(m.read(&bk, 1, &mut big), Err(MapError::OutOfRange { .. })));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn seg_extents_trim_and_split_with_skip() {
        // record logical content "0123456789" stored in a segment
        let d = std::env::temp_dir().join(format!("mymkvm-map-seg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let segs = SegStore::new(&d);
        let objdir = d.join("obj");
        let objects = ObjectStore::new(&objdir);
        let mut w = super::super::seg::SegWriter::create(&segs).unwrap();
        let (sid, rec_off) = &{
            let (off, _comp) = w.append(0, b"0123456789", false).unwrap();
            (w.id(), off)
        };
        w.sync().unwrap();
        let (sid, rec_off) = (*sid, *rec_off);

        let mut m = DiskMap::new(64);
        m.insert_sorted(Extent::seg(0, 10, sid, rec_off, 0));
        // remove the middle bytes 3..7 -> split into [0,3) skip 0 and [7,10) skip 7
        m.remove_range(3, 7).unwrap();
        m.validate().unwrap();
        assert_eq!(m.extents.len(), 2);
        let bk = Backing { objects: &objects, segs: &segs };
        let mut buf = [0u8; 10];
        m.read(&bk, 0, &mut buf).unwrap();
        assert_eq!(&buf[..3], b"012");
        assert!(buf[3..7].iter().all(|&x| x == 0));
        assert_eq!(&buf[7..], b"789");
        // object extents still refuse partial removal
        let mut om = DiskMap::new(64);
        om.insert_sorted(Extent::obj(0, 10, [9u8; 32]));
        assert!(om.remove_range(3, 7).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn validation_rejects_overlap() {
        let mut m = DiskMap::new(10000);
        m.insert_sorted(Extent::obj(100, 200, [0; 32]));
        m.insert_sorted(Extent::obj(200, 200, [0; 32]));
        assert!(m.validate().is_err());
    }

    #[test]
    fn remove_range_requires_full_cover() {
        let mut m = DiskMap::new(10000);
        m.insert_sorted(Extent::obj(0, 100, [0; 32]));
        m.insert_sorted(Extent::obj(100, 100, [0; 32]));
        m.remove_range(0, 100).unwrap();
        assert_eq!(m.extents.len(), 1);
        assert!(m.remove_range(0, 150).is_err());
    }
}
