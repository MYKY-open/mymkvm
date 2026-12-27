//! Fold: replay delta segments into a new extent map (offline), plus guest disk resize
//! (grow = extend map; shrink = full repack, v1 contract).

use super::chunker::{Chunker, CdcParams};
use super::delta;
use super::map::{DiskMap, Extent};
use super::object::hash_of;
use super::Pool;
use crate::fsutil;
use std::io::Read;
use std::os::unix::fs::FileExt;

#[derive(Clone, Debug, Default)]
pub struct FoldReport {
    pub disks: Vec<DiskFoldReport>,
    pub new_objects: usize,
    pub bytes_rechunked: u64,
    pub torn_bytes: u64,
}

#[derive(Clone, Debug, Default)]
pub struct DiskFoldReport {
    pub disk: usize,
    pub records: u64,
    pub torn_bytes: u64,
    pub new_extents: usize,
    pub new_objects: usize,
    pub bytes_rechunked: u64,
    pub regions: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ResizeOutcome {
    Grown { from: u64, to: u64 },
    /// Shrink via full repack (v1 contract).
    Repacked { from: u64, to: u64, objects_written: usize },
}

const REPACK_BUF: usize = 1 << 20;

impl Pool {
    /// Fold every pool disk of a VM. Idempotent; no-op when no deltas exist.
    pub fn fold_vm(&self, vmid: &str) -> Result<FoldReport, String> {
        let meta = self.read_meta(vmid)?;
        let mut rep = FoldReport::default();
        for d in Pool::pool_disks(&meta) {
            if let Some(r) = self.fold_disk(vmid, d)? {
                rep.new_objects += r.new_objects;
                rep.bytes_rechunked += r.bytes_rechunked;
                rep.torn_bytes += r.torn_bytes;
                rep.disks.push(r);
            }
        }
        Ok(rep)
    }

    /// Fold one disk's delta segments into its map, then delete the segments.
    pub fn fold_disk(&self, vmid: &str, disk: usize) -> Result<Option<DiskFoldReport>, String> {
        let dir = self.vm_dir(vmid);
        let segs: Vec<_> = delta::list_segments(&dir, disk).into_iter().map(|(_, p)| p).collect();
        if segs.is_empty() {
            return Ok(None);
        }
        let map = self.load_map(vmid, disk)?;
        let (mut overlay, applied, torn) = delta::replay_files(&segs).map_err(|e| format!("replay deltas: {e}"))?;
        // clip records to disk bounds (defensive; NBD writes are bounds-checked)
        let size = map.size;
        let keys: Vec<u64> = overlay.entries.keys().copied().collect();
        for k in keys {
            if k >= size {
                overlay.entries.remove(&k);
            } else if let Some(e) = overlay.entries.get_mut(&k) {
                if k + e.len > size {
                    e.len = size - k;
                }
            }
        }
        let dirty = overlay.dirty_ranges();
        let regions = expand_regions(&map, dirty);

        let mut new_map = map.clone();
        let cdc = self.manifest.cdc;
        let mut rep = DiskFoldReport { disk, records: applied, torn_bytes: torn, regions: regions.len(), ..Default::default() };

        for &(a, b) in &regions {
            new_map.remove_range(a, b)?;
            let exts = self.encode_range(&map, Some(&overlay), cdc, a, b)?;
            rep.bytes_rechunked += b - a;
            rep.new_extents += exts.len();
            rep.new_objects += exts.len();
            for e in exts {
                new_map.insert_sorted(e);
            }
        }
        new_map.validate().map_err(|e| format!("folded map invalid: {e}"))?;
        // all new objects must be durable before the map that references them is committed
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        self.save_map(vmid, disk, &new_map)?;
        // committed: drop segments
        for (_, p) in delta::list_segments(&dir, disk) {
            let _ = std::fs::remove_file(&p);
        }
        let _ = fsutil::sync_dir(&dir);
        Ok(Some(rep))
    }

    /// Chunk logical range [a, b) (overlay-aware) and store objects. Returns new extents.
    /// Chunking/reading happens here; hashing, zstd and object writes run on a worker pool
    /// (objects are written without per-file fsync; the caller flushes once at commit).
    pub(crate) fn encode_range(
        &self,
        src: &DiskMap,
        overlay: Option<&delta::Overlay>,
        cdc: CdcParams,
        a: u64,
        b: u64,
    ) -> Result<Vec<Extent>, String> {
        if b <= a {
            return Ok(Vec::new());
        }
        let nthreads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 16);
        let (tx_job, rx_job) = std::sync::mpsc::channel::<(usize, Vec<u8>)>();
        let jobs = std::sync::Arc::new(std::sync::Mutex::new(rx_job));
        let (tx_res, rx_res) = std::sync::mpsc::channel::<Result<(usize, Option<super::object::Hash>), String>>();
        let mut workers = Vec::with_capacity(nthreads);
        for _ in 0..nthreads {
            let jobs = std::sync::Arc::clone(&jobs);
            let tx_res = tx_res.clone();
            let store = self.objects.clone();
            workers.push(std::thread::spawn(move || loop {
                let job = {
                    let g = jobs.lock().unwrap();
                    match g.recv() {
                        Ok(j) => j,
                        Err(_) => break,
                    }
                };
                let (idx, data) = job;
                let r = store.put_nosync(&data).map(|h| (idx, Some(h))).map_err(|e| e.to_string());
                if tx_res.send(r).is_err() {
                    break;
                }
            }));
        }
        drop(tx_res);

        let res: Result<Vec<Extent>, String> = (|| {
            let mut out: Vec<Extent> = Vec::new();
            let mut chunker = Chunker::new(cdc);
            let mut buf = vec![0u8; REPACK_BUF];
            let mut pos = a;
            let mut out_pos = a;
            // per batch: chunk lengths in order + job index (None = all-zero chunk)
            let mut order: Vec<(u64, Option<usize>)> = Vec::new();
            let mut njobs = 0usize;
            let dispatch = |chunks: Vec<Vec<u8>>, order: &mut Vec<(u64, Option<usize>)>, njobs: &mut usize| -> Result<(), String> {
                for c in chunks {
                    let len = c.len() as u64;
                    if crate::fsutil::all_zero(&c) {
                        order.push((len, None));
                    } else {
                        let idx = *njobs;
                        tx_job.send((idx, c)).map_err(|_| "object worker died".to_string())?;
                        *njobs += 1;
                        order.push((len, Some(idx)));
                    }
                }
                Ok(())
            };
            let collect = |order: &mut Vec<(u64, Option<usize>)>, njobs: &mut usize, out: &mut Vec<Extent>, out_pos: &mut u64| -> Result<(), String> {
                let mut hashes: Vec<Option<super::object::Hash>> = vec![None; *njobs];
                for _ in 0..*njobs {
                    match rx_res.recv() {
                        Ok(Ok((idx, h))) => {
                            if idx < hashes.len() {
                                hashes[idx] = h;
                            }
                        }
                        Ok(Err(e)) => return Err(e),
                        Err(_) => return Err("object worker died".into()),
                    }
                }
                for (len, job) in order.drain(..) {
                    if let Some(idx) = job {
                        if let Some(hash) = hashes[idx] {
                            out.push(Extent { start: *out_pos, len, hash });
                        }
                    }
                    *out_pos += len;
                }
                *njobs = 0;
                Ok(())
            };
            while pos < b {
                let n = ((b - pos) as usize).min(REPACK_BUF);
                delta::read_logical(src, &self.objects, overlay, pos, &mut buf[..n], None)?;
                let chunks = chunker.push(&buf[..n]);
                dispatch(chunks, &mut order, &mut njobs)?;
                collect(&mut order, &mut njobs, &mut out, &mut out_pos)?;
                pos += n as u64;
            }
            let chunks = chunker.finish();
            dispatch(chunks, &mut order, &mut njobs)?;
            collect(&mut order, &mut njobs, &mut out, &mut out_pos)?;
            Ok(out)
        })();
        drop(tx_job);
        for h in workers {
            let _ = h.join();
        }
        res
    }

    /// Grow or shrink a pool disk of a stopped VM.
    /// Grow = instant map extension. Shrink = full repack (v1 contract).
    pub fn resize_disk(&self, vmid: &str, disk: usize, new_size: u64) -> Result<ResizeOutcome, String> {
        self.fold_disk(vmid, disk)?;
        let map = self.load_map(vmid, disk)?;
        let old = map.size;
        if new_size == old {
            return Ok(ResizeOutcome::Grown { from: old, to: new_size });
        }
        if new_size == 0 {
            return Err("disk size must be > 0".into());
        }
        if new_size > old {
            let mut m = map;
            m.size = new_size;
            m.validate()?;
            self.save_map(vmid, disk, &m)?;
            return Ok(ResizeOutcome::Grown { from: old, to: new_size });
        }
        // shrink: full repack of [0, new_size)
        let cdc = self.manifest.cdc;
        let exts = self.encode_range(&map, None, cdc, 0, new_size)?;
        let mut nm = DiskMap::new(new_size);
        for e in &exts {
            nm.insert_sorted(*e);
        }
        nm.validate()?;
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        self.save_map(vmid, disk, &nm)?;
        Ok(ResizeOutcome::Repacked { from: old, to: new_size, objects_written: exts.len() })
    }

    /// Full repack of a disk (copy live content into fresh objects). Used by tests/GC shrink path.
    pub fn repack_disk(&self, vmid: &str, disk: usize) -> Result<usize, String> {
        self.fold_disk(vmid, disk)?;
        let map = self.load_map(vmid, disk)?;
        let cdc = self.manifest.cdc;
        let exts = self.encode_range(&map, None, cdc, 0, map.size)?;
        let mut nm = DiskMap::new(map.size);
        for e in &exts {
            nm.insert_sorted(*e);
        }
        nm.validate()?;
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        self.save_map(vmid, disk, &nm)?;
        Ok(exts.len())
    }

    /// Read coverage helper used by import: write a raw stream as a brand new map.
    pub(crate) fn import_stream<R: Read>(
        &self,
        vmid: &str,
        disk: usize,
        reader: &mut R,
        keep_size: u64,
    ) -> Result<(DiskMap, u64, usize), String> {
        let cdc = self.manifest.cdc;
        let mut chunker = Chunker::new(cdc);
        let mut buf = vec![0u8; REPACK_BUF];
        let mut pos = 0u64;
        let mut map = DiskMap::new(keep_size.max(1));
        let mut chunks_n = 0usize;
        loop {
            let n = reader.read(&mut buf).map_err(|e| format!("read image: {e}"))?;
            if n == 0 {
                break;
            }
            for c in chunker.push(&buf[..n]) {
                let len = c.len() as u64;
                chunks_n += 1;
                if !crate::fsutil::all_zero(&c) {
                    let hash = self.objects.put_nosync(&c).map_err(|e| e.to_string())?;
                    map.insert_sorted(Extent { start: pos, len, hash });
                }
                pos += len;
            }
        }
        for c in chunker.finish() {
            let len = c.len() as u64;
            chunks_n += 1;
            if !crate::fsutil::all_zero(&c) {
                let hash = self.objects.put_nosync(&c).map_err(|e| e.to_string())?;
                map.insert_sorted(Extent { start: pos, len, hash });
            }
            pos += len;
        }
        if pos > map.size {
            map.size = pos;
        }
        map.validate()?;
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        self.save_map(vmid, disk, &map)?;
        let _ = vmid;
        Ok((map, pos, chunks_n))
    }
}

/// Expand dirty ranges so every region boundary aligns with existing extent boundaries.
/// A region that partially covers an old extent swallows that extent whole (its non-dirty
/// bytes are re-chunked into new objects, the old object becomes dead until GC).
pub fn expand_regions(map: &DiskMap, dirty: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut regions = dirty;
    if regions.is_empty() {
        return regions;
    }
    loop {
        let mut changed = false;
        for e in &map.extents {
            let es = e.start;
            let ee = e.start + e.len;
            for r in regions.iter_mut() {
                if r.0 < ee && es < r.1 {
                    let ns = r.0.min(es);
                    let ne = r.1.max(ee);
                    if ns != r.0 || ne != r.1 {
                        *r = (ns, ne);
                        changed = true;
                    }
                }
            }
        }
        // merge overlapping or adjacent
        regions.sort_unstable();
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(regions.len());
        for r in regions.drain(..) {
            match merged.last_mut() {
                Some(l) if r.0 <= l.1 => l.1 = l.1.max(r.1),
                _ => merged.push(r),
            }
        }
        regions = merged;
        if !changed {
            return regions;
        }
    }
}

/// Streaming helper used by tests / export: read a logical range from a map.
pub fn read_map_range(map: &DiskMap, store: &super::object::ObjectStore, off: u64, buf: &mut [u8]) -> Result<(), String> {
    map.read(store, off, buf).map_err(|e| e.to_string())
}

/// Read a raw file fully (utility for tests).
pub fn read_at_exact(f: &std::fs::File, off: u64, buf: &mut [u8]) -> std::io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = f.read_at(&mut buf[done..], off + done as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "short read"));
        }
        done += n;
    }
    Ok(())
}

#[allow(dead_code)]
fn _hash_keepalive(b: &[u8]) -> super::object::Hash {
    hash_of(b)
}
