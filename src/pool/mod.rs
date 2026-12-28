//! The pool ("logical superblock"): one shared content-addressed object store for all VMs,
//! per-VM-per-disk extent maps, append-only delta logs, offline GC, manual snapshots.
//!
//! On-disk layout (under `data/pool/`):
//! ```text
//! manifest                  # pool id, cdc params, algo, generation
//! objects/<aa>/<blake3hex>  # compressed chunk files (immutable)
//! vms/<vmid>/meta           # VM config (TOML)
//! vms/<vmid>/disk<N>.map    # extent map per disk
//! vms/<vmid>/disk<N>.delta-<seq>.log
//! vms/<vmid>/snapshots/<name>/{meta, disk<N>.map}
//! ```

pub mod cache;
pub mod chunker;
pub mod delta;
pub mod fold;
pub mod gc;
pub mod img;
pub mod map;
pub mod nbd;
pub mod object;
pub mod seg;
pub mod snapshot;
pub mod trim;

use crate::fsutil;
use crate::paths::Paths;
use crate::vm::{self, DiskKind, VmMeta};
use chunker::CdcParams;
use map::{DiskMap, Extent as DiskMapExtent};
use object::ObjectStore;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const MANIFEST_VERSION: u32 = 1;
/// NBD min/preferred block size advertised.
pub const BLOCK_SIZE: u64 = 4096;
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
    pub cdc: CdcParams,
    /// Compression algo id name (objects carry their own algo id byte).
    pub algo: String,
    pub generation: u64,
    pub created_unix: u64,
    /// Storage mode chosen at pool creation: "chunked" (content-addressed, dedup) or
    /// "flat" (append-only segment records, no dedup, ~1x writes — good for USB).
    #[serde(default = "d_mode_chunked")]
    pub mode: String,
}

fn d_mode_chunked() -> String {
    "chunked".into()
}

#[derive(Clone)]
pub struct Pool {
    pub data_dir: PathBuf,
    pub root: PathBuf,
    pub objects: ObjectStore,
    pub segs: seg::SegStore,
    pub manifest: Manifest,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PoolStats {
    /// Sum of logical guest disk sizes (pool disks).
    pub logical: u64,
    /// Bytes in objects/ (compressed).
    pub objects_bytes: u64,
    /// Bytes in unfolded delta logs.
    pub delta_bytes: u64,
    /// physical = objects_bytes + delta_bytes
    pub physical: u64,
    /// Bytes of objects referenced by no live map / snapshot map.
    pub dead_bytes: u64,
    pub object_count: u64,
    pub dead_count: u64,
    pub vm_count: u64,
    /// Uncompressed bytes of unique referenced objects (for the dedup+compression ratio).
    pub live_raw_bytes: u64,
    /// Sum of all extent bytes through the live maps (counts repeats: bytes before dedup).
    pub referenced_raw_bytes: u64,
    /// Uncompressed bytes of unique referenced objects (after dedup).
    pub unique_raw_bytes: u64,
    /// Compressed bytes of objects referenced by 2+ VMs (or VM + snapshot elsewhere).
    pub shared_bytes: u64,
    /// Compressed bytes of objects referenced by exactly one VM.
    pub exclusive_bytes: u64,
    /// Per-VM attribution (chart data).
    pub per_vm: Vec<VmUsage>,
}

/// One row of the per-VM pool usage chart.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VmUsage {
    pub vmid: String,
    pub name: String,
    /// logical guest disk size (pool disks)
    pub logical: u64,
    /// sum of extent bytes in this VM's live maps (with repeated references)
    pub referenced_raw: u64,
    /// unique uncompressed object bytes this VM references (live + snapshot maps)
    pub unique_raw: u64,
    /// compressed pool bytes attributed to this VM (exclusive full + shared split)
    pub physical: u64,
    pub disks: u64,
    pub snapshots: u64,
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
    /// Open the pool at `data_dir/pool`, initializing directories + manifest if absent
    /// (mode defaults to "chunked").
    pub fn open_or_init(data_dir: &Path) -> Result<Pool, String> {
        Pool::open_or_init_mode(data_dir, None)
    }

    /// Like [`Pool::open_or_init`], but when the manifest does not exist yet the pool is
    /// created with `mode` ("chunked" or "flat"; default "chunked").
    pub fn open_or_init_mode(data_dir: &Path, mode: Option<&str>) -> Result<Pool, String> {
        let root = data_dir.join("pool");
        for d in [root.clone(), root.join("objects"), root.join("segments"), root.join("vms"), root.join("tmp")] {
            fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        // clean temp leftovers anywhere under the pool (objects/<aa>/, vms/<vmid>/, snapshots/, ...)
        fsutil::cleanup_tmp_tree(&root);
        let mpath = root.join("manifest");
        let manifest = if mpath.is_file() {
            let s = fs::read_to_string(&mpath).map_err(|e| format!("{}: {e}", mpath.display()))?;
            vm::from_toml::<Manifest>(&s).map_err(|e| format!("bad pool manifest: {e}"))?
        } else {
            let mode = match mode.unwrap_or("chunked") {
                "flat" => "flat",
                "chunked" => "chunked",
                other => return Err(format!("unknown pool mode '{other}' (use chunked|flat)")),
            };
            let m = Manifest {
                version: MANIFEST_VERSION,
                pool_id: random_hex(8),
                cdc: CdcParams::default(),
                algo: "zstd".into(),
                generation: 0,
                created_unix: now_unix(),
                mode: mode.into(),
            };
            let s = vm::to_toml(&m)?;
            fsutil::atomic_write(&mpath, s.as_bytes()).map_err(|e| e.to_string())?;
            m
        };
        if manifest.version != MANIFEST_VERSION {
            return Err(format!("unsupported pool manifest version {}", manifest.version));
        }
        manifest.cdc.validate()?;
        if manifest.mode != "chunked" && manifest.mode != "flat" {
            return Err(format!("unknown pool mode '{}' in manifest", manifest.mode));
        }
        let objects = ObjectStore::new(root.join("objects"));
        let segs = seg::SegStore::new(root.join("segments"));
        Ok(Pool { data_dir: data_dir.to_path_buf(), root, objects, segs, manifest })
    }

    pub fn from_paths(paths: &Paths) -> Result<Pool, String> {
        Pool::open_or_init(&paths.data)
    }

    /// True for append-only flat mode (no chunking/dedup, segments + compaction).
    pub fn is_flat(&self) -> bool {
        self.manifest.mode == "flat"
    }

    /// Backing used to resolve map extents to bytes.
    pub fn backing(&self) -> map::Backing<'_> {
        map::Backing { objects: &self.objects, segs: &self.segs }
    }

    pub fn segments_dir(&self) -> PathBuf {
        self.root.join("segments")
    }

    /// Switch the storage mode of an empty pool (first-run choice). Refuses when the pool
    /// already has VMs, objects or segments.
    pub fn set_mode_if_empty(&mut self, mode: &str) -> Result<(), String> {
        if mode != "chunked" && mode != "flat" {
            return Err(format!("unknown pool mode '{mode}'"));
        }
        if !self.list_vms()?.is_empty() {
            return Err("pool is not empty (has VMs) — mode can only be chosen for a fresh pool".into());
        }
        if !self.objects.list().is_empty() {
            return Err("pool is not empty (has objects)".into());
        }
        if !self.segs.list().is_empty() {
            return Err("pool is not empty (has segments)".into());
        }
        self.manifest.mode = mode.to_string();
        self.write_manifest()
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

    /// Create VM dir, write meta and initial (all-zero) maps for pool disks.
    pub fn create_vm(&self, meta: &VmMeta) -> Result<(), String> {
        if meta.id.is_empty() || !meta.id.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err("bad vm id".into());
        }
        if crate::vm::target_for_arch(&meta.arch).is_none() {
            return Err(format!("unknown arch {}", meta.arch));
        }
        let dir = self.vm_dir(&meta.id);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let mut m = meta.clone();
        // write meta first (clone materialization needs to resolve foreign sources via meta files)
        self.save_meta(&m)?;
        self.materialize_clones(&mut m)?;
        self.save_meta(&m)?;
        Ok(())
    }

    /// Other VMs' disks that reference `vmid` as their source (attach-rw/ro or pending clone).
    pub fn disk_refs_to(&self, vmid: &str) -> Vec<(String, usize, String)> {
        let mut out = Vec::new();
        let Ok(vms) = self.list_vms() else { return out };
        for m in vms {
            if m.id == vmid {
                continue;
            }
            for (i, d) in m.disks.iter().enumerate() {
                if let Some((sv, _)) = crate::vm::parse_source(&d.source) {
                    if sv == vmid {
                        out.push((m.id.clone(), i, d.source.clone()));
                    }
                }
            }
        }
        out
    }

    /// Delete a VM dir entirely. Objects it referenced become dead until GC.
    /// Refused while another VM attaches one of this VM's disks (would break that VM).
    pub fn delete_vm(&self, vmid: &str) -> Result<(), String> {
        let dir = self.vm_dir(vmid);
        if !dir.is_dir() {
            return Err(format!("no such VM {vmid}"));
        }
        let refs = self.disk_refs_to(vmid);
        if !refs.is_empty() {
            let list: Vec<String> = refs.iter().map(|(v, i, s)| format!("VM {v} disk{i} ← {s}")).collect();
            return Err(format!("VM {vmid} has disks shared with other VMs ({}); detach them first", list.join(", ")));
        }
        fs::remove_dir_all(&dir).map_err(|e| format!("delete {}: {e}", dir.display()))?;
        let _ = fsutil::sync_dir(&self.vms_dir());
        Ok(())
    }

    // ---------- maps ----------

    pub fn load_map(&self, vmid: &str, disk: usize) -> Result<DiskMap, String> {
        DiskMap::read_file(&self.map_path(vmid, disk))
    }

    pub fn save_map(&self, vmid: &str, disk: usize, map: &DiskMap) -> Result<(), String> {
        map.write_file(&self.map_path(vmid, disk))
    }

    /// Create an all-zero map for a disk if it does not exist yet (newly appended disk).
    pub fn ensure_map(&self, vmid: &str, disk: usize, size: u64) -> Result<(), String> {
        if !self.map_path(vmid, disk).exists() {
            DiskMap::new(size).write_file(&self.map_path(vmid, disk))?;
        }
        Ok(())
    }

    /// Resolve a pool disk to the VM + index that owns its map file (follows attach sources).
    pub fn resolve_disk(&self, meta: &VmMeta, disk: usize) -> Result<crate::vm::ResolvedDisk, String> {
        crate::vm::resolve_disk_ref(meta, disk, &|id| self.read_meta(id).ok())
    }

    /// Map file path of a pool disk after resolving shared sources.
    pub fn resolved_map_path(&self, meta: &VmMeta, disk: usize) -> Result<PathBuf, String> {
        let r = self.resolve_disk(meta, disk)?;
        Ok(self.map_path(&r.owner_vmid, r.owner_disk))
    }

    /// Load a pool disk's map, following shared sources.
    pub fn load_map_for(&self, meta: &VmMeta, disk: usize) -> Result<DiskMap, String> {
        DiskMap::read_file(&self.resolved_map_path(meta, disk)?)
    }

    /// Write a pool disk's map at its resolved location (owner map for attached disks).
    pub fn save_map_for(&self, meta: &VmMeta, disk: usize, map: &DiskMap) -> Result<(), String> {
        map.write_file(&self.resolved_map_path(meta, disk)?)
    }

    /// Validate + apply shared-disk entries of `meta` before it is saved:
    /// - pending `clone` disks: copy the source map into this VM's own `diskN.map`, then make
    ///   the config a normal own disk (`cloned_from` keeps the provenance label);
    /// - attached `rw`/`ro` disks: drop any stale own map file, sync `size_mb` from the source;
    /// - own pool disks: create a zero map when missing.
    pub fn materialize_clones(&self, meta: &mut VmMeta) -> Result<(), String> {
        for i in 0..meta.disks.len() {
            let d = meta.disks[i].clone();
            if d.kind != DiskKind::Pool {
                continue;
            }
            let src = d.source.trim().to_string();
            let mode = d.mode.trim().to_string();
            if src.is_empty() {
                // own disk: make sure a map exists
                if !self.map_path(&meta.id, i).exists() {
                    DiskMap::new(d.size_mb.max(1) * 1024 * 1024).write_file(&self.map_path(&meta.id, i))?;
                }
                continue;
            }
            let (vid, idx) = crate::vm::parse_source(&src)
                .ok_or_else(|| format!("disk{i}: bad source '{src}' (expected vmid:disk)"))?;
            let src_meta = self.read_meta(&vid).map_err(|_| format!("disk{i}: source VM {vid} not found"))?;
            let r = self.resolve_disk(&src_meta, idx).map_err(|e| format!("disk{i}: {e}"))?;
            if r.owner_vmid == meta.id && r.owner_disk == i {
                return Err(format!("disk{i}: cannot reference itself"));
            }
            match mode.as_str() {
                "clone" => {
                    let map = self.load_map(&r.owner_vmid, r.owner_disk)?;
                    let mb = map.size.div_ceil(1024 * 1024);
                    map.write_file(&self.map_path(&meta.id, i))?;
                    let dir = self.vm_dir(&meta.id);
                    for (_, p) in delta::list_segments(&dir, i) {
                        let _ = std::fs::remove_file(p);
                    }
                    let d = &mut meta.disks[i];
                    d.size_mb = mb;
                    d.cloned_from = src;
                    d.source.clear();
                    d.mode.clear();
                }
                "rw" | "ro" => {
                    let size = self.load_map(&r.owner_vmid, r.owner_disk).map(|m| m.size).unwrap_or(0);
                    let _ = std::fs::remove_file(self.map_path(&meta.id, i));
                    let d = &mut meta.disks[i];
                    if size > 0 {
                        d.size_mb = size.div_ceil(1024 * 1024);
                    }
                    d.cloned_from.clear();
                }
                other => return Err(format!("disk{i}: unknown source mode '{other}' (clone|rw|ro)")),
            }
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

    /// True while the VM has unfolded delta segments (crash leftovers / not yet folded).
    pub fn has_deltas(&self, vmid: &str, disk: usize) -> bool {
        !delta::list_segments(&self.vm_dir(vmid), disk).is_empty()
    }

    /// Auto-GC after a fold: if enabled, dead objects exceed the threshold and no VM holds the
    /// pool (exclusive lock is free), run GC. Returns `None` when skipped (disabled / below
    /// threshold / another VM is running).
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

    /// Compute pool stats: referenced set from live maps + snapshot maps, store scan, delta
    /// sizes, per-VM attribution and dedup/compression figures.
    pub fn stats(&self) -> Result<PoolStats, String> {
        use std::collections::HashMap;
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        enum RefKey {
            Obj(object::Hash),
            Rec(u64, u64),
        }
        let mut st = PoolStats::default();
        let vms = self.list_vms()?;
        st.vm_count = vms.len() as u64;
        let mut sizes: HashMap<RefKey, u64> = HashMap::new();
        let mut logical_by_key: HashMap<RefKey, u64> = HashMap::new();
        if self.is_flat() {
            let mut seg_total: u64 = 0;
            let mut seg_rec_bytes: u64 = 0;
            for (id, path, filesize) in self.segs.list() {
                seg_total += filesize;
                let (recs, _) = seg::scan_records(&path).map_err(|e| format!("scan {}: {e}", path.display()))?;
                for (off, span, llen, zero) in recs {
                    seg_rec_bytes += span;
                    if !zero {
                        let k = RefKey::Rec(id, off);
                        sizes.insert(k, span);
                        logical_by_key.insert(k, llen);
                    }
                }
            }
            st.objects_bytes = seg_total;
            // bytes not part of any parsed record (torn tail / padding) are dead space
            st.dead_bytes += seg_total.saturating_sub(seg_rec_bytes);
        } else {
            for (h, sz) in self.objects.list() {
                sizes.insert(RefKey::Obj(h), sz);
            }
            st.objects_bytes = sizes.values().sum();
        }
        let key_of = |e: &DiskMapExtent| -> RefKey {
            match e.eref {
                map::ExtentRef::Obj(h) => RefKey::Obj(h),
                map::ExtentRef::Seg { seg: id, off, .. } => RefKey::Rec(id, off),
            }
        };
        let mut refs: HashMap<RefKey, (u64, Vec<u32>)> = HashMap::new();
        let mut per: Vec<VmUsage> = Vec::with_capacity(vms.len());
        for (vi, m) in vms.iter().enumerate() {
            let mut u = VmUsage { vmid: m.id.clone(), name: m.name.clone(), ..Default::default() };
            for i in Pool::pool_disks(m) {
                u.disks += 1;
                if m.disks[i].is_attached() {
                    // attached from another VM: its bytes are accounted under the owner
                    continue;
                }
                if let Ok(map) = self.load_map_for(m, i) {
                    u.logical += map.size;
                    st.logical += map.size;
                    for e in &map.extents {
                        u.referenced_raw += e.len;
                        st.referenced_raw_bytes += e.len;
                        let ent = refs.entry(key_of(e)).or_insert((e.len, Vec::new()));
                        if !ent.1.contains(&(vi as u32)) {
                            ent.1.push(vi as u32);
                        }
                    }
                }
                for (_, p) in delta::list_segments(&self.vm_dir(&m.id), i) {
                    st.delta_bytes += fs::metadata(&p).map(|md| md.len()).unwrap_or(0);
                }
            }
            if let Ok(rd) = fs::read_dir(self.snapshots_dir(&m.id)) {
                for de in rd.flatten() {
                    u.snapshots += 1;
                    if let Ok(files) = fs::read_dir(de.path()) {
                        for fe in files.flatten() {
                            let n = fe.file_name();
                            let n = n.to_string_lossy();
                            if n.starts_with("disk") && n.ends_with(".map") {
                                if let Ok(map) = DiskMap::read_file(&fe.path()) {
                                    for e in &map.extents {
                                        let ent = refs.entry(key_of(e)).or_insert((e.len, Vec::new()));
                                        if !ent.1.contains(&(vi as u32)) {
                                            ent.1.push(vi as u32);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            per.push(u);
        }
        // attribution: exclusive -> owner, shared -> split (remainder to first)
        for (k, (raw, users)) in &refs {
            let logical = logical_by_key.get(k).copied().unwrap_or(*raw);
            st.unique_raw_bytes += logical;
            let sz = sizes.get(k).copied().unwrap_or(0);
            for &vi in users {
                if let Some(u) = per.get_mut(vi as usize) {
                    u.unique_raw += logical;
                }
            }
            let n = users.len();
            if n == 0 {
                continue;
            }
            if n == 1 {
                st.exclusive_bytes += sz;
                per[users[0] as usize].physical += sz;
            } else {
                st.shared_bytes += sz;
                let share = sz / n as u64;
                let rem = sz % n as u64;
                for (idx, &vi) in users.iter().enumerate() {
                    if let Some(u) = per.get_mut(vi as usize) {
                        u.physical += share + if idx == 0 { rem } else { 0 };
                    }
                }
            }
        }
        // dead items: stored items referenced by no map
        for (k, sz) in &sizes {
            st.object_count += 1;
            if !refs.contains_key(k) {
                st.dead_count += 1;
                st.dead_bytes += *sz;
            }
        }
        st.physical = st.objects_bytes + st.delta_bytes;
        st.live_raw_bytes = st.unique_raw_bytes;
        st.per_vm = per;
        Ok(st)
    }

    /// Start serving one VM's pool disks over NBD on `data/run/<vmid>.nbd`.
    /// Folds any leftover deltas first so reads see a clean base map.
    pub fn start_live(&self, vmid: &str) -> Result<LiveVm, String> {
        let meta = self.read_meta(vmid)?;
        // one live instance per VM (GUI or CLI launcher): flock data/run/<vmid>.run.lock
        let lock_path = self.data_dir.join("run").join(format!("{vmid}.run.lock"));
        let run_lock = match try_vm_run_lock(&lock_path).map_err(|e| format!("vm run lock: {e}"))? {
            Some(f) => f,
            None => return Err(format!("VM {vmid} is already running (locked by another mymkvm)")),
        };
        // resolve every pool disk to its owning map (shared/attached disks point at another VM)
        let mut resolved = Vec::new();
        for d in Pool::pool_disks(&meta) {
            let r = self.resolve_disk(&meta, d)?;
            resolved.push((d, r));
        }
        // per-disk locks: attached-rw / own disks hold an exclusive lock on the owning map;
        // read-only attachments take a shared lock (multiple readers ok, no writer while reading)
        let lockdir = self.data_dir.join("run");
        let mut disk_locks = Vec::new();
        for (d, r) in &resolved {
            let lp = lockdir.join(format!("disk-{}-{}.lock", r.owner_vmid, r.owner_disk));
            match try_flock(&lp, !r.readonly).map_err(|e| format!("disk lock: {e}"))? {
                Some(f) => disk_locks.push(f),
                None => {
                    return Err(if r.readonly {
                        format!(
                            "disk{d} ({}:{}) cannot be attached read-only: the disk is in use by another running VM",
                            r.owner_vmid, r.owner_disk
                        )
                    } else {
                        format!("disk{d} ({}:{}) is in use by another running VM (attached or owner running)", r.owner_vmid, r.owner_disk)
                    });
                }
            }
        }
        // stale deltas from a crash / earlier run: fold them into the map first
        self.fold_vm(vmid)?;
        let mut disks = Vec::new();
        for (d, r) in &resolved {
            let map = self.load_map(&r.owner_vmid, r.owner_disk)?;
            let export = format!("disk{d}");
            let ld = nbd::LiveDisk::new_mode(
                export,
                *d,
                map,
                self.objects.clone(),
                self.segs.clone(),
                self.is_flat(),
                nbd::FlushMode::parse(&meta.disk_flush),
                self.vm_dir(vmid),
                r.readonly,
            )
            .map_err(|e| format!("open live delta for disk{d}: {e}"))?;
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
    pub fn stop(mut self) {
        self.server.stop();
    }
    pub fn flush_all(&self) {
        for d in &self.disks {
            let _ = d.flush();
        }
    }
}
