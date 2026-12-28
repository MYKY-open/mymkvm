//! VM configuration (TOML `meta`) and per-VM runtime lifecycle state.

use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DiskKind {
    /// Content-addressed chunk pool disk.
    Pool,
    /// Plain raw/qcow2 image file used directly by QEMU (R10).
    Image,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct DiskCfg {
    pub kind: DiskKind,
    /// Logical size for pool disks (MiB).
    #[serde(default)]
    pub size_mb: u64,
    /// Path for image disks (absolute or relative to data dir).
    #[serde(default)]
    pub path: String,
    /// Shared-disk source: "" = own disk; `vmid:diskidx` = use / clone another VM's pool disk.
    #[serde(default)]
    pub source: String,
    /// How `source` is used: `clone` (copy the map now, then independent) | `rw` (attach the
    /// source map read-write, exclusive while running) | `ro` (attach read-only, shareable).
    #[serde(default)]
    pub mode: String,
    /// Provenance label of a materialized clone (`vmid:diskidx`), informational only.
    #[serde(default)]
    pub cloned_from: String,
}

/// Parse a shared-disk source spec `vmid:diskidx`.
pub fn parse_source(s: &str) -> Option<(String, usize)> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (v, i) = s.split_once(':')?;
    let v = v.trim();
    if v.is_empty() {
        return None;
    }
    let idx: usize = i.trim().parse().ok()?;
    Some((v.to_string(), idx))
}

/// A pool disk resolved to the VM + disk index that owns its map file, with access mode.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedDisk {
    pub owner_vmid: String,
    pub owner_disk: usize,
    pub readonly: bool,
}

/// Follow `source` links (attach-rw / attach-ro) to the VM that owns the map file.
/// `load` reads a VM meta by id. A `mode = "clone"` entry must have been materialized first.
pub fn resolve_disk_ref<F: Fn(&str) -> Option<VmMeta>>(meta: &VmMeta, disk: usize, load: &F) -> Result<ResolvedDisk, String> {
    let mut cur_meta = meta.clone();
    let mut cur = disk;
    let mut ro = false;
    for _ in 0..8 {
        let d = cur_meta.disks.get(cur).ok_or_else(|| format!("VM {} has no disk{cur}", cur_meta.id))?;
        if d.kind != DiskKind::Pool {
            return Err(format!("disk{cur} of VM {} is not a pool disk", cur_meta.id));
        }
        let src = d.source.trim();
        let mode = d.mode.trim();
        match parse_source(src) {
            Some((vid, idx)) if mode != "clone" => {
                if mode != "rw" && mode != "ro" {
                    return Err(format!("disk{cur} of VM {}: unknown source mode '{mode}' (clone|rw|ro)", cur_meta.id));
                }
                if mode == "ro" {
                    ro = true;
                }
                let next = load(&vid).ok_or_else(|| format!("shared disk source {vid}:{idx} (from VM {}) not found", cur_meta.id))?;
                if next.id == cur_meta.id && idx == cur {
                    return Err(format!("disk{cur} of VM {} references itself", cur_meta.id));
                }
                cur_meta = next;
                cur = idx;
            }
            Some(_) => return Err(format!("disk{cur} of VM {}: unmaterialized clone source '{src}'", cur_meta.id)),
            None => {
                return Ok(ResolvedDisk { owner_vmid: cur_meta.id, owner_disk: cur, readonly: ro });
            }
        }
    }
    Err("disk source chain too deep (cycle?)".into())
}

impl DiskCfg {
    pub fn pool(size_mb: u64) -> DiskCfg {
        DiskCfg { kind: DiskKind::Pool, size_mb, path: String::new(), source: String::new(), mode: String::new(), cloned_from: String::new() }
    }
    pub fn image(path: impl Into<String>) -> DiskCfg {
        DiskCfg { kind: DiskKind::Image, size_mb: 0, path: path.into(), source: String::new(), mode: String::new(), cloned_from: String::new() }
    }
    /// True when this disk borrows another VM's map (attach-rw / attach-ro; not clones).
    pub fn is_attached(&self) -> bool {
        self.kind == DiskKind::Pool && parse_source(&self.source).is_some() && self.mode.trim() != "clone"
    }
    /// True when this disk is a not-yet-materialized clone request.
    pub fn is_pending_clone(&self) -> bool {
        self.kind == DiskKind::Pool && parse_source(&self.source).is_some() && self.mode.trim() == "clone"
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct VmMeta {
    pub id: String,
    pub name: String,
    /// Guest arch = suffix of `qemu-system-<arch>` (x86_64, aarch64, ...).
    pub arch: String,
    /// QEMU machine type; empty = `default_machine(arch)`.
    #[serde(default)]
    pub machine: String,
    /// CPU model; empty = `default_cpu(arch)`.
    #[serde(default)]
    pub cpu: String,
    pub ram_mb: u64,
    pub vcpus: u32,
    /// "auto" (SeaBIOS on x86, edk2 blob on arm) | "ovmf" (x86 UEFI) | absolute blob path.
    #[serde(default = "default_firmware")]
    pub firmware: String,
    /// Disk controller: "virtio" (default) | "sata" (AHCI/IDE, works in Win7/Vista without drivers).
    #[serde(default = "default_disk_bus")]
    pub disk_bus: String,
    /// Guest flush handling: "safe" (default, fdatasync on every guest flush) | "lazy"
    /// (ignore guest flushes, sync at shutdown/fold; fastest on USB) | "debounce"
    /// (sync at most every 5 s).
    #[serde(default = "default_disk_flush")]
    pub disk_flush: String,
    /// NIC model: "virtio" (default) | "e1000e" | "e1000" | "rtl8139".
    /// (Windows has no in-box virtio-net driver -> pick e1000e/rtl8139 there.)
    #[serde(default = "default_nic_model")]
    pub nic_model: String,
    /// USB passthrough (usb-host) devices on a USB3 controller: "vendorid:productid" hex,
    /// e.g. "046d:c52b". Needs read/write access to /dev/bus/usb/... on the host.
    #[serde(default)]
    pub usb_hosts: Vec<String>,
    /// Raw extra QEMU arguments appended verbatim to the command line (advanced escape hatch).
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Pin vCPU threads one-per-physical-core (needs vcpus <= host physical cores).
    #[serde(default = "default_true")]
    pub pin_vcpus: bool,
    /// Emulated GPU: "std" (VGA, default) | "virtio" | "virtio-gl" | "vmware" | "ramfb" | "none".
    #[serde(default = "default_gpu")]
    pub gpu: String,
    /// Display output: "sdl" (default) | "sdl-gl" (OpenGL/virgl) | "none" (headless).
    #[serde(default = "default_display")]
    pub display: String,
    /// SDL window scaling: "fit" (default, QEMU behaviour) | "pixel" (1:1 centred, no scaling)
    /// | "integer" (largest integer multiple that fits). Needs the patched QEMU build.
    #[serde(default = "default_window_scale")]
    pub window_scale: String,
    #[serde(default)]
    pub disks: Vec<DiskCfg>,
    /// ISO path attached as CD-ROM (no ISO library; plain path field).
    #[serde(default)]
    pub cdrom: Option<String>,
    /// Boot CD-ROM before hard disk.
    #[serde(default)]
    pub boot_cdrom_first: bool,
    /// slirp hostfwd rules, e.g. "tcp::2222-:22".
    #[serde(default)]
    pub hostfwd: Vec<String>,
    /// Audio device via QEMU -audiodev sdl (default off).
    #[serde(default)]
    pub audio: bool,
    /// Legacy serial flag (kept for old metas): log to data/logs/<vmid>-serial.log.
    #[serde(default)]
    pub serial: bool,
    /// Input devices: "auto" (PS/2 on x86, USB keyboard+tablet elsewhere) | "usb" | "ps2".
    #[serde(default = "default_input")]
    pub input: String,
    /// Serial console: "off" | "file" (log file) | "window" (QEMU vc text window).
    /// Empty = fall back to the legacy `serial` bool.
    #[serde(default)]
    pub serial_mode: String,
    /// virtio-serial guest agent channel (default off; only useful with an agent in the guest).
    #[serde(default)]
    pub guest_agent: bool,
}

fn default_firmware() -> String {
    "auto".into()
}
fn default_disk_bus() -> String {
    "virtio".into()
}
fn default_nic_model() -> String {
    "virtio".into()
}
fn default_disk_flush() -> String {
    "safe".into()
}
fn default_input() -> String {
    "auto".into()
}
fn default_gpu() -> String {
    "std".into()
}
fn default_display() -> String {
    "sdl".into()
}
fn default_window_scale() -> String {
    "fit".into()
}
fn default_true() -> bool {
    true
}

impl VmMeta {
    /// Effective serial console mode: "off" | "file" | "window".
    pub fn serial_mode(&self) -> &str {
        match self.serial_mode.trim() {
            "" => {
                if self.serial {
                    "file"
                } else {
                    "off"
                }
            }
            other => other,
        }
    }

    /// New VM defaults: one vCPU per host physical core, 2 GiB RAM, 20 GiB pool disk.
    pub fn new_default(id: String, name: String, arch: String) -> VmMeta {
        let cores = host_cpu_topology().0.clamp(1, 64) as u32;
        VmMeta {
            id,
            name,
            arch,
            machine: String::new(),
            cpu: String::new(),
            ram_mb: 2048,
            vcpus: cores,
            firmware: default_firmware(),
            disk_bus: default_disk_bus(),
            disk_flush: default_disk_flush(),
            nic_model: default_nic_model(),
            usb_hosts: Vec::new(),
            extra_args: Vec::new(),
            pin_vcpus: true,
            gpu: default_gpu(),
            display: default_display(),
            window_scale: default_window_scale(),
            disks: vec![DiskCfg::pool(20480)],
            cdrom: None,
            boot_cdrom_first: false,
            hostfwd: Vec::new(),
            audio: false,
            serial: false,
            serial_mode: String::new(),
            input: default_input(),
            guest_agent: false,
        }
    }
}

pub fn to_toml<T: Serialize>(v: &T) -> Result<String, String> {
    toml::to_string_pretty(v).map_err(|e| e.to_string())
}

pub fn from_toml<'a, T: Deserialize<'a>>(s: &'a str) -> Result<T, String> {
    toml::from_str(s).map_err(|e| e.to_string())
}

pub fn load_meta(path: &Path) -> Result<VmMeta, String> {
    let s = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    from_toml(&s)
}

pub fn save_meta(path: &Path, meta: &VmMeta) -> Result<(), String> {
    let s = to_toml(meta)?;
    crate::fsutil::atomic_write(path, s.as_bytes()).map_err(|e| e.to_string())
}

// ---------- arch tables ----------

/// All guest arches the build wizard offers: (qemu binary suffix, configure target, display label).
pub const ARCHES: &[(&str, &str, &str)] = &[
    ("x86_64", "x86_64-softmmu", "x86_64"),
    ("i386", "i386-softmmu", "i386"),
    ("aarch64", "aarch64-softmmu", "aarch64"),
    ("arm", "arm-softmmu", "arm"),
    ("riscv64", "riscv64-softmmu", "riscv64"),
    ("ppc64", "ppc64-softmmu", "ppc64 / ppc64le"),
    ("s390x", "s390x-softmmu", "s390x"),
    ("loongarch64", "loongarch64-softmmu", "loongarch64"),
];

pub fn target_for_arch(arch: &str) -> Option<&'static str> {
    ARCHES.iter().find(|(a, _, _)| *a == arch).map(|(_, t, _)| *t)
}

pub fn arch_for_target(target: &str) -> Option<&'static str> {
    ARCHES.iter().find(|(_, t, _)| *t == target).map(|(a, _, _)| *a)
}

pub fn default_machine(arch: &str) -> &'static str {
    match arch {
        "x86_64" | "i386" => "q35",
        "aarch64" | "arm" | "riscv64" | "loongarch64" => "virt",
        "s390x" => "s390-ccw-virtio",
        "ppc64" => "pseries",
        _ => "virt",
    }
}

/// CPU default: "host" when KVM can be used, else "max".
pub fn default_cpu(arch: &str, kvm: bool) -> &'static str {
    if !kvm {
        return "max";
    }
    match arch {
        "x86_64" | "i386" => "host",
        _ => "max",
    }
}

/// True when QEMU device names on this arch live on a PCI bus (q35/pc/virt all expose PCIe).
pub fn arch_uses_pci(arch: &str) -> bool {
    matches!(arch, "x86_64" | "i386" | "aarch64" | "riscv64" | "loongarch64")
}

// ---------- runtime state ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VmState {
    Stopped,
    Starting,
    Running,
    Stopping,
    /// Folding delta into the map.
    Folding,
}

impl VmState {
    pub fn label(&self) -> &'static str {
        match self {
            VmState::Stopped => "stopped",
            VmState::Starting => "starting",
            VmState::Running => "running",
            VmState::Stopping => "stopping",
            VmState::Folding => "folding",
        }
    }
    pub fn is_running(&self) -> bool {
        !matches!(self, VmState::Stopped)
    }
}

/// Host CPU topology: (physical cores, logical threads), parsed from /proc/cpuinfo.
/// Falls back to `available_parallelism` when the file is missing.
pub fn host_cpu_topology() -> (usize, usize) {
    let logical = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let Ok(txt) = std::fs::read_to_string("/proc/cpuinfo") else { return (logical, logical) };
    let mut threads = 0usize;
    let mut cores: Vec<(u32, u32)> = Vec::new();
    let mut phys = u32::MAX;
    let mut core = u32::MAX;
    for line in txt.lines() {
        let l = line.trim();
        if l.is_empty() {
            if core != u32::MAX {
                cores.push((phys, core));
            }
            phys = u32::MAX;
            core = u32::MAX;
            continue;
        }
        if let Some(v) = l.strip_prefix("processor") {
            if v.contains(':') {
                threads += 1;
            }
        } else if let Some(v) = l.strip_prefix("physical id") {
            phys = v.trim_start_matches(|c: char| c == ':' || c.is_whitespace()).trim().parse().unwrap_or(u32::MAX);
        } else if let Some(v) = l.strip_prefix("core id") {
            core = v.trim_start_matches(|c: char| c == ':' || c.is_whitespace()).trim().parse().unwrap_or(u32::MAX);
        }
    }
    if core != u32::MAX {
        cores.push((phys, core));
    }
    cores.sort_unstable();
    cores.dedup();
    let physical = if cores.is_empty() { threads.max(1) } else { cores.len() };
    (physical, threads.max(logical.min(threads)).max(1))
}

/// Host CPU ids that are the first thread of each physical core (sorted) — for vCPU pinning.
/// Prefers sysfs `thread_siblings_list`, falls back to /proc/cpuinfo (physical id, core id).
pub fn host_physical_cpus() -> Vec<usize> {
    let mut out: Vec<usize> = Vec::new();
    if let Ok(rd) = std::fs::read_dir("/sys/devices/system/cpu") {
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with("cpu") || !name[3..].chars().all(|c| c.is_ascii_digit()) {
                continue;
            }
            let Ok(cpu) = name[3..].parse::<usize>() else { continue };
            let Ok(sib) = std::fs::read_to_string(e.path().join("topology/thread_siblings_list")) else { continue };
            let first = parse_cpu_list_first(sib.trim());
            if let Some(f) = first {
                if f == cpu {
                    out.push(cpu);
                }
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    if out.is_empty() {
        // fallback: /proc/cpuinfo grouping by (physical id, core id)
        if let Ok(txt) = std::fs::read_to_string("/proc/cpuinfo") {
            let mut seen: Vec<(u32, u32)> = Vec::new();
            let mut cur_proc: usize = 0;
            let mut phys = u32::MAX;
            let mut core = u32::MAX;
            let flush = |proc: usize, phys: u32, core: u32, seen: &mut Vec<(u32, u32)>, out: &mut Vec<usize>| {
                if core != u32::MAX && !seen.contains(&(phys, core)) {
                    seen.push((phys, core));
                    out.push(proc);
                }
            };
            for line in txt.lines() {
                let l = line.trim();
                if l.is_empty() {
                    flush(cur_proc, phys, core, &mut seen, &mut out);
                    phys = u32::MAX;
                    core = u32::MAX;
                    continue;
                }
                if let Some(v) = l.strip_prefix("processor") {
                    if v.contains(':') {
                        cur_proc = v.trim_start_matches(|c: char| c == ':' || c.is_whitespace()).trim().parse().unwrap_or(0);
                    }
                } else if let Some(v) = l.strip_prefix("physical id") {
                    phys = v.trim_start_matches(|c: char| c == ':' || c.is_whitespace()).trim().parse().unwrap_or(u32::MAX);
                } else if let Some(v) = l.strip_prefix("core id") {
                    core = v.trim_start_matches(|c: char| c == ':' || c.is_whitespace()).trim().parse().unwrap_or(u32::MAX);
                }
            }
            flush(cur_proc, phys, core, &mut seen, &mut out);
            out.sort_unstable();
            out.dedup();
        }
    }
    if out.is_empty() {
        out.push(0);
    }
    out
}

/// First cpu id in a sysfs cpu-list string like "0-1", "2,6-7".
fn parse_cpu_list_first(s: &str) -> Option<usize> {
    let first = s.split(',').next()?.trim();
    if let Some((a, _b)) = first.split_once('-') {
        a.trim().parse::<usize>().ok()
    } else {
        first.parse::<usize>().ok()
    }
}

/// Random 8-hex VM id.
pub fn random_vm_id(existing: &[String]) -> String {
    use std::io::Read;
    for _ in 0..64 {
        let mut b = [0u8; 4];
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut b);
        }
        let id: String = b.iter().map(|x| format!("{x:02x}")).collect();
        if !existing.iter().any(|e| e == &id) {
            return id;
        }
    }
    // fallback: time-based
    format!("{:08x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos())
}

/// Validate snapshot names: [A-Za-z0-9._-]+, not empty, no leading dot.
pub fn valid_snapshot_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && !n.starts_with('.')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_toml_roundtrip() {
        let mut m = VmMeta::new_default("deadbeef".into(), "test".into(), "aarch64".into());
        m.cdrom = Some("/tmp/x.iso".into());
        m.hostfwd.push("tcp::2222-:22".into());
        m.disks.push(DiskCfg::image("images/foo.qcow2"));
        let s = to_toml(&m).unwrap();
        let back: VmMeta = from_toml(&s).unwrap();
        assert_eq!(m, back);
    }

    #[test]
    fn defaults_match_decisions() {
        let m = VmMeta::new_default("id".into(), "n".into(), "x86_64".into());
        assert_eq!(m.vcpus as usize, host_cpu_topology().0.clamp(1, 64));
        assert!(m.pin_vcpus);
        assert_eq!(m.ram_mb, 2048);
        assert_eq!(m.disks, vec![DiskCfg::pool(20480)]);
        assert!(!m.audio);
        assert!(!m.serial);
        assert_eq!(m.firmware, "auto");
    }

    #[test]
    fn target_tables() {
        assert_eq!(target_for_arch("aarch64"), Some("aarch64-softmmu"));
        assert_eq!(arch_for_target("ppc64-softmmu"), Some("ppc64"));
        assert_eq!(target_for_arch("nope"), None);
    }

    #[test]
    fn snapshot_names() {
        assert!(valid_snapshot_name("before-upgrade_1.2"));
        assert!(!valid_snapshot_name(""));
        assert!(!valid_snapshot_name("../x"));
        assert!(!valid_snapshot_name(".hidden"));
    }

    #[test]
    fn topology_and_physical_cpus() {
        let (cores, threads) = host_cpu_topology();
        assert!(cores >= 1 && threads >= cores, "core/thread topology: {cores}/{threads}");
        let phys = host_physical_cpus();
        assert_eq!(phys.len(), cores, "one physical-cpu entry per core: {phys:?} vs cores={cores}");
        assert!(phys.windows(2).all(|w| w[0] < w[1]), "sorted unique: {phys:?}");
        assert_eq!(parse_cpu_list_first("0-1"), Some(0));
        assert_eq!(parse_cpu_list_first("6,10-11"), Some(6));
        assert_eq!(parse_cpu_list_first("4"), Some(4));
    }

    #[test]
    fn ids_are_unique_hex8() {
        let mut v = vec![];
        for _ in 0..8 {
            let id = random_vm_id(&v);
            assert_eq!(id.len(), 8);
            assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
            v.push(id);
        }
    }
}
