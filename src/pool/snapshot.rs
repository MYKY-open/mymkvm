//! Manual, stopped-VM-only snapshots: freeze map + meta (zero data copy).
//! Rollback = restore maps, drop deltas. Clone = copy snapshot into a new VM.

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
    /// Snapshots copy/restore the VM's attached pool disks, so every attached disk must be
    /// private to this VM and attached read-write (a shared disk is refused).
    fn ensure_snap_ok(&self, meta: &VmMeta) -> Result<(), String> {
        for (i, d) in meta.disks.iter().enumerate() {
            if d.kind != crate::vm::DiskKind::Pool {
                continue;
            }
            let id = self.vm_disk_id(meta, i)?;
            if d.readonly {
                return Err(format!("disk{i} is attached read-only; snapshots need read-write disks"));
            }
            let others: Vec<(String, usize, bool)> = self
                .disk_attached_by(&id)
                .into_iter()
                .filter(|(v, k, _)| !(v == &meta.id && *k == i))
                .collect();
            if !others.is_empty() {
                let name = self.read_disk(&id).map(|p| p.name).unwrap_or_else(|_| id.clone());
                let who: Vec<String> = others.iter().map(|(v, k, ro)| format!("VM {v} disk{k}{}", if *ro { " (ro)" } else { "" })).collect();
                return Err(format!("disk '{name}' is also attached to {}; snapshots need disks used only by this VM", who.join(", ")));
            }
        }
        Ok(())
    }

    /// Create a snapshot of a stopped VM: copies meta + the map of every attached pool disk.
    pub fn snapshot_create(&self, vmid: &str, name: &str) -> Result<SnapInfo, String> {
        if !vm::valid_snapshot_name(name) {
            return Err("invalid snapshot name (use letters, digits, . _ -)".into());
        }
        let meta = self.read_meta(vmid)?;
        self.validate_attachments(&meta)?;
        self.ensure_snap_ok(&meta)?;
        // fold any leftover deltas so the snapshot is complete
        for d in Pool::pool_disks(&meta) {
            let id = self.vm_disk_id(&meta, d)?;
            self.fold_disk_id(&id)?;
        }
        let sdir = self.snapshot_dir(vmid, name);
        if sdir.exists() {
            return Err(format!("snapshot '{name}' already exists"));
        }
        fs::create_dir_all(&sdir).map_err(|e| e.to_string())?;
        let mut size = 0u64;
        for d in Pool::pool_disks(&meta) {
            let map = self.load_map_for(&meta, d)?;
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

    /// Restore the attached pool disks' maps from a snapshot; drops the disks' delta segments.
    pub fn snapshot_rollback(&self, vmid: &str, name: &str) -> Result<(), String> {
        let sdir = self.snapshot_dir(vmid, name);
        if !sdir.is_dir() {
            return Err(format!("no snapshot '{name}'"));
        }
        let meta = self.read_meta(vmid)?;
        self.ensure_snap_ok(&meta)?;
        let snap_meta = vm::load_meta(&sdir.join("meta"))?;
        let cur_ids: Vec<String> = Pool::pool_disks(&meta).iter().map(|&i| self.vm_disk_id(&meta, i)).collect::<Result<_, _>>()?;
        for d in Pool::pool_disks(&snap_meta) {
            let id = self.vm_disk_id(&snap_meta, d)?;
            let sp = sdir.join(format!("disk{d}.map"));
            if !sp.is_file() {
                return Err(format!("snapshot {name} missing disk{d}.map"));
            }
            if !cur_ids.contains(&id) {
                let nm = self.read_disk(&id).map(|p| p.name).unwrap_or_else(|_| id.clone());
                return Err(format!("snapshot disk '{nm}' ({id}) is not attached to this VM anymore; attach it to restore"));
            }
            let map = super::map::DiskMap::read_file(&sp)?;
            self.save_disk_map(&id, &map)?;
            for (_, p) in self.disk_deltas(&id) {
                let _ = fs::remove_file(p);
            }
        }
        let _ = crate::fsutil::sync_dir(&self.disks_dir());
        Ok(())
    }

    /// Clone a snapshot into a new VM: every attached pool disk becomes a NEW pool disk
    /// (content = the snapshot's map), so the clone shares nothing with the source VM.
    pub fn snapshot_clone(&self, vmid: &str, name: &str, new_id: &str, new_name: &str) -> Result<VmMeta, String> {
        let sdir = self.snapshot_dir(vmid, name);
        let mut meta = vm::load_meta(&sdir.join("meta"))?;
        if self.vm_dir(new_id).exists() {
            return Err(format!("VM id {new_id} already exists"));
        }
        meta.id = new_id.to_string();
        meta.name = new_name.to_string();
        // create cloned pool disks for each snapshot pool disk
        for (i, d) in meta.disks.iter_mut().enumerate() {
            if d.kind != crate::vm::DiskKind::Pool {
                continue;
            }
            let sp = sdir.join(format!("disk{i}.map"));
            if !sp.is_file() {
                return Err(format!("snapshot {name} missing disk{i}.map"));
            }
            let map = super::map::DiskMap::read_file(&sp)?;
            let id = self.new_disk_id();
            fs::create_dir_all(self.disk_dir(&id)).map_err(|e| e.to_string())?;
            map.write_file(&self.disk_map_path(&id))?;
            let pd = super::PoolDisk {
                id: id.clone(),
                name: format!("{new_name}-disk{i}"),
                size_mb: map.size.div_ceil(1024 * 1024),
                created_unix: super::now_unix(),
                cloned_from: String::new(),
            };
            self.save_disk(&pd)?;
            d.disk = id;
            d.size_mb = pd.size_mb;
            d.readonly = false;
            d.source.clear();
            d.mode.clear();
            d.cloned_from.clear();
        }
        fs::create_dir_all(self.vm_dir(new_id)).map_err(|e| e.to_string())?;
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
