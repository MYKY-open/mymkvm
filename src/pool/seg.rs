//! Flat-mode segment store: append-only record files referenced by extent maps.
//!
//! A segment record is the same on-disk format as a live delta record v2 (see `delta.rs`):
//! `[magic u16][flags u16][start u64][len u32][comp_len u32][payload][checksum u64]`.
//! Records are written once (optionally zstd-compressed) and never rewritten; compaction
//! copies live records verbatim into fresh segment files.

use super::delta::{self, CSUM_LEN, FLAG_ZERO, FLAG_ZSTD, HDR_LEN_V2, REC_MAGIC_V2};
use crate::fsutil::pread_exact;
use std::collections::{HashMap, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

static SEG_SEQ: AtomicU64 = AtomicU64::new(0);

/// Unique segment id: time-based high bits + process counter low bits (no central allocator).
pub fn alloc_id() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEG_SEQ.fetch_add(1, Ordering::Relaxed) & 0x3ff;
    ((nanos & 0x003f_ffff_ffff_ffff) << 10) | seq
}

/// Decompressed-record cache budget (per store handle, shared by all NBD readers).
const REC_CACHE_BYTES: usize = 64 << 20;

#[derive(Default)]
struct RecCache {
    map: HashMap<(u64, u64), Arc<Vec<u8>>>,
    order: VecDeque<(u64, u64)>,
    bytes: usize,
}

/// Handle to a directory of segment files (clone is cheap; open file handles + decompressed
/// compressed records are cached).
#[derive(Clone)]
pub struct SegStore {
    root: PathBuf,
    open: Arc<Mutex<HashMap<u64, Arc<File>>>>,
    cache: Arc<Mutex<RecCache>>,
}

impl SegStore {
    pub fn new(root: impl Into<PathBuf>) -> SegStore {
        SegStore {
            root: root.into(),
            open: Arc::new(Mutex::new(HashMap::new())),
            cache: Arc::new(Mutex::new(RecCache::default())),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn path_for(&self, id: u64) -> PathBuf {
        self.root.join(format!("seg-{id:016x}.log"))
    }

    /// All segment files: (id, path, size).
    pub fn list(&self) -> Vec<(u64, PathBuf, u64)> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(&self.root) else { return out };
        for de in rd.flatten() {
            let name = de.file_name();
            let name = name.to_string_lossy().to_string();
            if let Some(rest) = name.strip_prefix("seg-").and_then(|s| s.strip_suffix(".log")) {
                if let Ok(id) = u64::from_str_radix(rest, 16) {
                    let size = fs::metadata(de.path()).map(|m| m.len()).unwrap_or(0);
                    out.push((id, de.path(), size));
                }
            }
        }
        out.sort_by_key(|(id, _, _)| *id);
        out
    }

    fn open_file(&self, id: u64) -> Result<Arc<File>, String> {
        let mut g = self.open.lock().unwrap();
        if let Some(f) = g.get(&id) {
            return Ok(f.clone());
        }
        let p = self.path_for(id);
        let f = File::open(&p).map_err(|e| format!("open segment {}: {e}", p.display()))?;
        let f = Arc::new(f);
        g.insert(id, f.clone());
        Ok(f)
    }

    /// Read a slice of a record's logical payload (`skip` bytes into the record).
    pub fn read_slice(&self, id: u64, rec_off: u64, skip: u64, dst: &mut [u8]) -> Result<(), String> {
        let f = self.open_file(id)?;
        let mut hdr = [0u8; HDR_LEN_V2];
        pread_exact(&f, rec_off, &mut hdr).map_err(|e| format!("seg {id} header: {e}"))?;
        let magic = u16::from_le_bytes(hdr[0..2].try_into().unwrap());
        if magic != REC_MAGIC_V2 {
            return Err(format!("seg {id} @{rec_off}: bad record magic"));
        }
        let flags = u16::from_le_bytes(hdr[2..4].try_into().unwrap());
        let len = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as u64;
        let comp_len = u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as u64;
        if flags & FLAG_ZERO != 0 {
            dst.fill(0);
            return Ok(());
        }
        if skip.saturating_add(dst.len() as u64) > len {
            return Err(format!("seg {id} @{rec_off}: slice [{skip}, +{}) beyond record len {len}", dst.len()));
        }
        let payload_off = rec_off + HDR_LEN_V2 as u64;
        if flags & FLAG_ZSTD == 0 {
            pread_exact(&f, payload_off + skip, dst).map_err(|e| format!("seg {id} read: {e}"))?;
            return Ok(());
        }
        // compressed record: check the decompressed-record cache first
        let key = (id, rec_off);
        let hit = self.cache.lock().unwrap().map.get(&key).cloned();
        let raw = match hit {
            Some(r) => r,
            None => {
                let mut comp = vec![0u8; comp_len as usize];
                pread_exact(&f, payload_off, &mut comp).map_err(|e| format!("seg {id} read payload: {e}"))?;
                let raw = Arc::new(
                    zstd::bulk::decompress(&comp, len as usize).map_err(|e| format!("seg {id} decompress: {e}"))?,
                );
                if raw.len() as u64 != len {
                    return Err(format!("seg {id}: decompressed len {} != {len}", raw.len()));
                }
                if raw.len() <= REC_CACHE_BYTES {
                    let mut g = self.cache.lock().unwrap();
                    if !g.map.contains_key(&key) {
                        while g.bytes + raw.len() > REC_CACHE_BYTES {
                            let Some(old) = g.order.pop_front() else { break };
                            if let Some(v) = g.map.remove(&old) {
                                g.bytes -= v.len();
                            }
                        }
                        g.bytes += raw.len();
                        g.order.push_back(key);
                        g.map.insert(key, raw.clone());
                    }
                }
                raw
            }
        };
        let s = skip as usize;
        dst.copy_from_slice(&raw[s..s + dst.len()]);
        Ok(())
    }

    /// On-disk span of the record starting at `rec_off` (header + payload + checksum).
    pub fn record_span(&self, id: u64, rec_off: u64) -> Result<u64, String> {
        let f = self.open_file(id)?;
        let mut hdr = [0u8; HDR_LEN_V2];
        pread_exact(&f, rec_off, &mut hdr).map_err(|e| format!("seg {id} header: {e}"))?;
        if u16::from_le_bytes(hdr[0..2].try_into().unwrap()) != REC_MAGIC_V2 {
            return Err(format!("seg {id} @{rec_off}: bad record magic"));
        }
        let flags = u16::from_le_bytes(hdr[2..4].try_into().unwrap());
        let comp_len = u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as u64;
        let payload = if flags & FLAG_ZERO != 0 { 0 } else { comp_len };
        Ok(HDR_LEN_V2 as u64 + payload + CSUM_LEN as u64)
    }

    /// Drop cached handles + decompressed records for a segment (after deleting it).
    pub fn forget(&self, id: u64) {
        self.open.lock().unwrap().remove(&id);
        let mut g = self.cache.lock().unwrap();
        let keys: Vec<(u64, u64)> = g.map.keys().filter(|(sid, _)| *sid == id).copied().collect();
        for k in keys {
            if let Some(v) = g.map.remove(&k) {
                g.bytes -= v.len();
            }
        }
        g.order.retain(|(sid, _)| *sid != id);
    }
}

/// Scan a segment file: `(rec_off, total_span, logical_len, zero)` per valid record; stops at
/// a torn tail. Also returns the byte offset up to which records parsed cleanly.
pub fn scan_records(path: &Path) -> io::Result<(Vec<(u64, u64, u64, bool)>, u64)> {
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut out = Vec::new();
    let mut off = 0u64;
    while off + (HDR_LEN_V2 + CSUM_LEN) as u64 <= len {
        let mut hdr = [0u8; HDR_LEN_V2];
        if pread_exact(&file, off, &mut hdr).is_err() {
            break;
        }
        if u16::from_le_bytes(hdr[0..2].try_into().unwrap()) != REC_MAGIC_V2 {
            break;
        }
        let flags = u16::from_le_bytes(hdr[2..4].try_into().unwrap());
        let llen = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as u64;
        let comp = if flags & FLAG_ZERO != 0 {
            0
        } else {
            u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as u64
        };
        let span = HDR_LEN_V2 as u64 + comp + CSUM_LEN as u64;
        if off + span > len {
            break;
        }
        out.push((off, span, llen, flags & FLAG_ZERO != 0));
        off += span;
    }
    Ok((out, off))
}

/// Append-only writer for flat-mode segment files (import / compaction).
pub struct SegWriter {
    id: u64,
    path: PathBuf,
    file: File,
    size: u64,
}

impl SegWriter {
    pub fn create(store: &SegStore) -> io::Result<SegWriter> {
        fs::create_dir_all(store.root())?;
        let id = alloc_id();
        let path = store.path_for(id);
        let file = OpenOptions::new().create(true).append(true).read(true).open(&path)?;
        Ok(SegWriter { id, path, file, size: 0 })
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Append a v2 data record; returns `(rec_off, comp_len_if_zstd_else_0)`.
    pub fn append(&mut self, start: u64, data: &[u8], compress: bool) -> io::Result<(u64, u32)> {
        let (payload, flags_extra) = if compress {
            delta::maybe_compress(data)
        } else {
            (std::borrow::Cow::Borrowed(data), 0)
        };
        let (rec_off, _poff, comp_len) = delta::append_v2_record(
            &mut self.file,
            &mut self.size,
            start,
            data.len() as u32,
            flags_extra,
            &payload,
        )?;
        let comp = if flags_extra & FLAG_ZSTD != 0 { comp_len } else { 0 };
        Ok((rec_off, comp))
    }

    pub fn append_zero(&mut self, start: u64, len: u64) -> io::Result<u64> {
        let len32 = len.min(u32::MAX as u64) as u32;
        let (rec_off, _, _) = delta::append_v2_record(&mut self.file, &mut self.size, start, len32, FLAG_ZERO, &[])?;
        Ok(rec_off)
    }

    /// Copy an already-encoded record's exact bytes (compaction).
    pub fn append_raw_bytes(&mut self, bytes: &[u8]) -> io::Result<u64> {
        let off = self.size;
        self.file.write_all(bytes)?;
        self.size += bytes.len() as u64;
        Ok(off)
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }
}
