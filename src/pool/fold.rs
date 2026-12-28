//! Fold: replay delta segments into a new extent map (offline), plus guest disk resize
//! (grow = extend map; shrink = full repack, v1 contract).

use super::chunker::{Chunker, CdcParams};
use super::delta;
use super::map::{DiskMap, Extent, ExtentRef};
use super::object::hash_of;
use super::seg;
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
    /// Fold every pool disk attached to a VM (deduplicated). Idempotent; no-op without deltas.
    pub fn fold_vm(&self, vmid: &str) -> Result<FoldReport, String> {
        let meta = self.read_meta(vmid)?;
        let mut rep = FoldReport::default();
        let mut seen = std::collections::HashSet::new();
        for d in Pool::pool_disks(&meta) {
            let id = self.vm_disk_id(&meta, d)?;
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(r) = self.fold_disk_id(&id)? {
                rep.new_objects += r.new_objects;
                rep.bytes_rechunked += r.bytes_rechunked;
                rep.torn_bytes += r.torn_bytes;
                rep.disks.push(r);
            }
        }
        Ok(rep)
    }

    /// Fold every pool disk in the pool (GC / offline maintenance).
    pub fn fold_all_disks(&self) -> Result<FoldReport, String> {
        let mut rep = FoldReport::default();
        for pd in self.list_disks() {
            if let Some(r) = self.fold_disk_id(&pd.id)? {
                rep.new_objects += r.new_objects;
                rep.bytes_rechunked += r.bytes_rechunked;
                rep.torn_bytes += r.torn_bytes;
                rep.disks.push(r);
            }
        }
        Ok(rep)
    }

    /// Fold the pool disk attached at (vmid, disk).
    pub fn fold_disk(&self, vmid: &str, disk: usize) -> Result<Option<DiskFoldReport>, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.fold_disk_id(&id)
    }

    /// Fold one pool disk's delta segments into its map, then delete the segments.
    /// Chunked mode re-chunks+compresses into objects; flat mode commits the delta records
    /// in place as segment files (no data rewrite, ~0 write amplification).
    pub fn fold_disk_id(&self, id: &str) -> Result<Option<DiskFoldReport>, String> {
        if self.is_flat() {
            self.fold_disk_flat(id)
        } else {
            self.fold_disk_chunked(id)
        }
    }

    fn fold_disk_chunked(&self, id: &str) -> Result<Option<DiskFoldReport>, String> {
        let dir = self.disk_dir(id);
        let segs: Vec<_> = delta::list_segments(&dir, 0).into_iter().map(|(_, p)| p).collect();
        if segs.is_empty() {
            return Ok(None);
        }
        let map = self.load_disk_map(id)?;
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
        let mut rep = DiskFoldReport { disk: 0, records: applied, torn_bytes: torn, regions: regions.len(), ..Default::default() };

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
        self.save_disk_map(id, &new_map)?;
        // committed: drop segments
        for (_, p) in delta::list_segments(&dir, 0) {
            let _ = std::fs::remove_file(&p);
        }
        let _ = fsutil::sync_dir(&dir);
        Ok(Some(rep))
    }

    /// Flat-mode fold: hardlink each delta log into the segment store (zero data copy),
    /// rebuild the map with extents pointing at the records, commit atomically, unlink deltas.
    fn fold_disk_flat(&self, id: &str) -> Result<Option<DiskFoldReport>, String> {
        let dir = self.disk_dir(id);
        let seg_files = delta::list_segments(&dir, 0);
        if seg_files.is_empty() {
            return Ok(None);
        }
        let seg_paths: Vec<std::path::PathBuf> = seg_files.iter().map(|(_, p)| p.clone()).collect();
        let map = self.load_disk_map(id)?;
        let (mut overlay, applied, torn) = delta::replay_files(&seg_paths).map_err(|e| format!("replay deltas: {e}"))?;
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
        // link each delta log into pool/segments as a permanent segment record file
        let segdir = self.segments_dir();
        std::fs::create_dir_all(&segdir).map_err(|e| format!("{}: {e}", segdir.display()))?;
        let mut ids: Vec<u64> = Vec::with_capacity(seg_files.len());
        for (_, p) in &seg_files {
            let id = seg::alloc_id();
            let dest = self.segs.path_for(id);
            if std::fs::hard_link(p, &dest).is_err() {
                // filesystem without hardlinks: fall back to a copy (still no recompression)
                std::fs::copy(p, &dest).map_err(|e| format!("link/copy {}: {e}", p.display()))?;
            }
            if let Ok(f) = std::fs::File::open(&dest) {
                let _ = f.sync_data();
            }
            ids.push(id);
        }
        let _ = fsutil::sync_dir(&segdir);

        let mut new_map = map.clone();
        let dirty = overlay.dirty_ranges();
        for (a, b) in &dirty {
            new_map.remove_range(*a, *b)?;
        }
        let mut new_extents: Vec<Extent> = Vec::new();
        for (&start, e) in &overlay.entries {
            if e.zero || e.len == 0 {
                continue;
            }
            let seg_id = *ids.get(e.seg).ok_or("overlay references unknown delta segment")?;
            let rec_off = e
                .data_off
                .checked_sub(delta::HDR_LEN_V2 as u64)
                .ok_or("delta record offset underflow")?;
            new_extents.push(Extent::seg(start, e.len, seg_id, rec_off, e.skip as u64));
        }
        for e in new_extents {
            new_map.insert_sorted(e);
        }
        new_map.validate().map_err(|e| format!("folded map invalid: {e}"))?;
        // segment data is durable (fsynced above) -> commit map atomically
        self.save_disk_map(id, &new_map)?;
        // committed: drop the delta names (segment hardlinks keep the data)
        for (_, p) in &seg_files {
            let _ = std::fs::remove_file(p);
        }
        let _ = fsutil::sync_dir(&dir);
        Ok(Some(DiskFoldReport {
            disk: 0,
            records: applied,
            torn_bytes: torn,
            new_extents: new_map.extents.len(),
            new_objects: 0,
            bytes_rechunked: 0,
            regions: dirty.len(),
        }))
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
                            out.push(Extent::obj(*out_pos, len, hash));
                        }
                    }
                    *out_pos += len;
                }
                *njobs = 0;
                Ok(())
            };
            while pos < b {
                let n = ((b - pos) as usize).min(REPACK_BUF);
                delta::read_logical(src, &self.backing(), overlay, pos, &mut buf[..n], None)?;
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
    /// Resize the pool disk attached at (vmid, disk) (adapter for tests/legacy callers).
    pub fn resize_disk(&self, vmid: &str, disk: usize, new_size: u64) -> Result<ResizeOutcome, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.resize_disk_id(&id, new_size)
    }

    /// Resize a pool disk: grow = extend map, shrink = full repack (chunked) / repack (flat).
    /// Updates the pool disk meta (`size_mb`).
    pub fn resize_disk_id(&self, id: &str, new_size: u64) -> Result<ResizeOutcome, String> {
        let out = if self.is_flat() {
            self.resize_disk_flat(id, new_size)?
        } else {
            self.fold_disk_id(id)?;
            let map = self.load_disk_map(id)?;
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
                self.save_disk_map(id, &m)?;
                ResizeOutcome::Grown { from: old, to: new_size }
            } else {
                // shrink: full repack of [0, new_size)
                let cdc = self.manifest.cdc;
                let exts = self.encode_range(&map, None, cdc, 0, new_size)?;
                let mut nm = DiskMap::new(new_size);
                for e in &exts {
                    nm.insert_sorted(*e);
                }
                nm.validate()?;
                self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
                self.save_disk_map(id, &nm)?;
                ResizeOutcome::Repacked { from: old, to: new_size, objects_written: exts.len() }
            }
        };
        let to = match &out {
            ResizeOutcome::Grown { to, .. } | ResizeOutcome::Repacked { to, .. } => *to,
        };
        if let Ok(mut pd) = self.read_disk(id) {
            pd.size_mb = to.div_ceil(1024 * 1024);
            let _ = self.save_disk(&pd);
        }
        Ok(out)
    }

    fn resize_disk_flat(&self, id: &str, new_size: u64) -> Result<ResizeOutcome, String> {
        self.fold_disk_id(id)?;
        let map = self.load_disk_map(id)?;
        let old = map.size;
        if new_size == 0 {
            return Err("disk size must be > 0".into());
        }
        if new_size == old {
            return Ok(ResizeOutcome::Grown { from: old, to: new_size });
        }
        if new_size > old {
            let mut m = map;
            m.size = new_size;
            m.validate()?;
            self.save_disk_map(id, &m)?;
            return Ok(ResizeOutcome::Grown { from: old, to: new_size });
        }
        let n = self.repack_flat_to(id, new_size)?;
        Ok(ResizeOutcome::Repacked { from: old, to: new_size, objects_written: n })
    }

    /// Flat repack: copy live records into a fresh segment file (verbatim bytes) and rebuild
    /// the map for [0, new_size). Old segments become garbage for compaction/GC.
    fn repack_flat_to(&self, id: &str, new_size: u64) -> Result<usize, String> {
        let map = self.load_disk_map(id)?;
        let target = new_size.min(map.size);
        let mut nm = DiskMap::new(if new_size < map.size { new_size } else { map.size });
        if new_size > map.size {
            nm.size = new_size;
        }
        let mut writer: Option<seg::SegWriter> = None;
        let mut n = 0usize;
        for e in &map.extents {
            if e.start >= target {
                break;
            }
            let len = e.len.min(target - e.start);
            match e.eref {
                ExtentRef::Obj(h) => {
                    // shouldn't happen in flat mode, but keep the map valid if it does
                    nm.insert_sorted(Extent::obj(e.start, len, h));
                    n += 1;
                }
                ExtentRef::Seg { seg: sid, off, skip } => {
                    let w = match writer.as_mut() {
                        Some(w) => w,
                        None => {
                            let w = seg::SegWriter::create(&self.segs).map_err(|e| e.to_string())?;
                            writer = Some(w);
                            writer.as_mut().unwrap()
                        }
                    };
                    let new_off = copy_record(self, sid, off, w)?;
                    nm.insert_sorted(Extent::seg(e.start, len, w.id(), new_off, skip));
                    n += 1;
                }
            }
        }
        if let Some(mut w) = writer {
            w.sync().map_err(|e| e.to_string())?;
        }
        nm.validate()?;
        self.save_disk_map(id, &nm)?;
        Ok(n)
    }

    /// Full repack of a pool disk (copy live content into fresh objects). Used by tests/GC shrink path.
    pub fn repack_disk_id(&self, id: &str) -> Result<usize, String> {
        self.fold_disk_id(id)?;
        if self.is_flat() {
            let size = self.load_disk_map(id)?.size;
            return self.repack_flat_to(id, size);
        }
        let map = self.load_disk_map(id)?;
        let cdc = self.manifest.cdc;
        let exts = self.encode_range(&map, None, cdc, 0, map.size)?;
        let mut nm = DiskMap::new(map.size);
        for e in &exts {
            nm.insert_sorted(*e);
        }
        nm.validate()?;
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        self.save_disk_map(id, &nm)?;
        Ok(exts.len())
    }

    /// Repack the pool disk attached at (vmid, disk) (adapter).
    pub fn repack_disk(&self, vmid: &str, disk: usize) -> Result<usize, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.repack_disk_id(&id)
    }

    /// Read coverage helper used by import: write a raw stream as a brand new map.
    pub(crate) fn import_stream<R: Read>(
        &self,
        id: &str,
        reader: &mut R,
        keep_size: u64,
    ) -> Result<(DiskMap, u64, usize), String> {
        if self.is_flat() {
            return self.import_stream_flat(id, reader, keep_size);
        }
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
                    map.insert_sorted(Extent::obj(pos, len, hash));
                }
                pos += len;
            }
        }
        for c in chunker.finish() {
            let len = c.len() as u64;
            chunks_n += 1;
            if !crate::fsutil::all_zero(&c) {
                let hash = self.objects.put_nosync(&c).map_err(|e| e.to_string())?;
                map.insert_sorted(Extent::obj(pos, len, hash));
            }
            pos += len;
        }
        if pos > map.size {
            map.size = pos;
        }
        map.validate()?;
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        self.save_disk_map(id, &map)?;
        Ok((map, pos, chunks_n))
    }

    /// Flat-mode import: fixed-size records (64 KiB) appended to one fresh segment, zero
    /// pieces skipped, zstd per record. Returns (map, bytes, records).
    fn import_stream_flat<R: Read>(
        &self,
        id: &str,
        reader: &mut R,
        keep_size: u64,
    ) -> Result<(DiskMap, u64, usize), String> {
        const REC: usize = 64 * 1024;
        let mut map = DiskMap::new(keep_size.max(1));
        let mut writer = seg::SegWriter::create(&self.segs).map_err(|e| e.to_string())?;
        let seg_id = writer.id();
        let mut buf = vec![0u8; REC];
        let mut pos = 0u64;
        let mut records = 0usize;
        loop {
            let mut have = 0usize;
            while have < REC {
                let n = reader.read(&mut buf[have..]).map_err(|e| format!("read image: {e}"))?;
                if n == 0 {
                    break;
                }
                have += n;
            }
            if have == 0 {
                break;
            }
            let piece = &buf[..have];
            records += 1;
            if !crate::fsutil::all_zero(piece) {
                let (rec_off, _comp) = writer.append(pos, piece, true).map_err(|e| e.to_string())?;
                map.insert_sorted(Extent::seg(pos, have as u64, seg_id, rec_off, 0));
            }
            pos += have as u64;
            if have < REC {
                break;
            }
        }
        writer.sync().map_err(|e| e.to_string())?;
        if pos > map.size {
            map.size = pos;
        }
        map.validate()?;
        self.save_disk_map(id, &map)?;
        Ok((map, pos, records))
    }
}

/// Copy a record verbatim from segment `sid` at `rec_off` into `w`; returns the new record offset.
pub(crate) fn copy_record(pool: &Pool, sid: u64, rec_off: u64, w: &mut seg::SegWriter) -> Result<u64, String> {
    let span = pool.segs.record_span(sid, rec_off)? as usize;
    let mut buf = vec![0u8; span];
    let path = pool.segs.path_for(sid);
    let f = std::fs::File::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
    read_at_exact(&f, rec_off, &mut buf).map_err(|e| e.to_string())?;
    w.append_raw_bytes(&buf).map_err(|e| e.to_string())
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
pub fn read_map_range(map: &DiskMap, b: &super::map::Backing, off: u64, buf: &mut [u8]) -> Result<(), String> {
    map.read(b, off, buf).map_err(|e| e.to_string())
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
