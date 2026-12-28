//! Offline manual GC: fold all VM deltas -> mark referenced object ids (live maps +
//! snapshot maps) -> sweep unreferenced objects -> manifest generation++.

use super::fold::FoldReport;
use super::map::DiskMap;
use super::object::Hash;
use super::{manifest_path_of, Pool, PoolStats};
use crate::fsutil::PoolLock;
use std::collections::HashSet;
use std::fs;

#[derive(Clone, Debug, Default)]
pub struct GcReport {
    pub fold: FoldReport,
    pub marked_objects: usize,
    pub swept_objects: usize,
    pub swept_bytes: u64,
    pub kept_objects: usize,
    pub kept_bytes: u64,
    pub generation: u64,
}

impl Pool {
    /// Manual offline GC. Takes the exclusive pool lock (fails while a VM runs).
    pub fn gc(&self) -> Result<GcReport, String> {
        let _lock = PoolLock::try_exclusive(&self.data_dir).map_err(|e| e.to_string())?;
        self.gc_locked()
    }

    /// GC body; caller guarantees exclusive pool lock (or single-threaded test).
    pub fn gc_locked(&self) -> Result<GcReport, String> {
        if self.is_flat() {
            return self.compact_flat();
        }
        let mut rep = GcReport::default();

        // 1. fold every VM's deltas
        for m in self.list_vms()? {
            let r = self.fold_vm(&m.id)?;
            rep.fold.new_objects += r.new_objects;
            rep.fold.bytes_rechunked += r.bytes_rechunked;
            rep.fold.torn_bytes += r.torn_bytes;
            rep.fold.disks.extend(r.disks);
        }

        // 2. mark: all live maps + all snapshot maps
        let marked = self.marked_objects()?;

        // 3. sweep
        for (h, size) in self.objects.list() {
            if marked.contains(&h) {
                rep.kept_objects += 1;
                rep.kept_bytes += size;
            } else {
                self.objects.remove(&h).map_err(|e| e.to_string())?;
                rep.swept_objects += 1;
                rep.swept_bytes += size;
            }
        }
        rep.marked_objects = marked.len();

        // 4. generation++ (atomic swap of manifest)
        rep.generation = self.bump_generation()?;
        Ok(rep)
    }

    /// Flat-mode GC = compaction: commit pending deltas, copy live records (verbatim) out of
    /// partially-dead segments into fresh segments, remap every live + snapshot map, delete
    /// the old segments. Fully-live segments stay untouched; fully-dead ones are just removed.
    fn compact_flat(&self) -> Result<GcReport, String> {
        use super::map::ExtentRef;
        use super::seg;
        let mut rep = GcReport::default();
        // 1. commit pending deltas (flat fold = no data rewrite)
        for m in self.list_vms()? {
            for d in Pool::pool_disks(&m) {
                if let Some(r) = self.fold_disk(&m.id, d)? {
                    rep.fold.torn_bytes += r.torn_bytes;
                    rep.fold.disks.push(r);
                }
            }
        }
        // 2. collect every map file (live per-VM maps + snapshot maps)
        let mut map_paths: Vec<std::path::PathBuf> = Vec::new();
        let mut seen_paths: std::collections::HashSet<std::path::PathBuf> = std::collections::HashSet::new();
        for m in self.list_vms()? {
            for d in Pool::pool_disks(&m) {
                // resolve shared/attached disks to their owning map; skip dangling sources
                let Ok(p) = self.resolved_map_path(&m, d) else { continue };
                if p.is_file() && seen_paths.insert(p.clone()) {
                    map_paths.push(p);
                }
            }
            if let Ok(rd) = fs::read_dir(self.snapshots_dir(&m.id)) {
                for de in rd.flatten() {
                    if let Ok(files) = fs::read_dir(de.path()) {
                        for fe in files.flatten() {
                            let n = fe.file_name();
                            let n = n.to_string_lossy();
                            if n.starts_with("disk") && n.ends_with(".map") {
                                map_paths.push(fe.path());
                            }
                        }
                    }
                }
            }
        }
        let mut maps: Vec<(std::path::PathBuf, DiskMap)> = Vec::with_capacity(map_paths.len());
        let mut refs: HashSet<(u64, u64)> = HashSet::new();
        for p in map_paths {
            if let Ok(map) = DiskMap::read_file(&p) {
                for e in &map.extents {
                    if let ExtentRef::Seg { seg: id, off, .. } = e.eref {
                        refs.insert((id, off));
                    }
                }
                maps.push((p, map));
            }
        }
        // 3. scan segments, decide per segment, copy live records of partially-dead segments
        let segdir = self.segments_dir();
        let mut remap: std::collections::HashMap<(u64, u64), (u64, u64)> = std::collections::HashMap::new();
        let mut delete_paths: Vec<(u64, std::path::PathBuf)> = Vec::new();
        let mut kept_objects = 0usize;
        let mut kept_bytes = 0u64;
        let mut swept_objects = 0usize;
        let mut swept_bytes = 0u64;
        for (id, path, filesize) in self.segs.list() {
            let (recs, _) = seg::scan_records(&path).map_err(|e| format!("scan {}: {e}", path.display()))?;
            let mut ref_bytes = 0u64;
            let mut ref_count = 0usize;
            for (off, span, _llen, _zero) in &recs {
                if refs.contains(&(id, *off)) {
                    ref_bytes += *span;
                    ref_count += 1;
                }
            }
            if ref_bytes == 0 {
                // nothing referenced -> drop the whole file
                swept_objects += recs.len();
                swept_bytes += filesize;
                delete_paths.push((id, path));
                continue;
            }
            let dead_bytes = filesize - ref_bytes;
            kept_objects += ref_count;
            kept_bytes += ref_bytes;
            if dead_bytes == 0 && recs.len() == ref_count {
                continue; // fully live: keep in place
            }
            // partially dead: copy the referenced records verbatim into a fresh segment
            let mut w = seg::SegWriter::create(&self.segs).map_err(|e| e.to_string())?;
            let nid = w.id();
            for (off, span, _llen, _zero) in &recs {
                if refs.contains(&(id, *off)) {
                    let n_off = super::fold::copy_record(self, id, *off, &mut w)?;
                    remap.insert((id, *off), (nid, n_off));
                } else {
                    swept_objects += 1;
                    swept_bytes += *span;
                }
            }
            w.sync().map_err(|e| e.to_string())?;
            swept_bytes += filesize.saturating_sub(recs.iter().map(|(_, s, _, _)| *s).sum::<u64>());
            delete_paths.push((id, path));
        }
        // 4. remap all maps (live + snapshot) before deleting old segments
        if !remap.is_empty() {
            for (path, map) in maps.iter_mut() {
                let mut changed = false;
                for e in &mut map.extents {
                    if let ExtentRef::Seg { seg: id, off, skip } = e.eref {
                        if let Some(&(nid, noff)) = remap.get(&(id, off)) {
                            e.eref = ExtentRef::Seg { seg: nid, off: noff, skip };
                            changed = true;
                        }
                    }
                }
                if changed {
                    map.write_file(path)?;
                }
            }
            let _ = crate::fsutil::sync_dir(&segdir);
        }
        // 5. delete old segments (drop cached handles + decompressed records first)
        for (id, p) in delete_paths {
            self.segs.forget(id);
            let _ = fs::remove_file(&p);
        }
        let _ = crate::fsutil::sync_dir(&segdir);
        rep.marked_objects = refs.len();
        rep.kept_objects = kept_objects;
        rep.kept_bytes = kept_bytes;
        rep.swept_objects = swept_objects;
        rep.swept_bytes = swept_bytes;
        rep.generation = self.bump_generation()?;
        Ok(rep)
    }

    /// All object ids referenced by any live map or snapshot map.
    pub fn marked_objects(&self) -> Result<HashSet<Hash>, String> {
        let mut set = HashSet::new();
        for m in self.list_vms()? {
            for d in Pool::pool_disks(&m) {
                if let Ok(map) = self.load_map_for(&m, d) {
                    map.referenced_hashes(&mut set);
                }
            }
            if let Ok(rd) = fs::read_dir(self.snapshots_dir(&m.id)) {
                for de in rd.flatten() {
                    if let Ok(files) = fs::read_dir(de.path()) {
                        for fe in files.flatten() {
                            let n = fe.file_name();
                            let n = n.to_string_lossy();
                            if n.starts_with("disk") && n.ends_with(".map") {
                                if let Ok(map) = DiskMap::read_file(&fe.path()) {
                                    map.referenced_hashes(&mut set);
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(set)
    }

    /// Stats without the exclusive lock (for the UI indicator).
    pub fn stats_quick(&self) -> PoolStats {
        self.stats().unwrap_or_default()
    }

    #[allow(dead_code)]
    fn _manifest_path(&self) -> std::path::PathBuf {
        manifest_path_of(&self.root)
    }
}
