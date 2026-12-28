//! Offline manual GC: mark referenced object ids (every pool disk map + snapshot map) ->
//! sweep unreferenced objects -> manifest generation++. No data is ever rewritten: objects
//! are immutable content-addressed 64 KiB blocks, reclaiming space is just deleting files.

use super::map::DiskMap;
use super::object::Hash;
use super::{Pool, PoolStats};
use crate::fsutil::PoolLock;
use std::collections::HashSet;
use std::fs;

#[derive(Clone, Debug, Default)]
pub struct GcReport {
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
        let mut rep = GcReport::default();

        // 1. mark: every pool disk map + every snapshot map
        let marked = self.marked_objects()?;

        // 2. sweep objects no map references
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

        // 3. generation++ (atomic swap of manifest)
        rep.generation = self.bump_generation()?;
        Ok(rep)
    }

    /// All object ids referenced by any pool disk map or snapshot map.
    pub fn marked_objects(&self) -> Result<HashSet<Hash>, String> {
        let mut set = HashSet::new();
        for pd in self.list_disks() {
            if let Ok(map) = self.load_disk_map(&pd.id) {
                map.referenced_hashes(&mut set);
            }
        }
        for m in self.list_vms()? {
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
}
