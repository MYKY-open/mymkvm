//! Manual, stopped-VM-only snapshots: freeze map + meta (zero data copy).
//! Rollback = restore maps, drop deltas. Clone = copy snapshot into a new VM.

use super::delta;
use super::Pool;
use crate::vm::{self, VmMeta};
use serde::{Deserialize, Serialize};
use std::fs;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapInfo {
    pub name: String,
    pub size: u64,
    pub created_unix: u64,
    pub disks: usize,
}

impl Pool {
    /// Create a snapshot of a stopped VM: copies meta + every pool disk map.
    pub fn snapshot_create(&self, vmid: &str, name: &str) -> Result<SnapInfo, String> {
        if !vm::valid_snapshot_name(name) {
            return Err("invalid snapshot name (use letters, digits, . _ -)".into());
        }
        let meta = self.read_meta(vmid)?;
        self.ensure_no_attached_disks(&meta)?;
        // fold any leftover deltas so the snapshot is complete
        for d in Pool::pool_disks(&meta) {
            self.fold_disk(vmid, d)?;
        }
        let sdir = self.snapshot_dir(vmid, name);
        if sdir.exists() {
            return Err(format!("snapshot '{name}' already exists"));
        }
        fs::create_dir_all(&sdir).map_err(|e| e.to_string())?;
        let mut size = 0u64;
        for d in Pool::pool_disks(&meta) {
            let map = self.load_map(vmid, d)?;
            size += map.size;
            map.write_file(&sdir.join(format!("disk{d}.map")))?;
        }
        // meta copy
        let mpath = self.meta_path(vmid);
        let bytes = fs::read(&mpath).map_err(|e| e.to_string())?;
        crate::fsutil::atomic_write(&sdir.join("meta"), &bytes).map_err(|e| e.to_string())?;
        let info = SnapInfo { name: name.to_string(), size, created_unix: super::now_unix(), disks: Pool::pool_disks(&meta).len() };
        crate::fsutil::atomic_write(&sdir.join("info.toml"), vm::to_toml(&info).map_err(|e| e.to_string())?.as_bytes())
            .map_err(|e| e.to_string())?;
        Ok(info)
    }

    pub fn snapshot_list(&self, vmid: &str) -> Vec<SnapInfo> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.snapshots_dir(vmid)) else { return out };
        for de in rd.flatten() {
            if !de.path().is_dir() {
                continue;
            }
            let name = de.file_name().to_string_lossy().to_string();
            let info_p = de.path().join("info.toml");
            let mut info = match fs::read_to_string(&info_p).ok().and_then(|s| vm::from_toml::<SnapInfo>(&s).ok()) {
                Some(mut i) => {
                    i.name = name;
                    i
                }
                None => SnapInfo { name, size: 0, created_unix: 0, disks: 0 },
            };
            if info.size == 0 {
                // recompute from maps
                if let Ok(files) = fs::read_dir(de.path()) {
                    for fe in files.flatten() {
                        let n = fe.file_name();
                        let n = n.to_string_lossy();
                        if n.starts_with("disk") && n.ends_with(".map") {
                            if let Ok(m) = super::map::DiskMap::read_file(&fe.path()) {
                                info.size += m.size;
                                info.disks += 1;
                            }
                        }
                    }
                }
            }
            out.push(info);
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Restore current maps from a snapshot; drops any delta segments.
    pub fn snapshot_rollback(&self, vmid: &str, name: &str) -> Result<(), String> {
        let sdir = self.snapshot_dir(vmid, name);
        if !sdir.is_dir() {
            return Err(format!("no snapshot '{name}'"));
        }
        let meta = self.read_meta(vmid)?;
        self.ensure_no_attached_disks(&meta)?;
        let snap_meta = vm::load_meta(&sdir.join("meta"))?;
        if snap_meta.disks.len() != meta.disks.len() {
            return Err("snapshot has a different disk layout; cannot roll back (clone it instead)".into());
        }
        for d in Pool::pool_disks(&meta) {
            let sp = sdir.join(format!("disk{d}.map"));
            if !sp.is_file() {
                return Err(format!("snapshot {name} missing disk{d}.map"));
            }
            let map = super::map::DiskMap::read_file(&sp)?;
            self.save_map(vmid, d, &map)?;
            for (_, p) in delta::list_segments(&self.vm_dir(vmid), d) {
                let _ = fs::remove_file(p);
            }
        }
        let _ = crate::fsutil::sync_dir(&self.vm_dir(vmid));
        Ok(())
    }

    /// Snapshots copy/restore this VM's own maps only, so attached shared disks are refused.
    fn ensure_no_attached_disks(&self, meta: &VmMeta) -> Result<(), String> {
        let att: Vec<String> = meta.disks.iter().enumerate().filter(|(_, d)| d.is_attached()).map(|(i, d)| format!("disk{i} ← {}", d.source)).collect();
        if !att.is_empty() {
            return Err(format!(
                "VM has attached shared disks ({}); detach them or turn them into clones first",
                att.join(", ")
            ));
        }
        Ok(())
    }

    /// Clone snapshot into a new VM (new id / name). Returns the new VM's meta.
    pub fn snapshot_clone(&self, vmid: &str, name: &str, new_id: &str, new_name: &str) -> Result<VmMeta, String> {
        let sdir = self.snapshot_dir(vmid, name);
        let mut meta = vm::load_meta(&sdir.join("meta"))?;
        self.ensure_no_attached_disks(&meta)?;
        if self.vm_dir(new_id).exists() {
            return Err(format!("VM id {new_id} already exists"));
        }
        meta.id = new_id.to_string();
        meta.name = new_name.to_string();
        fs::create_dir_all(self.vm_dir(new_id)).map_err(|e| e.to_string())?;
        for d in Pool::pool_disks(&meta) {
            let sp = sdir.join(format!("disk{d}.map"));
            let map = super::map::DiskMap::read_file(&sp)?;
            self.save_map(new_id, d, &map)?;
        }
        self.save_meta(&meta)?;
        Ok(meta)
    }

    pub fn snapshot_delete(&self, vmid: &str, name: &str) -> Result<(), String> {
        let sdir = self.snapshot_dir(vmid, name);
        if !sdir.is_dir() {
            return Err(format!("no snapshot '{name}'"));
        }
        fs::remove_dir_all(&sdir).map_err(|e| e.to_string())?;
        Ok(())
    }
}
