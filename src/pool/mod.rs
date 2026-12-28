//! The pool ("logical superblock"): one shared content-addressed, zstd-compressed object store
//! for all VM disks (fixed 64 KiB plaintext blocks), named pool disks, snapshots, GC.
//!
//! On-disk layout (under `data/pool/`):
//! ```text
//! manifest                    # pool id, algo, generation
//! objects/<aa>/<blake3hex>    # compressed 64 KiB blocks (immutable; dedup by plaintext hash)
//! disks/<diskid>/{disk.toml, disk.map}
//! vms/<vmid>/meta             # VM config (TOML)
//! vms/<vmid>/snapshots/<name>/{meta, disk<N>.map}
//! ```

pub mod cache;
pub mod gc;
pub mod img;
pub mod map;
pub mod nbd;
pub mod object;
pub mod snapshot;
pub mod trim;

use crate::fsutil;
use crate::paths::Paths;
use crate::vm::{self, DiskKind, VmMeta};
use map::{Backing, BlockMap as DiskMap};
use object::ObjectStore;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const MANIFEST_VERSION: u32 = 2;
/// NBD min/preferred block size advertised.
pub const BLOCK_SIZE: u64 = 4096;

/// Result of a pool disk resize.
#[derive(Clone, Debug, PartialEq)]
pub enum ResizeOutcome {
    Grown { from: u64, to: u64 },
    Shrunk { from: u64, to: u64, blocks_dropped: usize },
    Unchanged { size: u64 },
}
/// Auto-GC settings (persisted in `data/state/autogc.toml`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct AutoGcConfig {
    #[serde(default = "d_autogc_on")]
    pub auto_gc: bool,
    /// run GC when unreferenced (dead) objects exceed this many MiB
    #[serde(default = "d_autogc_mb")]
    pub threshold_mb: u64,
}

fn d_autogc_on() -> bool {
    true
}
fn d_autogc_mb() -> u64 {
    50
}

impl Default for AutoGcConfig {
    fn default() -> Self {
        AutoGcConfig { auto_gc: d_autogc_on(), threshold_mb: d_autogc_mb() }
    }
}

pub fn auto_gc_path(paths: &Paths) -> PathBuf {
    paths.state().join("autogc.toml")
}

pub fn load_auto_gc(paths: &Paths) -> AutoGcConfig {
    std::fs::read_to_string(auto_gc_path(paths))
        .ok()
        .and_then(|s| vm::from_toml::<AutoGcConfig>(&s).ok())
        .unwrap_or_default()
}

pub fn save_auto_gc(paths: &Paths, cfg: &AutoGcConfig) -> Result<(), String> {
    let s = vm::to_toml(cfg)?;
    fsutil::atomic_write(&auto_gc_path(paths), s.as_bytes()).map_err(|e| e.to_string())
}

/// Dead-space thresholds for the "GC recommended" red indicator.
pub const GC_RED_RATIO: f64 = 0.05;
pub const GC_RED_BYTES: u64 = 1 << 30;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Manifest {
    pub version: u32,
    pub pool_id: String,
    /// Compression algo id name (objects carry their own algo id byte).
    pub algo: String,
    pub generation: u64,
    pub created_unix: u64,
}

/// A named, pool-level disk object (`pool/disks/<id>/{disk.toml,disk.map}`).
/// Disks are created/managed in the Pool tab; VMs only reference them by id.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PoolDisk {
    pub id: String,
    pub name: String,
    pub size_mb: u64,
    #[serde(default)]
    pub created_unix: u64,
    /// Provenance of clones: name of the source disk at clone time.
    #[serde(default)]
    pub cloned_from: String,
}

#[derive(Clone)]
pub struct Pool {
    pub data_dir: PathBuf,
    pub root: PathBuf,
    pub objects: ObjectStore,
    pub manifest: Manifest,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PoolStats {
    /// Sum of logical guest disk sizes (pool disks).
    pub logical: u64,
    /// Bytes in objects/ (compressed).
    pub objects_bytes: u64,
    /// physical = objects_bytes
    pub physical: u64,
    /// Bytes of objects referenced by no live map / snapshot map.
    pub dead_bytes: u64,
    pub object_count: u64,
    pub dead_count: u64,
    pub vm_count: u64,
    /// Sum of all extent bytes through the live maps (counts repeats: bytes before dedup).
    pub referenced_raw_bytes: u64,
    /// Uncompressed bytes of unique referenced objects (after dedup).
    pub unique_raw_bytes: u64,
    /// Compressed bytes of objects referenced by 2+ VMs (or VM + snapshot elsewhere).
    pub shared_bytes: u64,
    /// Compressed bytes of objects referenced by exactly one VM.
    pub exclusive_bytes: u64,
    /// Per-disk attribution (chart data).
    pub per_disk: Vec<DiskUsage>,
}

/// One row of the per-VM pool usage chart.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DiskUsage {
    pub disk_id: String,
    pub name: String,
    /// logical disk size (map size)
    pub logical: u64,
    /// sum of block plaintext bytes through this disk's map (with repeated references)
    pub referenced_raw: u64,
    /// unique uncompressed object bytes this disk references (live map + snapshot maps)
    pub unique_raw: u64,
    /// compressed pool bytes attributed to this disk (exclusive full + shared split)
    pub physical: u64,
    /// non-zero blocks in this disk's map
    pub blocks: u64,
    pub snapshots: u64,
    /// attachments, e.g. "windows 10:disk0", "vm-c:disk0 (ro)"
    pub attached_by: Vec<String>,
}

impl PoolStats {
    /// dedup factor: bytes through the maps / unique raw bytes
    pub fn dedup_ratio(&self) -> f64 {
        if self.unique_raw_bytes == 0 {
            return 1.0;
        }
        self.referenced_raw_bytes as f64 / self.unique_raw_bytes as f64
    }
    /// compression factor: unique raw bytes / compressed live object bytes
    pub fn compression_ratio(&self) -> f64 {
        let comp = self.objects_bytes.saturating_sub(self.dead_bytes);
        if comp == 0 {
            return 1.0;
        }
        self.unique_raw_bytes as f64 / comp as f64
    }
    /// dedup+compression saved vs raw logical data, e.g. 2.4 means 2.4x smaller.
    pub fn ratio(&self) -> f64 {
        if self.physical == 0 {
            return 1.0;
        }
        self.logical as f64 / self.physical as f64
    }
    /// Should the GC indicator turn red?
    pub fn gc_recommended(&self) -> bool {
        self.dead_bytes > 0
            && (self.dead_bytes as f64 > self.physical as f64 * GC_RED_RATIO || self.dead_bytes > GC_RED_BYTES)
    }
}

pub fn now_unix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn manifest_path_of(root: &Path) -> PathBuf {
    root.join("manifest")
}

fn random_hex(n_bytes: usize) -> String {
    use std::io::Read;
    let mut b = vec![0u8; n_bytes];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Pool {
    /// Open the pool at `data_dir/pool`, initializing directories + manifest if absent.
    pub fn open_or_init(data_dir: &Path) -> Result<Pool, String> {
        let root = data_dir.join("pool");
        for d in [root.clone(), root.join("objects"), root.join("vms"), root.join("disks"), root.join("tmp")] {
            fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        // clean temp leftovers anywhere under the pool (objects/<aa>/, vms/<vmid>/, snapshots/, ...)
        fsutil::cleanup_tmp_tree(&root);
        let mpath = root.join("manifest");
        let manifest = if mpath.is_file() {
            let s = fs::read_to_string(&mpath).map_err(|e| format!("{}: {e}", mpath.display()))?;
            vm::from_toml::<Manifest>(&s).map_err(|e| format!("bad pool manifest: {e}"))?
        } else {
            let m = Manifest {
                version: MANIFEST_VERSION,
                pool_id: random_hex(8),
                algo: "zstd".into(),
                generation: 0,
                created_unix: now_unix(),
            };
            let s = vm::to_toml(&m)?;
            fsutil::atomic_write(&mpath, s.as_bytes()).map_err(|e| e.to_string())?;
            m
        };
        if manifest.version != MANIFEST_VERSION {
            return Err(format!(
                "unsupported pool manifest version {} (this dev build uses v{MANIFEST_VERSION}: delete data/pool to start a fresh pool)",
                manifest.version
            ));
        }
        let objects = ObjectStore::new(root.join("objects"));
        Ok(Pool { data_dir: data_dir.to_path_buf(), root, objects, manifest })
    }

    pub fn from_paths(paths: &Paths) -> Result<Pool, String> {
        Pool::open_or_init(&paths.data)
    }

    /// Backing used to resolve map blocks to bytes.
    pub fn backing(&self) -> Backing<'_> {
        Backing { objects: &self.objects }
    }

    /// Reload manifest from disk (another handle may have bumped it), increment generation,
    /// write atomically. Returns the new generation.
    pub fn bump_generation(&self) -> Result<u64, String> {
        let mpath = manifest_path_of(&self.root);
        let mut m = if mpath.is_file() {
            let s = fs::read_to_string(&mpath).map_err(|e| e.to_string())?;
            vm::from_toml::<Manifest>(&s).map_err(|e| format!("bad pool manifest: {e}"))?
        } else {
            self.manifest.clone()
        };
        m.generation += 1;
        let s = vm::to_toml(&m)?;
        fsutil::atomic_write(&mpath, s.as_bytes()).map_err(|e| e.to_string())?;
        Ok(m.generation)
    }

    pub fn write_manifest(&mut self) -> Result<(), String> {
        let s = vm::to_toml(&self.manifest)?;
        fsutil::atomic_write(&self.root.join("manifest"), s.as_bytes()).map_err(|e| e.to_string())
    }

    // ---------- VM dirs ----------

    pub fn vms_dir(&self) -> PathBuf {
        self.root.join("vms")
    }

    pub fn vm_dir(&self, vmid: &str) -> PathBuf {
        self.vms_dir().join(vmid)
    }

    pub fn meta_path(&self, vmid: &str) -> PathBuf {
        self.vm_dir(vmid).join("meta")
    }

    pub fn map_path(&self, vmid: &str, disk: usize) -> PathBuf {
        self.vm_dir(vmid).join(format!("disk{disk}.map"))
    }

    pub fn snapshots_dir(&self, vmid: &str) -> PathBuf {
        self.vm_dir(vmid).join("snapshots")
    }

    pub fn snapshot_dir(&self, vmid: &str, name: &str) -> PathBuf {
        self.snapshots_dir(vmid).join(name)
    }

    // ---------- VM CRUD ----------

    pub fn list_vms(&self) -> Result<Vec<VmMeta>, String> {
        let mut out = Vec::new();
        let rd = match fs::read_dir(self.vms_dir()) {
            Ok(r) => r,
            Err(_) => return Ok(out),
        };
        for de in rd.flatten() {
            let mp = de.path().join("meta");
            if mp.is_file() {
                match vm::load_meta(&mp) {
                    Ok(m) => out.push(m),
                    Err(e) => eprintln!("mymkvm: skipping unreadable VM {}: {e}", de.path().display()),
                }
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    pub fn read_meta(&self, vmid: &str) -> Result<VmMeta, String> {
        vm::load_meta(&self.meta_path(vmid))
    }

    pub fn save_meta(&self, meta: &VmMeta) -> Result<(), String> {
        vm::save_meta(&self.meta_path(&meta.id), meta)
    }

    /// Create VM dir + meta (disks are separate pool objects referenced by id).
    pub fn create_vm(&self, meta: &VmMeta) -> Result<(), String> {
        if meta.id.is_empty() || !meta.id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("bad vm id".into());
        }
        if crate::vm::target_for_arch(&meta.arch).is_none() {
            return Err(format!("unknown arch {}", meta.arch));
        }
        let mut m = meta.clone();
        self.validate_attachments(&m)?;
        self.sync_attach_sizes(&mut m);
        let dir = self.vm_dir(&m.id);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        self.save_meta(&m)
    }

    /// Delete a VM dir entirely. Pool disks stay (they are pool objects; delete them in the Pool tab).
    pub fn delete_vm(&self, vmid: &str) -> Result<(), String> {
        let dir = self.vm_dir(vmid);
        if !dir.is_dir() {
            return Err(format!("no such VM {vmid}"));
        }
        fs::remove_dir_all(&dir).map_err(|e| format!("delete {}: {e}", dir.display()))?;
        let _ = fsutil::sync_dir(&self.vms_dir());
        Ok(())
    }

    // ---------- validation of VM disk attachments ----------

    /// Check every pool attachment: id set, disk exists, no duplicate disk in one VM.
    pub fn validate_attachments(&self, meta: &VmMeta) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for (i, d) in meta.disks.iter().enumerate() {
            if d.kind != DiskKind::Pool {
                continue;
            }
            let id = d.disk.trim();
            if id.is_empty() {
                return Err(format!("disk{i}: no pool disk selected (create one in the Pool tab first)"));
            }
            if !seen.insert(id.to_string()) {
                return Err(format!("disk{i}: pool disk {id} is attached twice to this VM"));
            }
            if !self.disk_meta_path(id).is_file() {
                return Err(format!("disk{i}: pool disk {id} not found"));
            }
        }
        Ok(())
    }

    /// Mirror pool disk sizes into the attachment entries (display cache).
    pub fn sync_attach_sizes(&self, meta: &mut VmMeta) {
        for d in &mut meta.disks {
            if d.kind == DiskKind::Pool {
                if let Ok(pd) = self.read_disk(d.disk.trim()) {
                    d.size_mb = pd.size_mb;
                }
            }
        }
    }

    // ---------- pool disks (named, pool-level objects) ----------

    pub fn disks_dir(&self) -> PathBuf {
        self.root.join("disks")
    }
    pub fn disk_dir(&self, id: &str) -> PathBuf {
        self.disks_dir().join(id)
    }
    pub fn disk_meta_path(&self, id: &str) -> PathBuf {
        self.disk_dir(id).join("disk.toml")
    }
    pub fn disk_map_path(&self, id: &str) -> PathBuf {
        self.disk_dir(id).join("disk.map")
    }

    pub fn list_disks(&self) -> Vec<PoolDisk> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(self.disks_dir()) else { return out };
        for de in rd.flatten() {
            let mp = de.path().join("disk.toml");
            if mp.is_file() {
                if let Ok(s) = fs::read_to_string(&mp) {
                    if let Ok(d) = vm::from_toml::<PoolDisk>(&s) {
                        out.push(d);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
        out
    }

    pub fn read_disk(&self, id: &str) -> Result<PoolDisk, String> {
        let mp = self.disk_meta_path(id);
        let s = fs::read_to_string(&mp).map_err(|e| format!("pool disk {id}: {e}"))?;
        vm::from_toml::<PoolDisk>(&s).map_err(|e| format!("bad pool disk {id}: {e}"))
    }

    pub fn save_disk(&self, d: &PoolDisk) -> Result<(), String> {
        let s = vm::to_toml(d)?;
        fsutil::atomic_write(&self.disk_meta_path(&d.id), s.as_bytes()).map_err(|e| e.to_string())
    }

    pub(crate) fn new_disk_id(&self) -> String {
        let mut id = random_hex(4);
        while self.disk_dir(&id).exists() {
            id = random_hex(4);
        }
        id
    }

    /// Create a new named pool disk (all-zero map).
    pub fn create_disk(&self, name: &str, size_mb: u64) -> Result<PoolDisk, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("disk name must not be empty".into());
        }
        if name.chars().count() > 64 {
            return Err("disk name too long (max 64 chars)".into());
        }
        if size_mb < 1 {
            return Err("disk size must be at least 1 MiB".into());
        }
        fs::create_dir_all(self.disks_dir()).map_err(|e| e.to_string())?;
        let d = PoolDisk { id: self.new_disk_id(), name: name.to_string(), size_mb, created_unix: now_unix(), cloned_from: String::new() };
        fs::create_dir_all(self.disk_dir(&d.id)).map_err(|e| e.to_string())?;
        DiskMap::new(size_mb * 1024 * 1024).write_file(&self.disk_map_path(&d.id))?;
        self.save_disk(&d)?;
        let _ = fsutil::sync_dir(&self.disks_dir());
        Ok(d)
    }

    /// Create a new named pool disk as an instant copy-on-write clone of `src_id`
    /// (map copied, objects/segments shared; independent afterwards).
    pub fn clone_disk(&self, src_id: &str, name: &str) -> Result<PoolDisk, String> {
        let src = self.read_disk(src_id)?;
        let name = name.trim();
        if name.is_empty() {
            return Err("disk name must not be empty".into());
        }
        let map = self.load_disk_map(src_id)?;
        let d = PoolDisk {
            id: self.new_disk_id(),
            name: name.to_string(),
            size_mb: map.size.div_ceil(1024 * 1024),
            created_unix: now_unix(),
            cloned_from: src.name.clone(),
        };
        fs::create_dir_all(self.disk_dir(&d.id)).map_err(|e| e.to_string())?;
        map.write_file(&self.disk_map_path(&d.id))?;
        self.save_disk(&d)?;
        let _ = fsutil::sync_dir(&self.disks_dir());
        Ok(d)
    }

    /// Delete a pool disk. Refused while any VM attaches it.
    pub fn delete_disk(&self, id: &str) -> Result<(), String> {
        let d = self.read_disk(id)?;
        let users = self.disk_attached_by(id);
        if !users.is_empty() {
            let list: Vec<String> = users.iter().map(|(v, i, _)| format!("VM {v} disk{i}")).collect();
            return Err(format!("disk '{}' ({id}) is attached to {}; detach it there first", d.name, list.join(", ")));
        }
        let dir = self.disk_dir(id);
        fs::remove_dir_all(&dir).map_err(|e| format!("delete {}: {e}", dir.display()))?;
        let _ = fsutil::sync_dir(&self.disks_dir());
        Ok(())
    }

    /// Rename a pool disk (label only; attachments keep working by id).
    pub fn rename_disk(&self, id: &str, new_name: &str) -> Result<(), String> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err("disk name must not be empty".into());
        }
        let mut d = self.read_disk(id)?;
        d.name = new_name.to_string();
        self.save_disk(&d)
    }

    /// (vmid, disk index, readonly) of every VM that attaches pool disk `id`.
    pub fn disk_attached_by(&self, id: &str) -> Vec<(String, usize, bool)> {
        let mut out = Vec::new();
        let Ok(vms) = self.list_vms() else { return out };
        for m in vms {
            for (i, d) in m.disks.iter().enumerate() {
                if d.kind == DiskKind::Pool && d.disk.trim() == id {
                    out.push((m.id.clone(), i, d.readonly));
                }
            }
        }
        out
    }

    pub fn load_disk_map(&self, id: &str) -> Result<DiskMap, String> {
        DiskMap::read_file(&self.disk_map_path(id))
    }

    pub fn save_disk_map(&self, id: &str, map: &DiskMap) -> Result<(), String> {
        map.write_file(&self.disk_map_path(id))
    }

    // ---------- VM attachment → pool disk adapters ----------

    /// Pool disk id attached at `meta.disks[disk]`.
    pub fn vm_disk_id(&self, meta: &VmMeta, disk: usize) -> Result<String, String> {
        let d = meta.disks.get(disk).ok_or_else(|| format!("VM {} has no disk{disk}", meta.id))?;
        if d.kind != DiskKind::Pool {
            return Err(format!("disk{disk} of VM {} is not a pool disk", meta.id));
        }
        let id = d.disk.trim();
        if id.is_empty() {
            return Err(format!("disk{disk} of VM {} is not attached to a pool disk", meta.id));
        }
        Ok(id.to_string())
    }

    fn vm_disk_id_by_vmid(&self, vmid: &str, disk: usize) -> Result<String, String> {
        let meta = self.read_meta(vmid)?;
        self.vm_disk_id(&meta, disk)
    }

    pub fn load_map(&self, vmid: &str, disk: usize) -> Result<DiskMap, String> {
        let id = self.vm_disk_id_by_vmid(vmid, disk)?;
        self.load_disk_map(&id)
    }

    pub fn save_map(&self, vmid: &str, disk: usize, map: &DiskMap) -> Result<(), String> {
        let id = self.vm_disk_id_by_vmid(vmid, disk)?;
        self.save_disk_map(&id, map)
    }

    /// Load the map of a VM's attached pool disk (meta already in hand).
    pub fn load_map_for(&self, meta: &VmMeta, disk: usize) -> Result<DiskMap, String> {
        let id = self.vm_disk_id(meta, disk)?;
        self.load_disk_map(&id)
    }

    /// Create a zero map for an attachment if the pool disk's map is missing (defensive).
    pub fn ensure_map(&self, vmid: &str, disk: usize, size: u64) -> Result<(), String> {
        let id = self.vm_disk_id_by_vmid(vmid, disk)?;
        if !self.disk_map_path(&id).exists() {
            DiskMap::new(size).write_file(&self.disk_map_path(&id))?;
        }
        Ok(())
    }

    /// Pool disk indices of a VM's config.
    pub fn pool_disks(meta: &VmMeta) -> Vec<usize> {
        meta.disks
            .iter()
            .enumerate()
            .filter(|(_, d)| d.kind == DiskKind::Pool)
            .map(|(i, _)| i)
            .collect()
    }

    /// Resize the pool disk attached at (vmid, disk) (adapter).
    pub fn resize_disk(&self, vmid: &str, disk: usize, new_size: u64) -> Result<ResizeOutcome, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.resize_disk_id(&id, new_size)
    }

    /// Resize a pool disk: grow = extend the map; shrink = drop out-of-range blocks.
    /// Blocks are independent 64 KiB objects, so neither direction rewrites data
    /// (a partially trimmed last block is rewritten once; dropped blocks become dead
    /// objects for GC). Updates the pool disk meta (`size_mb`).
    pub fn resize_disk_id(&self, id: &str, new_size: u64) -> Result<ResizeOutcome, String> {
        let mut pd = self.read_disk(id)?;
        let mut map = self.load_disk_map(id)?;
        let old = map.size;
        if new_size == 0 {
            return Err("disk size must be > 0".into());
        }
        let out = if new_size == old {
            ResizeOutcome::Unchanged { size: old }
        } else if new_size > old {
            // if the old size ended inside a block, that block object is shorter than a full
            // block; pad it with zeros to the new full block length
            if old % map::BLOCK_BYTES != 0 {
                let last = old / map::BLOCK_BYTES;
                if let Some(h) = map.get(last) {
                    let mut full = self.objects.get(&h).map_err(|e| e.to_string())?;
                    let new_blen = ((new_size - last * map::BLOCK_BYTES).min(map::BLOCK_BYTES)) as usize;
                    if full.len() < new_blen {
                        full.resize(new_blen, 0);
                        let nh = self.objects.put(&full).map_err(|e| e.to_string())?;
                        map.set(last, Some(nh));
                    }
                }
            }
            map.size = new_size;
            map.validate()?;
            map.write_file(&self.disk_map_path(id))?;
            ResizeOutcome::Grown { from: old, to: new_size }
        } else {
            let keep = new_size.div_ceil(map::BLOCK_BYTES);
            let before = map.blocks.len();
            map.blocks.retain(|&(b, _)| b < keep);
            let dropped = before - map.blocks.len();
            // trim the last block if the new size ends inside it
            let last = keep - 1;
            let want = new_size - last * map::BLOCK_BYTES;
            if want < map::BLOCK_BYTES {
                if let Some(h) = map.get(last) {
                    let full = self.objects.get(&h).map_err(|e| e.to_string())?;
                    let trimmed = &full[..want as usize];
                    if crate::fsutil::all_zero(trimmed) {
                        map.set(last, None);
                    } else {
                        let nh = self.objects.put(trimmed).map_err(|e| e.to_string())?;
                        map.set(last, Some(nh));
                    }
                }
            }
            map.size = new_size;
            map.validate()?;
            map.write_file(&self.disk_map_path(id))?;
            ResizeOutcome::Shrunk { from: old, to: new_size, blocks_dropped: dropped }
        };
        pd.size_mb = new_size.div_ceil(1024 * 1024);
        self.save_disk(&pd)?;
        Ok(out)
    }

    pub fn auto_gc_if_needed(&self, cfg: &AutoGcConfig) -> Result<Option<gc::GcReport>, String> {
        if !cfg.auto_gc {
            return Ok(None);
        }
        let _lock = match fsutil::PoolLock::try_exclusive(&self.data_dir) {
            Ok(l) => l,
            Err(_) => return Ok(None), // a VM is still running (shared lock) or GC in progress
        };
        let st = self.stats()?;
        let threshold = cfg.threshold_mb.saturating_mul(1024 * 1024);
        if st.dead_bytes < threshold {
            return Ok(None);
        }
        let g = self.gc_locked()?;
        Ok(Some(g))
    }

    // ---------- stats ----------

    /// Compute pool stats: referenced objects from every pool disk map + snapshot map,
    /// store scan, per-disk attribution and dedup/compression figures.
    pub fn stats(&self) -> Result<PoolStats, String> {
        use std::collections::HashMap;
        let mut st = PoolStats::default();
        let vms = self.list_vms()?;
        st.vm_count = vms.len() as u64;
        let mut sizes: HashMap<object::Hash, u64> = HashMap::new();
        for (h, sz) in self.objects.list() {
            sizes.insert(h, sz);
        }
        st.objects_bytes = sizes.values().sum();
        let disks = self.list_disks();
        let mut per: Vec<DiskUsage> = disks.iter().map(|d| DiskUsage { disk_id: d.id.clone(), name: d.name.clone(), ..Default::default() }).collect();
        let idx_of = |id: &str| disks.iter().position(|d| d.id == id);
        for m in &vms {
            for i in Pool::pool_disks(m) {
                if let Ok(id) = self.vm_disk_id(m, i) {
                    if let Some(pi) = idx_of(&id) {
                        per[pi].attached_by.push(format!("{}:disk{i}{}", m.name, if m.disks[i].readonly { " (ro)" } else { "" }));
                    }
                }
            }
        }
        // hash -> (plaintext block len, disks referencing it)
        let mut refs: HashMap<object::Hash, (u64, Vec<u32>)> = HashMap::new();
        let mut add_ref = |h: object::Hash, raw: u64, users: &[u32]| {
            let ent = refs.entry(h).or_insert((raw, Vec::new()));
            if raw > ent.0 {
                ent.0 = raw;
            }
            for &u in users {
                if !ent.1.contains(&u) {
                    ent.1.push(u);
                }
            }
        };
        for (pi, pd) in disks.iter().enumerate() {
            if let Ok(map) = self.load_disk_map(&pd.id) {
                per[pi].logical = map.size;
                per[pi].blocks = map.blocks.len() as u64;
                st.logical += map.size;
                for &(b, h) in &map.blocks {
                    let raw = map.block_len(b);
                    per[pi].referenced_raw += raw;
                    st.referenced_raw_bytes += raw;
                    add_ref(h, raw, &[pi as u32]);
                }
            }
        }
        // snapshots pin objects; attribute them to the pool disk recorded in the snapshot meta
        for m in &vms {
            if let Ok(rd) = fs::read_dir(self.snapshots_dir(&m.id)) {
                for de in rd.flatten() {
                    let snap_disk_ids: Vec<Option<String>> = vm::load_meta(&de.path().join("meta"))
                        .map(|sm| sm.disks.iter().map(|d| if d.kind == DiskKind::Pool { Some(d.disk.clone()) } else { None }).collect())
                        .unwrap_or_default();
                    if let Ok(files) = fs::read_dir(de.path()) {
                        for fe in files.flatten() {
                            let n = fe.file_name();
                            let n = n.to_string_lossy();
                            if !(n.starts_with("disk") && n.ends_with(".map")) {
                                continue;
                            }
                            let d_idx: Option<usize> = n[4..n.len() - 4].parse().ok();
                            let owner: Option<usize> = d_idx
                                .and_then(|di| snap_disk_ids.get(di).cloned().flatten())
                                .and_then(|id| idx_of(&id));
                            if let Some(oi) = owner {
                                per[oi].snapshots += 1;
                            }
                            if let Ok(map) = DiskMap::read_file(&fe.path()) {
                                for &(b, h) in &map.blocks {
                                    let raw = map.block_len(b);
                                    add_ref(h, raw, &owner.map(|o| vec![o as u32]).unwrap_or_default());
                                }
                            }
                        }
                    }
                }
            }
        }
        // attribution: exclusive -> the disk, shared -> split (remainder to first)
        for (h, (raw, users)) in &refs {
            st.unique_raw_bytes += *raw;
            let sz = sizes.get(h).copied().unwrap_or(0);
            for &pi in users {
                if let Some(u) = per.get_mut(pi as usize) {
                    u.unique_raw += *raw;
                }
            }
            if users.is_empty() {
                continue;
            }
            if users.len() == 1 {
                st.exclusive_bytes += sz;
                per[users[0] as usize].physical += sz;
            } else {
                st.shared_bytes += sz;
                let share = sz / users.len() as u64;
                let rem = sz % users.len() as u64;
                for (idx, &pi) in users.iter().enumerate() {
                    if let Some(u) = per.get_mut(pi as usize) {
                        u.physical += share + if idx == 0 { rem } else { 0 };
                    }
                }
            }
        }
        // dead items: stored objects referenced by no map
        for (h, sz) in &sizes {
            st.object_count += 1;
            if !refs.contains_key(h) {
                st.dead_count += 1;
                st.dead_bytes += *sz;
            }
        }
        st.physical = st.objects_bytes;
        st.per_disk = per;
        Ok(st)
    }

    /// Start serving one VM's attached pool disks over NBD on `data/run/<vmid>.nbd`.
    /// Folds leftover deltas of write-attached disks first; takes per-disk locks.
    pub fn start_live(&self, vmid: &str) -> Result<LiveVm, String> {
        let meta = self.read_meta(vmid)?;
        self.validate_attachments(&meta)?;
        // one live instance per VM (GUI or CLI launcher): flock data/run/<vmid>.run.lock
        let lock_path = self.data_dir.join("run").join(format!("{vmid}.run.lock"));
        let run_lock = match try_vm_run_lock(&lock_path).map_err(|e| format!("vm run lock: {e}"))? {
            Some(f) => f,
            None => return Err(format!("VM {vmid} is already running (locked by another mymkvm)")),
        };
        // per-disk locks: exclusive for write attachments, shared for read-only ones
        let lockdir = self.data_dir.join("run");
        let mut disk_locks = Vec::new();
        for (i, d) in meta.disks.iter().enumerate() {
            if d.kind != DiskKind::Pool {
                continue;
            }
            let id = d.disk.trim();
            let lp = lockdir.join(format!("disk-{id}.lock"));
            match try_flock(&lp, !d.readonly).map_err(|e| format!("disk lock: {e}"))? {
                Some(f) => disk_locks.push(f),
                None => {
                    let name = self.read_disk(id).map(|p| p.name).unwrap_or_else(|_| id.to_string());
                    return Err(if d.readonly {
                        format!("disk{i} ('{name}') cannot be attached read-only: the disk is in use by another running VM")
                    } else {
                        format!("disk{i} ('{name}') is in use by another running VM (attached read-write or owner running)")
                    });
                }
            }
        }
        let mut disks = Vec::new();
        for (i, d) in meta.disks.iter().enumerate() {
            if d.kind != DiskKind::Pool {
                continue;
            }
            let id = d.disk.trim();
            let map = self.load_disk_map(id)?;
            let ld = nbd::LiveDisk::new_mode(
                format!("disk{i}"),
                i,
                map,
                self.disk_map_path(id),
                self.objects.clone(),
                nbd::FlushMode::parse(&meta.disk_flush),
                d.readonly,
            )
            .map_err(|e| format!("open live disk{i}: {e}"))?;
            disks.push(ld);
        }
        let socket = self.data_dir.join("run").join(format!("{vmid}.nbd"));
        let server = nbd::NbdServer::start(socket.clone(), disks.clone()).map_err(|e| format!("nbd server: {e}"))?;
        Ok(LiveVm { vmid: vmid.to_string(), socket, disks, server, _run_lock: Some(run_lock), _disk_locks: disk_locks })
    }
}

/// Try to take a non-blocking flock on `path` (exclusive or shared); `None` when held elsewhere.
fn try_flock(path: &Path, exclusive: bool) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::io::AsRawFd;
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).ok();
    }
    let f = std::fs::OpenOptions::new().create(true).read(true).write(true).open(path)?;
    let op = if exclusive { libc::LOCK_EX } else { libc::LOCK_SH } | libc::LOCK_NB;
    let r = unsafe { libc::flock(f.as_raw_fd(), op) };
    if r == 0 {
        Ok(Some(f))
    } else {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::WouldBlock {
            Ok(None)
        } else {
            Err(e)
        }
    }
}

/// Try to take an exclusive non-blocking flock on `path`; `None` when held elsewhere.
fn try_vm_run_lock(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    try_flock(path, true)
}

/// A running VM's live NBD service (one export per pool disk).
pub struct LiveVm {
    pub vmid: String,
    pub socket: PathBuf,
    pub disks: Vec<std::sync::Arc<nbd::LiveDisk>>,
    pub server: nbd::NbdServer,
    /// held while the VM is live (released on drop/stop)
    _run_lock: Option<std::fs::File>,
    /// per-disk map locks (exclusive for write disks, shared for read-only attachments)
    _disk_locks: Vec<std::fs::File>,
}

impl LiveVm {
    /// Stop the NBD server and commit all dirty blocks (ignores errors; see stop_and_commit).
    pub fn stop(self) {
        let _ = self.stop_and_commit();
    }

    /// Stop the NBD server and commit all dirty blocks; returns blocks written/cleared.
    pub fn stop_and_commit(mut self) -> Result<u64, String> {
        self.server.stop();
        let mut total = 0u64;
        let mut first_err: Option<String> = None;
        for d in &self.disks {
            match d.commit() {
                Ok(n) => total += n,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(total),
        }
    }

    pub fn flush_all(&self) {
        for d in &self.disks {
            let _ = d.commit();
        }
    }
}
