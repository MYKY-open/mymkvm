//! Block map: fixed-size plaintext blocks (64 KiB) stored as content-addressed, zstd-compressed
//! objects. A map is just `block index -> object hash` for every non-zero block; blocks that are
//! absent read as zeros. No chunking, no delta logs, no segments: an object is written once,
//! referenced by as many disks/snapshots as share the same plaintext block, and GC simply
//! deletes objects no map references.

use super::cache::ChunkCache;
use super::object::{hash_of, Hash, ObjectStore};
use crate::fsutil;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

/// Plaintext block size stored in objects (64 KiB).
pub const BLOCK_BYTES: u64 = 64 * 1024;

const MAGIC: &[u8; 4] = b"MKMB";
const VERSION: u32 = 1;
const CSUM_LEN: usize = 8;

/// Object store view used to resolve block hashes to bytes.
pub struct Backing<'a> {
    pub objects: &'a ObjectStore,
}

/// Backwards-compatible alias.
pub type DiskMap = BlockMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockMap {
    /// Logical disk size in bytes.
    pub size: u64,
    /// `(block index, plaintext hash)`, strictly sorted by index; absent = zero block.
    pub blocks: Vec<(u64, Hash)>,
}

impl BlockMap {
    pub fn new(size: u64) -> BlockMap {
        BlockMap { size, blocks: Vec::new() }
    }

    pub fn block_len(&self, idx: u64) -> u64 {
        let start = idx.saturating_mul(BLOCK_BYTES);
        self.size.saturating_sub(start).min(BLOCK_BYTES)
    }

    pub fn block_count(&self) -> usize {
        self.blocks.len()
    }

    /// Hash of block `idx` (None = zero/absent).
    pub fn get(&self, idx: u64) -> Option<Hash> {
        self.blocks.binary_search_by_key(&idx, |&(i, _)| i).ok().map(|p| self.blocks[p].1)
    }

    /// Set or clear a block. Keeps `blocks` sorted; O(n) shift on insert/remove (commits batch).
    pub fn set(&mut self, idx: u64, h: Option<Hash>) {
        match (self.blocks.binary_search_by_key(&idx, |&(i, _)| i), h) {
            (Ok(p), Some(h)) => self.blocks[p].1 = h,
            (Ok(p), None) => {
                self.blocks.remove(p);
            }
            (Err(p), Some(h)) => self.blocks.insert(p, (idx, h)),
            (Err(_), None) => {}
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        let nb = self.size.div_ceil(BLOCK_BYTES);
        let mut prev: Option<u64> = None;
        for &(idx, _) in &self.blocks {
            if idx >= nb {
                return Err(format!("block index {idx} beyond disk size ({} blocks)", nb));
            }
            if let Some(p) = prev {
                if idx <= p {
                    return Err(format!("block indices not strictly sorted ({p} then {idx})"));
                }
            }
            prev = Some(idx);
        }
        Ok(())
    }

    pub fn referenced_hashes(&self, set: &mut HashSet<Hash>) {
        for &(_, h) in &self.blocks {
            set.insert(h);
        }
    }

    /// Read logical bytes `[off, off+buf.len())`; missing blocks read as zeros.
    fn read_inner(&self, bk: &Backing, cache: Option<&ChunkCache>, off: u64, buf: &mut [u8]) -> Result<(), String> {
        let end = off.checked_add(buf.len() as u64).ok_or("read offset overflow")?;
        if end > self.size {
            return Err(format!("read [{off}, {end}) beyond disk size {}", self.size));
        }
        let mut pos = off;
        let mut done = 0usize;
        while pos < end {
            let idx = pos / BLOCK_BYTES;
            let block_start = idx * BLOCK_BYTES;
            let blen = self.block_len(idx);
            let in_block = (pos - block_start) as usize;
            let n = ((block_start + blen) - pos).min(end - pos) as usize;
            match self.get(idx) {
                None => buf[done..done + n].fill(0),
                Some(h) => {
                    let block = fetch_block(bk.objects, cache, &h)
                        .map_err(|e| format!("block {idx} ({}): {e}", super::object::hex(&h)))?;
                    if block.len() as u64 != blen {
                        return Err(format!("block {idx}: stored len {} != expected {blen}", block.len()));
                    }
                    buf[done..done + n].copy_from_slice(&block[in_block..in_block + n]);
                }
            }
            pos += n as u64;
            done += n;
        }
        Ok(())
    }

    /// Read using the object store directly (uncached; offline paths: trim, export).
    pub fn read(&self, bk: &Backing, off: u64, buf: &mut [u8]) -> Result<(), String> {
        self.read_inner(bk, None, off, buf)
    }

    /// Read through the decompressed-block LRU cache (NBD path).
    pub fn read_cached(&self, bk: &Backing, cache: &ChunkCache, off: u64, buf: &mut [u8]) -> Result<(), String> {
        self.read_inner(bk, Some(cache), off, buf)
    }

    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(28 + self.blocks.len() * 40 + CSUM_LEN);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&BLOCK_BYTES.to_le_bytes());
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&(self.blocks.len() as u64).to_le_bytes());
        for (idx, h) in &self.blocks {
            out.extend_from_slice(&idx.to_le_bytes());
            out.extend_from_slice(h);
        }
        let c = u64::from_le_bytes(blake3::hash(&out).as_bytes()[..8].try_into().unwrap());
        out.extend_from_slice(&c.to_le_bytes());
        out
    }

    pub fn deserialize(bytes: &[u8]) -> Result<BlockMap, String> {
        if bytes.len() < 28 + CSUM_LEN || &bytes[0..4] != MAGIC {
            return Err("not a block map (bad magic/short)".into());
        }
        let ver = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        if ver != VERSION {
            return Err(format!("unsupported block map version {ver}"));
        }
        let body_end = bytes.len() - CSUM_LEN;
        let want = u64::from_le_bytes(bytes[body_end..].try_into().unwrap());
        let got = u64::from_le_bytes(blake3::hash(&bytes[..body_end]).as_bytes()[..8].try_into().unwrap());
        if want != got {
            return Err("block map checksum mismatch".into());
        }
        let bs = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        if bs != BLOCK_BYTES {
            return Err(format!("block map block size {bs} != {BLOCK_BYTES}"));
        }
        let size = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let count = u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize;
        if bytes.len() < 32 + count * 40 + CSUM_LEN {
            return Err("block map truncated".into());
        }
        // layout: magic(4) ver(4) block_bytes(8) size(8) count(8) = 32 bytes header
        let mut blocks = Vec::with_capacity(count);
        let mut p = 32;
        for _ in 0..count {
            let idx = u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap());
            let mut h = [0u8; 32];
            h.copy_from_slice(&bytes[p + 8..p + 40]);
            blocks.push((idx, h));
            p += 40;
        }
        if p != body_end {
            return Err("block map trailing bytes".into());
        }
        let m = BlockMap { size, blocks };
        m.validate()?;
        Ok(m)
    }

    pub fn write_file(&self, path: &Path) -> Result<(), String> {
        fsutil::atomic_write(path, &self.serialize()).map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn read_file(path: &Path) -> Result<BlockMap, String> {
        let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        BlockMap::deserialize(&bytes).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Fetch a full plaintext block object, optionally through the LRU cache.
pub fn fetch_block(objects: &ObjectStore, cache: Option<&ChunkCache>, hash: &Hash) -> Result<std::sync::Arc<Vec<u8>>, String> {
    match cache {
        Some(c) => c.get(objects, hash).map_err(|e| e.to_string()),
        None => objects.get(hash).map(std::sync::Arc::new).map_err(|e| e.to_string()),
    }
}

/// Hash of one plaintext block (helper for writers).
pub fn block_hash(data: &[u8]) -> Hash {
    hash_of(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(n: u8) -> Hash {
        [n; 32]
    }

    #[test]
    fn map_roundtrip_and_checksum() {
        let mut m = BlockMap::new(200 * 1024);
        assert_eq!(m.block_len(0), BLOCK_BYTES);
        assert_eq!(m.block_len(3), 200 * 1024 - 3 * BLOCK_BYTES);
        m.set(0, Some(h(1)));
        m.set(2, Some(h(2)));
        m.set(1, Some(h(3)));
        m.set(1, None);
        assert_eq!(m.blocks.len(), 2);
        assert_eq!(m.get(0), Some(h(1)));
        assert_eq!(m.get(1), None);
        let bytes = m.serialize();
        let back = BlockMap::deserialize(&bytes).unwrap();
        assert_eq!(m, back);
        // corrupt payload -> checksum error
        let mut bad = bytes.clone();
        bad[40] ^= 0xff;
        assert!(BlockMap::deserialize(&bad).unwrap_err().contains("checksum"));
        // validate rejects unsorted / out-of-range
        let mut badm = BlockMap::new(BLOCK_BYTES);
        badm.blocks = vec![(0, h(1)), (0, h(2))];
        assert!(badm.validate().is_err());
        badm.blocks = vec![(5, h(1))];
        assert!(badm.validate().is_err());
    }

    #[test]
    fn read_slices_across_blocks() {
        let d = std::env::temp_dir().join(format!("mymkvm-map-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let objs = ObjectStore::new(d.join("objects"));
        let mut m = BlockMap::new(3 * BLOCK_BYTES);
        let mut b0 = vec![0u8; BLOCK_BYTES as usize];
        b0[BLOCK_BYTES as usize - 4..].copy_from_slice(b"ABCD");
        let b1 = vec![0x77u8; BLOCK_BYTES as usize];
        m.set(0, Some(objs.put(&b0).unwrap()));
        m.set(1, Some(objs.put(&b1).unwrap()));
        // blocks: [b0][b1][zero]
        let bk = Backing { objects: &objs };
        let mut buf = vec![0u8; 16];
        m.read(&bk, BLOCK_BYTES - 4, &mut buf).unwrap();
        assert_eq!(&buf[..4], b"ABCD");
        assert!(buf[4..16].iter().all(|&b| b == 0x77), "crosses into block 1: {buf:?}");
        // partial last block
        let mut tail = vec![0u8; 8];
        m.read(&bk, 3 * BLOCK_BYTES - 8, &mut tail).unwrap();
        assert!(tail.iter().all(|&b| b == 0));
        // out of range
        assert!(m.read(&bk, 3 * BLOCK_BYTES - 2, &mut tail).is_err());
        let _ = fs::remove_dir_all(&d);
    }
}
