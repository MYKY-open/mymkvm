//! Build the QEMU command line for a VM config and spawn QEMU as a child of mymkvm.
//! Child gets PR_SET_PDEATHSIG=SIGKILL so no orphan QEMU survives a mymkvm crash.

use crate::net;
use crate::paths::Paths;
use crate::qemu::{firmware, probe};
use crate::vm::{self, DiskKind, VmMeta};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

pub struct RunCtx {
    /// `data/run/<vmid>.nbd` (needed when the VM has pool disks).
    pub nbd_socket: PathBuf,
    pub qmp_socket: PathBuf,
    pub qga_socket: PathBuf,
    pub serial_log: PathBuf,
    pub kvm: bool,
}

impl RunCtx {
    pub fn for_vm(paths: &Paths, vmid: &str) -> RunCtx {
        RunCtx {
            nbd_socket: paths.run().join(format!("{vmid}.nbd")),
            qmp_socket: paths.run().join(format!("{vmid}.qmp")),
            qga_socket: paths.run().join(format!("{vmid}.qga.sock")),
            serial_log: paths.logs().join(format!("{vmid}-serial.log")),
            kvm: kvm_available(),
        }
    }
}

pub fn kvm_available() -> bool {
    std::fs::OpenOptions::new().read(true).write(true).open("/dev/kvm").is_ok()
}

/// Resolve a VM-relative path (e.g. images/foo.iso) against the data dir.
pub fn resolve_vm_path(paths: &Paths, p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        pb
    } else {
        paths.data.join(pb)
    }
}

#[derive(Debug, Clone)]
pub enum FirmwareMode {
    /// No explicit firmware flags: QEMU's built-in default for the machine
    /// (SeaBIOS on x86, SLOF on ppc64 pseries, s390-ccw on s390x).
    Builtin,
    /// edk2 pflash pair (code + writable vars).
    Pflash { code: PathBuf, vars: PathBuf },
    /// Custom combined blob via `-bios`.
    BiosBlob(PathBuf),
}

/// Decide firmware handling for a VM. `prepare_vars` is called to materialize the
/// per-VM vars copy when pflash is used (create dirs/copy as needed).
pub fn resolve_firmware(paths: &Paths, meta: &VmMeta, vm_dir: &Path) -> Result<FirmwareMode, String> {
    let fw = meta.firmware.trim();
    let arch = meta.arch.as_str();
    let pflash_mode = |fw_arch: &str| -> Result<FirmwareMode, String> {
        let code = firmware::code_fd(paths, fw_arch);
        let vars = firmware::vars_fd(paths, fw_arch);
        if !code.is_file() || !vars.is_file() {
            return Err(format!(
                "firmware blobs for {fw_arch} missing under {} (run firmware fetch in the QEMU Build tab)",
                paths.firmware().display()
            ));
        }
        let vars_copy = firmware::ensure_vars_copy(paths, fw_arch, vm_dir)?;
        Ok(FirmwareMode::Pflash { code, vars: vars_copy })
    };
    match fw {
        "" | "auto" => match arch {
            "x86_64" | "i386" | "ppc64" | "s390x" => Ok(FirmwareMode::Builtin),
            "aarch64" | "riscv64" | "loongarch64" => pflash_mode(arch),
            other => Err(format!(
                "no default firmware for {other}; set a custom firmware blob path in VM config"
            )),
        },
        "seabios" | "bios" => {
            if matches!(arch, "x86_64" | "i386") {
                Ok(FirmwareMode::Builtin)
            } else {
                Err(format!("SeaBIOS is x86-only (guest arch {arch})"))
            }
        }
        "ovmf" | "uefi" => {
            if matches!(arch, "x86_64" | "i386") {
                pflash_mode("x86_64")
            } else {
                pflash_mode(arch)
            }
        }
        custom => {
            let p = resolve_vm_path(paths, custom);
            if !p.is_file() {
                return Err(format!("custom firmware blob not found: {}", p.display()));
            }
            Ok(FirmwareMode::BiosBlob(p))
        }
    }
}

/// Parse a USB passthrough spec "VID:PID" (hex, 0x optional) into (vendorid, productid).
pub fn parse_usb_spec(spec: &str) -> Result<(u16, u16), String> {
    let t = spec.trim();
    let (v, p) = t
        .split_once(':')
        .ok_or_else(|| format!("usb device '{t}': expected vendorid:productid (hex), e.g. 046d:c52b"))?;
    let strip = |x: &str| x.trim().trim_start_matches("0x").to_string();
    let vid = u16::from_str_radix(&strip(v), 16).map_err(|_| format!("usb device '{t}': bad vendor id '{v}'"))?;
    let pid = u16::from_str_radix(&strip(p), 16).map_err(|_| format!("usb device '{t}': bad product id '{p}'"))?;
    Ok((vid, pid))
}

/// CPU pinning plan for a VM: host physical-core cpu ids for the vCPUs.
/// Empty when pinning is off or `vcpus` exceeds the host's physical core count.
pub fn pin_plan(meta: &VmMeta) -> Vec<usize> {
    if !meta.pin_vcpus {
        return Vec::new();
    }
    let phys = vm::host_physical_cpus();
    let n = meta.vcpus.max(1) as usize;
    if n > phys.len() {
        return Vec::new();
    }
    phys[..n].to_vec()
}

fn set_thread_affinity(tid: i32, cpu: usize) -> std::io::Result<()> {
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        libc::CPU_SET(cpu, &mut set);
        if libc::sched_setaffinity(tid, std::mem::size_of::<libc::cpu_set_t>(), &set) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Pin QEMU vCPU threads (named "CPU <n>/KVM" or "CPU <n>/TCG") one-per-physical-core.
/// QEMU creates the vCPU threads during startup, so this runs in the background and polls
/// /proc/<pid>/task until every vCPU thread is pinned (or ~10 s pass).
pub fn pin_vcpu_threads(pid: i32, cpus: Vec<usize>) {
    if cpus.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let mut pinned = vec![false; cpus.len()];
        for _ in 0..200 {
            let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return };
            for e in rd.flatten() {
                let tid: i32 = match e.file_name().to_string_lossy().parse() {
                    Ok(t) => t,
                    Err(_) => continue,
                };
                let Ok(comm) = std::fs::read_to_string(e.path().join("comm")) else { continue };
                let comm = comm.trim();
                let Some(rest) = comm.strip_prefix("CPU ") else { continue };
                let Some((n, _kind)) = rest.split_once('/') else { continue };
                let Ok(n) = n.parse::<usize>() else { continue };
                if n >= cpus.len() || pinned[n] {
                    continue;
                }
                if set_thread_affinity(tid, cpus[n]).is_ok() {
                    pinned[n] = true;
                }
            }
            if pinned.iter().all(|p| *p) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
}

/// Build the full QEMU argv (argv[0] is the qemu binary path).
pub fn build_argv(paths: &Paths, meta: &VmMeta, ctx: &RunCtx) -> Result<Vec<String>, String> {
    net::validate_all(&meta.hostfwd)?;
    let arch = meta.arch.as_str();
    if vm::target_for_arch(arch).is_none() {
        return Err(format!("unknown guest arch {arch}"));
    }
    let bin = probe::qemu_bin(paths, arch);
    if !bin.is_file() {
        return Err(format!("qemu-system-{arch} not built yet ({} missing)", bin.display()));
    }
    let pci = vm::arch_uses_pci(arch);
    let kvm = ctx.kvm && matches!(arch, "x86_64" | "i386");
    let mut a: Vec<String> = Vec::new();
    a.push(bin.display().to_string());
    a.push("-name".into());
    a.push(meta.name.replace(',', " "));
    let machine = if meta.machine.trim().is_empty() {
        vm::default_machine(arch).to_string()
    } else {
        meta.machine.trim().to_string()
    };
    a.extend(["-machine".to_string(), machine]);
    // TCG guests (non-x86): translation-block cache size is per-VM (`tcg_tb_size_mb`,
    // default 1 GiB; 0 = let QEMU pick min(1 GiB, host RAM/8)).
    let accel = if kvm {
        "kvm".to_string()
    } else if meta.tcg_tb_size_mb == 0 {
        "tcg".to_string()
    } else {
        format!("tcg,tb-size={}", meta.tcg_tb_size_mb)
    };
    a.extend(["-accel".to_string(), accel]);
    let cpu = if meta.cpu.trim().is_empty() {
        vm::default_cpu(arch, kvm).to_string()
    } else {
        meta.cpu.trim().to_string()
    };
    a.extend(["-cpu".to_string(), cpu]);
    a.extend(["-smp".to_string(), meta.vcpus.max(1).to_string()]);
    a.extend(["-m".to_string(), format!("{}M", meta.ram_mb.max(64))]);

    // display output + emulated GPU
    let gpu = meta.gpu.trim();
    let gl = meta.display.trim() == "sdl-gl" || gpu == "virtio-gl";
    match meta.display.trim() {
        "none" => a.extend(["-display".to_string(), "none".into()]),
        _ => {
            if gl {
                a.extend(["-display".to_string(), "sdl,gl=on".into()]);
            } else {
                a.extend(["-display".to_string(), "sdl".into()]);
            }
        }
    }
    let gpu_dev: Option<&str> = match gpu {
        "none" => None,
        "virtio" => Some(if pci { "virtio-vga" } else { "virtio-gpu-device" }),
        "virtio-gl" => Some(if pci { "virtio-vga-gl" } else { "virtio-gpu-gl-device" }),
        "vmware" => Some(if pci { "vmware-svga" } else { "ramfb" }),
        "ramfb" => Some("ramfb"),
        _ => Some(if pci { "VGA" } else { "ramfb" }),
    };
    if let Some(dev) = gpu_dev {
        a.extend(["-device".to_string(), dev.to_string()]);
    }

    // disks
    let is_x86 = matches!(arch, "x86_64" | "i386");
    // lazy flush mode: tell QEMU the disk has no write cache flush requirement (BDRV_O_NO_FLUSH)
    let cache_mode = if meta.disk_flush.trim() == "lazy" { "unsafe" } else { "writeback" };
    let sata = meta.disk_bus.trim() == "sata" && is_x86;
    let mut next_ide = 0usize;
    let mut pool_disks = 0usize;
    // virtio-blk: run the block data path on its own iothread so guest I/O (pool NBD
    // client / image files) does not share the main loop + BQL with the vCPU threads.
    if !sata && !meta.disks.is_empty() {
        a.extend(["-object".to_string(), "iothread,id=io0".into()]);
    }
    for (i, d) in meta.disks.iter().enumerate() {
        let disk_dev = |id: &str, bootidx: usize, next_ide: &mut usize| -> String {
            if sata {
                let bus = *next_ide;
                *next_ide += 1;
                format!("ide-hd,drive={id},bus=ide.{bus},bootindex={bootidx}")
            } else if pci {
                format!("virtio-blk-pci,drive={id},bootindex={bootidx},iothread=io0")
            } else {
                format!("virtio-blk-device,drive={id},bootindex={bootidx},iothread=io0")
            }
        };
        match d.kind {
            DiskKind::Pool => {
                pool_disks += 1;
                let export = format!("disk{i}");
                let url = format!("nbd+unix:///{export}?socket={}", ctx.nbd_socket.display());
                let id = format!("d{i}");
                // pool disks are named pool-level objects; validate the attachment and check
                // whether it is attached read-only
                let did = d.disk.trim();
                if did.is_empty() {
                    return Err(format!("disk{i}: no pool disk selected (create one in the Pool tab first)"));
                }
                if !paths.data.join("pool").join("disks").join(did).join("disk.toml").is_file() {
                    return Err(format!("disk{i}: pool disk {did} not found"));
                }
                let ro = d.readonly;
                a.push("-drive".into());
                if ro {
                    a.push(format!("file={url},if=none,id={id},format=raw,readonly=on"));
                } else {
                    a.push(format!(
                        "file={url},if=none,id={id},format=raw,cache={cache_mode},discard=unmap,detect-zeroes=unmap"
                    ));
                }
                let bootidx = if i == 0 && !meta.boot_cdrom_first { 1 } else { 3 + i };
                let dev = disk_dev(&id, bootidx, &mut next_ide);
                a.extend(["-device".to_string(), dev]);
            }
            DiskKind::Image => {
                let p = resolve_vm_path(paths, &d.path);
                if !p.is_file() {
                    return Err(format!("disk image not found: {}", p.display()));
                }
                let fmt = crate::pool::img::sniff_format(&p)?;
                let id = format!("d{i}");
                a.push("-drive".into());
                a.push(format!("file={},if=none,id={id},format={fmt},cache={cache_mode}", p.display()));
                let bootidx = if pool_disks == 0 && i == 0 && !meta.boot_cdrom_first { 1 } else { 3 + i };
                let dev = disk_dev(&id, bootidx, &mut next_ide);
                a.extend(["-device".to_string(), dev]);
            }
        }
    }
    if meta.disks.is_empty() {
        // allow empty VMs (ISO/live boot)
    }

    // USB passthrough: validate specs, one USB3 (xhci) controller shared with the CD-ROM if needed
    let mut usb_devs: Vec<(u16, u16)> = Vec::new();
    for spec in &meta.usb_hosts {
        if spec.trim().is_empty() {
            continue;
        }
        usb_devs.push(parse_usb_spec(spec)?);
    }
    // Input devices: "auto" = PS/2 on x86 (machine default), USB keyboard+tablet on machines
    // without PS/2 (aarch64/riscv64/loongarch64/arm); "usb" forces USB input; "ps2" adds nothing.
    let usb_input = match meta.input.trim() {
        "usb" => true,
        "ps2" | "none" => false,
        _ => !is_x86 && matches!(arch, "aarch64" | "riscv64" | "loongarch64" | "arm"),
    };
    // CD-ROM (plain ISO path field). x86 guests get an IDE/ATAPI drive (Win7 has no xHCI driver).
    let cdrom_needs_xhci = meta.cdrom.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some() && !is_x86;
    if cdrom_needs_xhci || !usb_devs.is_empty() || usb_input {
        a.extend(["-device".to_string(), "qemu-xhci,id=xhci".into()]);
    }
    if usb_input {
        a.extend(["-device".to_string(), "usb-kbd,bus=xhci.0".into()]);
        a.extend(["-device".to_string(), "usb-tablet,bus=xhci.0".into()]);
    }
    if let Some(iso) = meta.cdrom.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let p = resolve_vm_path(paths, iso);
        if !p.is_file() {
            return Err(format!("ISO not found: {}", p.display()));
        }
        let bootidx = if meta.boot_cdrom_first { 0 } else { 5 };
        a.push("-drive".into());
        a.push(format!("file={},media=cdrom,readonly=on,if=none,id=cd0", p.display()));
        if is_x86 {
            let bus = next_ide;
            a.extend(["-device".to_string(), format!("ide-cd,drive=cd0,bus=ide.{bus},bootindex={bootidx}")]);
        } else {
            a.extend(["-device".to_string(), format!("usb-storage,bus=xhci.0,drive=cd0,bootindex={bootidx}")]);
        }
    }
    for (vid, pid) in &usb_devs {
        a.extend([
            "-device".to_string(),
            format!("usb-host,bus=xhci.0,vendorid=0x{vid:04x},productid=0x{pid:04x}"),
        ]);
    }

    // network: one slirp NIC (model per VM; Windows has no in-box virtio-net driver)
    a.extend(["-netdev".to_string(), net::netdev_arg(&meta.hostfwd)]);
    let netdev = if !pci {
        "virtio-net-device"
    } else {
        match meta.nic_model.trim() {
            "e1000" => "e1000",
            "e1000e" => "e1000e",
            "rtl8139" => "rtl8139",
            _ => "virtio-net-pci",
        }
    };
    a.extend(["-device".to_string(), format!("{netdev},netdev=n0,mac={}", net::mac_for(&meta.id))]);

    // audio (per-VM toggle, default off): QEMU's own SDL audio
    if meta.audio {
        a.extend(["-audiodev".to_string(), "sdl,id=snd0".into()]);
        if matches!(arch, "x86_64" | "i386") {
            a.extend(["-device".to_string(), "intel-hda".into()]);
            a.extend(["-device".to_string(), "hda-duplex,audiodev=snd0".into()]);
        } else {
            let dev = if pci { "virtio-snd-pci" } else { "virtio-snd-device" };
            a.extend(["-device".to_string(), format!("{dev},audiodev=snd0")]);
        }
    }

    // firmware
    let vm_dir = paths.pool().join("vms").join(&meta.id);
    match resolve_firmware(paths, meta, &vm_dir)? {
        FirmwareMode::Builtin => {}
        FirmwareMode::Pflash { code, vars } => {
            a.push("-drive".into());
            a.push(format!("if=pflash,format=raw,unit=0,readonly=on,file={}", code.display()));
            a.push("-drive".into());
            a.push(format!("if=pflash,format=raw,unit=1,file={}", vars.display()));
        }
        FirmwareMode::BiosBlob(p) => {
            a.extend(["-bios".to_string(), p.display().to_string()]);
        }
    }

    // QMP (used for ACPI powerdown on stop)
    a.extend([
        "-qmp".to_string(),
        format!("unix:{},server=on,wait=off", ctx.qmp_socket.display()),
    ]);

    // guest agent channel (optional agent inside the guest)
    if meta.guest_agent {
        a.extend([
            "-chardev".to_string(),
            format!("socket,id=qga0,path={},server=on,wait=off", ctx.qga_socket.display()),
        ]);
        let vs = if pci { "virtio-serial-pci" } else { "virtio-serial-device" };
        a.extend(["-device".to_string(), format!("{vs},id=vser0")]);
        a.extend([
            "-device".to_string(),
            "virtserialport,chardev=qga0,name=org.qemu.guest_agent.0,bus=vser0.0".into(),
        ]);
    }

    // serial console (per-VM): off | file log | QEMU text-console window (vc)
    match meta.serial_mode() {
        "file" => {
            a.extend(["-serial".to_string(), format!("file:{}", ctx.serial_log.display())]);
        }
        "window" => {
            a.extend(["-serial".to_string(), "vc".into()]);
        }
        _ => {}
    }

    // advanced escape hatch: raw extra QEMU args appended verbatim
    for arg in &meta.extra_args {
        let arg = arg.trim();
        if !arg.is_empty() {
            a.push(arg.to_string());
        }
    }

    Ok(a)
}

/// Spawn QEMU with parent-death signal and Wayland SDL.
pub fn spawn_qemu(argv: &[String]) -> Result<Child, String> {
    spawn_qemu_with_env(argv, &[])
}

/// Same as [`spawn_qemu`] plus extra environment variables (e.g. MYMKVM_SDL_SCALE).
pub fn spawn_qemu_with_env(argv: &[String], envs: &[(String, String)]) -> Result<Child, String> {
    spawn_qemu_full(argv, envs, None)
}

/// Like [`spawn_qemu_with_env`], with QEMU's stdout+stderr redirected into `log` (GUI: so a
/// failed start is visible in the app instead of vanishing into a hidden terminal).
pub fn spawn_qemu_with_env_log(argv: &[String], envs: &[(String, String)], log: Option<&std::path::Path>) -> Result<Child, String> {
    spawn_qemu_full(argv, envs, log)
}

fn spawn_qemu_full(argv: &[String], envs: &[(String, String)], log: Option<&std::path::Path>) -> Result<Child, String> {
    if argv.is_empty() {
        return Err("empty argv".into());
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        cmd.env("SDL_VIDEODRIVER", "wayland");
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Some(lp) = log {
        if let Some(dir) = lp.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(f) = std::fs::File::create(lp) {
            if let Ok(f2) = f.try_clone() {
                cmd.stdout(std::process::Stdio::from(f));
                cmd.stderr(std::process::Stdio::from(f2));
            }
        }
    }
    unsafe {
        cmd.pre_exec(|| {
            // die with mymkvm: no orphan QEMUs
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| format!("spawn {}: {e}", argv[0]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::DiskCfg;

    fn paths(name: &str) -> (Paths, PathBuf) {
        let d = std::env::temp_dir().join(format!("mymkvm-run-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = Paths::from_data(&d);
        p.create_all().unwrap();
        // fake built qemu binaries
        std::fs::create_dir_all(p.qemu_inst().join("bin")).unwrap();
        for a in ["x86_64", "aarch64"] {
            let bin = p.qemu_inst().join("bin").join(format!("qemu-system-{a}"));
            std::fs::write(&bin, "#!/bin/true\n").unwrap();
        }
        (p, d)
    }

    /// Fake pool disk object on disk + attachment cfg for argv tests.
    fn fake_disk(p: &Paths, id: &str) -> crate::vm::DiskCfg {
        let dir = p.data.join("pool").join("disks").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("disk.toml"), format!("id = \"{id}\"\nname = \"d-{id}\"\nsize_mb = 20480\n")).unwrap();
        crate::vm::DiskCfg::attach(id)
    }

    fn ctx(p: &Paths, vmid: &str, kvm: bool) -> RunCtx {
        let mut c = RunCtx::for_vm(p, vmid);
        c.kvm = kvm;
        c
    }

    #[test]
    fn x86_argv_shape() {
        let (p, d) = paths("x86");
        let mut m = VmMeta::new_default("aabbccdd".into(), "win".into(), "x86_64".into());
        m.disks = vec![fake_disk(&p, "dd000001")];
        m.vcpus = 2;
        m.hostfwd.push("tcp::2222-:22".into());
        let c = ctx(&p, &m.id, true);
        let a = build_argv(&p, &m, &c).unwrap();
        let s = a.join(" ");
        assert!(s.contains("qemu-system-x86_64"));
        assert!(s.contains("-machine q35"));
        assert!(s.contains("-accel kvm"));
        assert!(s.contains("-cpu host"));
        assert!(s.contains("-smp 2"));
        assert!(s.contains("-m 2048M"));
        assert!(s.contains("-display sdl"));
        assert!(s.contains("nbd+unix:///disk0?socket="));
        // x86 defaults avoid virtio (no guest drivers needed): SATA disk + e1000e NIC
        assert!(s.contains("ide-hd,drive=d0,bus=ide.0,bootindex=1"), "{s}");
        assert!(s.contains("e1000e,netdev=n0,mac=52:54:00:"), "{s}");
        assert!(!s.contains("virtio-blk") && !s.contains("virtio-net"), "{s}");
        assert!(s.contains("hostfwd=tcp::2222-:22"));
        assert!(s.contains("-qmp unix:"));
        // guest agent channel is off by default
        assert!(!s.contains("org.qemu.guest_agent.0"));
        assert!(!s.contains("virtio-serial"));
        assert!(!s.contains("-audiodev"));
        assert!(!s.contains(" -serial "));
        assert!(!s.contains("pflash"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn aarch64_needs_edk2_and_pflash() {
        let (p, d) = paths("arm");
        let m = VmMeta::new_default("11223344".into(), "arm".into(), "aarch64".into());
        let c = ctx(&p, &m.id, true);
        // no firmware fetched -> clear error
        let err = build_argv(&p, &m, &c).unwrap_err();
        assert!(err.contains("firmware"), "err was: {err}");
        // fake firmware present
        let fw = p.firmware().join("aarch64");
        std::fs::create_dir_all(&fw).unwrap();
        std::fs::write(fw.join("code.fd"), b"CODE").unwrap();
        std::fs::write(fw.join("vars.fd"), b"VARS").unwrap();
        let a = build_argv(&p, &m, &c).unwrap();
        let s = a.join(" ");
        assert!(s.contains("-machine virt"));
        assert!(s.contains("if=pflash,format=raw,unit=0,readonly=on"));
        assert!(s.contains("efivars.fd"), "vars copy expected: {s}");
        assert!(s.contains("-cpu max"));
        // kvm only applies to x86 host guests; TCG gets a larger TB cache (default 1 GiB)
        assert!(s.contains("-accel tcg,tb-size=1024"), "{s}");
        // no disks -> no iothread object
        assert!(!s.contains("iothread"), "{s}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn tcg_tb_size_adjustable_and_virtio_iothread() {
        let (p, d) = paths("tbsize");
        let fw = p.firmware().join("aarch64");
        std::fs::create_dir_all(&fw).unwrap();
        std::fs::write(fw.join("code.fd"), b"CODE").unwrap();
        std::fs::write(fw.join("vars.fd"), b"VARS").unwrap();
        let mut m = VmMeta::new_default("99aabbcc".into(), "arm".into(), "aarch64".into());
        m.disks = vec![fake_disk(&p, "dd000009")];
        let c = ctx(&p, &m.id, false);
        // default 1024 MiB; virtio-blk device runs on the iothread
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-accel tcg,tb-size=1024"), "{s}");
        assert!(s.contains("-object iothread,id=io0"), "{s}");
        assert!(s.contains("virtio-blk-pci,drive=d0,bootindex=1,iothread=io0"), "{s}");
        // user-adjustable
        m.tcg_tb_size_mb = 2048;
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-accel tcg,tb-size=2048"), "{s}");
        // 0 = QEMU's own default: plain -accel tcg, no tb-size
        m.tcg_tb_size_mb = 0;
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-accel tcg -cpu max"), "{s}");
        assert!(!s.contains("tb-size"), "{s}");
        // x86 SATA disks stay on IDE and get no iothread
        let mut x = VmMeta::new_default("aabb0011".into(), "x".into(), "x86_64".into());
        x.disks = vec![fake_disk(&p, "dd00000a")];
        let c = ctx(&p, &x.id, false);
        let s = build_argv(&p, &x, &c).unwrap().join(" ");
        assert!(s.contains("ide-hd,drive=d0,bus=ide.0,bootindex=1"), "{s}");
        assert!(!s.contains("iothread"), "{s}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn toggles_audio_serial_cdrom_image_disk() {
        let (p, d) = paths("toggles");
        let mut m = VmMeta::new_default("55667788".into(), "t".into(), "x86_64".into());
        m.audio = true;
        m.serial = true;
        m.boot_cdrom_first = true;
        let iso = p.images().join("x.iso");
        std::fs::write(&iso, b"iso").unwrap();
        m.cdrom = Some("images/x.iso".into());
        let img = p.images().join("disk.qcow2");
        std::fs::write(&img, b"QFI\xfbxxxx").unwrap();
        m.disks = vec![fake_disk(&p, "dd000002")];
        m.disks.push(DiskCfg::image("images/disk.qcow2"));
        let c = ctx(&p, &m.id, false);
        let a = build_argv(&p, &m, &c).unwrap();
        let s = a.join(" ");
        assert!(s.contains("-audiodev sdl,id=snd0"));
        assert!(s.contains("hda-duplex,audiodev=snd0"));
        assert!(s.contains(&format!("-serial file:{}", p.logs().join("55667788-serial.log").display())));
        assert!(s.contains("ide-cd,drive=cd0,bus=ide.2,bootindex=0"), "x86 cdrom goes on IDE (after 2 sata disks): {s}");
        assert!(!s.contains("usb-storage"));
        assert!(s.contains("format=qcow2"));
        assert!(s.contains("ide-hd,drive=d1,bus=ide.1,bootindex=4"), "{s}");
        // disk0 must not claim bootindex=1 when cdrom boots first
        assert!(s.contains("ide-hd,drive=d0,bus=ide.0,bootindex=3"), "{s}");
        assert!(s.contains("-accel tcg"));
        assert!(s.contains("-cpu max"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn gpu_and_display_modes() {
        let (p, d) = paths("gpu");
        let mut m = VmMeta::new_default("dd11ee22".into(), "g".into(), "x86_64".into());
        let c = ctx(&p, &m.id, false);
        // default: std VGA + SDL window
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-display sdl") && s.contains("-device VGA"), "{s}");
        // virtio gpu, plain sdl (no gl)
        m.gpu = "virtio".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-device virtio-vga") && s.contains("-display sdl"));
        assert!(!s.contains("gl=on"));
        // virtio-gl forces OpenGL display
        m.gpu = "virtio-gl".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-device virtio-vga-gl") && s.contains("-display sdl,gl=on"), "{s}");
        // vmware svga
        m.gpu = "vmware".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-device vmware-svga") && !s.contains("gl=on"), "{s}");
        // headless: no display device, display none
        m.gpu = "none".into();
        m.display = "none".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-display none"), "{s}");
        assert!(!s.contains("-device VGA") && !s.contains("virtio-vga") && !s.contains("vmware-svga"), "{s}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn disk_flush_modes_set_qemu_cache() {
        let (p, d) = paths("flush");
        let mut m = VmMeta::new_default("ee11ff22".into(), "f".into(), "x86_64".into());
        m.disks = vec![fake_disk(&p, "dd000003")];
        let c = ctx(&p, &m.id, false);
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("cache=writeback"), "{s}");
        m.disk_flush = "lazy".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("cache=unsafe"), "{s}");
        assert!(!s.contains("cache=writeback"));
        m.disk_flush = "debounce".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("cache=writeback"), "{s}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn serial_modes_and_nonx86_usb_input() {
        let (p, d) = paths("sermodes");
        // fake riscv64 binary + edk2 blobs for the argv check
        std::fs::write(p.qemu_inst().join("bin").join("qemu-system-riscv64"), "#!/bin/true\n").unwrap();
        let fw = p.firmware().join("riscv64");
        std::fs::create_dir_all(&fw).unwrap();
        std::fs::write(fw.join("code.fd"), b"CODE").unwrap();
        std::fs::write(fw.join("vars.fd"), b"VARS").unwrap();
        let mut m = VmMeta::new_default("aa11bb44".into(), "s".into(), "riscv64".into());
        let c = ctx(&p, &m.id, false);
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        // non-x86 gets USB keyboard + tablet on an xhci controller (no PS/2 there)
        assert!(s.contains("qemu-xhci,id=xhci"), "{s}");
        assert!(s.contains("usb-kbd,bus=xhci.0"), "{s}");
        assert!(s.contains("usb-tablet,bus=xhci.0"), "{s}");
        assert!(!s.contains("-serial"), "{s}");
        // serial to QEMU text-console window
        m.serial_mode = "window".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("-serial vc"), "{s}");
        // serial to log file
        m.serial_mode = "file".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains(&format!("-serial file:{}", p.logs().join("aa11bb44-serial.log").display())), "{s}");
        // legacy flag still maps to file log when serial_mode is empty
        m.serial_mode = String::new();
        m.serial = true;
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains(&format!("-serial file:{}", p.logs().join("aa11bb44-serial.log").display())), "{s}");
        // input dropdown: ps2 adds nothing on non-x86; usb forces USB input on x86
        m.serial_mode = "off".into();
        m.input = "ps2".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(!s.contains("usb-kbd") && !s.contains("qemu-xhci"), "{s}");
        m.input = "auto".into();
        // x86 keeps PS/2: no extra USB input devices by default
        let mut x = VmMeta::new_default("aa11bb45".into(), "x".into(), "x86_64".into());
        let cx = ctx(&p, &x.id, false);
        let sx = build_argv(&p, &x, &cx).unwrap().join(" ");
        assert!(!sx.contains("usb-kbd"), "{sx}");
        x.input = "usb".into();
        let sx = build_argv(&p, &x, &cx).unwrap().join(" ");
        assert!(sx.contains("usb-kbd,bus=xhci.0") && sx.contains("usb-tablet,bus=xhci.0"), "{sx}");
        x.input = "auto".into();
        x.serial_mode = "window".into();
        let sx = build_argv(&p, &x, &cx).unwrap().join(" ");
        assert!(sx.contains("-serial vc"), "{sx}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn shared_disk_readonly_drive_in_argv() {
        let (p, d) = paths("sharedargv");
        let ddir = p.data.join("pool").join("disks").join("cc001100");
        std::fs::create_dir_all(&ddir).unwrap();
        std::fs::write(ddir.join("disk.toml"), "id = \"cc001100\"\nname = \"data\"\nsize_mb = 64\n").unwrap();
        let mut att = VmMeta::new_default("bb001101".into(), "a".into(), "x86_64".into());
        att.disks = vec![crate::vm::DiskCfg::attach("cc001100")];
        att.disks[0].readonly = true;
        let c = ctx(&p, &att.id, false);
        let s = build_argv(&p, &att, &c).unwrap().join(" ");
        assert!(s.contains("id=d0,format=raw,readonly=on"), "ro attach gets a readonly drive: {s}");
        assert!(!s.contains("discard=unmap"), "{s}");
        // rw attach: normal writable drive
        let mut att_rw = att.clone();
        att_rw.disks[0].readonly = false;
        let s = build_argv(&p, &att_rw, &c).unwrap().join(" ");
        assert!(s.contains("discard=unmap,detect-zeroes=unmap"), "{s}");
        assert!(!s.contains("readonly=on"), "{s}");
        // missing pool disk is reported as an argv error, not a QEMU crash
        att_rw.disks[0].disk = "deadbeef".into();
        let e = build_argv(&p, &att_rw, &c).unwrap_err();
        assert!(e.contains("deadbeef"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn defaults_avoid_virtio_drivers() {
        let (p, d) = paths("defaults");
        std::fs::write(p.qemu_inst().join("bin").join("qemu-system-riscv64"), "#!/bin/true\n").unwrap();
        let fw = p.firmware().join("riscv64");
        std::fs::create_dir_all(&fw).unwrap();
        std::fs::write(fw.join("code.fd"), b"CODE").unwrap();
        std::fs::write(fw.join("vars.fd"), b"VARS").unwrap();
        // x86: no virtio by default (SATA disk + e1000e NIC)
        let mut x = VmMeta::new_default("aa11cc01".into(), "x".into(), "x86_64".into());
        assert_eq!(x.disk_bus, "sata");
        assert_eq!(x.nic_model, "e1000e");
        x.disks = vec![fake_disk(&p, "ee000001")];
        let cx = ctx(&p, &x.id, true);
        let sx = build_argv(&p, &x, &cx).unwrap().join(" ");
        assert!(sx.contains("ide-hd,drive=d0") && sx.contains("e1000e,netdev=n0"), "{sx}");
        assert!(!sx.contains("virtio-blk") && !sx.contains("virtio-net"), "{sx}");
        // non-x86: no SATA controller available -> virtio-blk device stays, NIC still e1000e
        let mut r = VmMeta::new_default("aa11cc02".into(), "r".into(), "riscv64".into());
        assert_eq!(r.disk_bus, "virtio");
        assert_eq!(r.nic_model, "e1000e");
        r.disks = vec![fake_disk(&p, "ee000002")];
        let cr = ctx(&p, &r.id, false);
        let sr = build_argv(&p, &r, &cr).unwrap().join(" ");
        assert!(sr.contains("virtio-blk-pci,drive=d0"), "{sr}");
        assert!(sr.contains("e1000e,netdev=n0"), "{sr}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nic_model_usb_and_extra_args() {
        let (p, d) = paths("extras");
        let mut m = VmMeta::new_default("ccdd1122".into(), "x".into(), "x86_64".into());
        let c = ctx(&p, &m.id, false);
        // default = e1000e (in-box guest drivers), no xhci unless needed
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("e1000e,netdev=n0"), "{s}");
        assert!(!s.contains("qemu-xhci"));
        // virtio-net is opt-in
        m.nic_model = "virtio".into();
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("virtio-net-pci,netdev=n0"), "{s}");
        // usb passthrough -> xhci + usb-host
        m.usb_hosts.push("046d:c52b".into());
        m.extra_args.push("-no-reboot".into());
        let s = build_argv(&p, &m, &c).unwrap().join(" ");
        assert!(s.contains("qemu-xhci,id=xhci"), "{s}");
        assert!(s.contains("usb-host,bus=xhci.0,vendorid=0x046d,productid=0xc52b"), "{s}");
        assert!(s.ends_with("-no-reboot"), "{s}");
        // bad spec is a clear error
        m.usb_hosts = vec!["nope".into()];
        let e = build_argv(&p, &m, &c).unwrap_err();
        assert!(e.contains("vendorid:productid"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sata_disk_bus_for_legacy_guests() {
        let (p, d) = paths("sata");
        let mut m = VmMeta::new_default("aabb0011".into(), "win7".into(), "x86_64".into());
        m.disks = vec![fake_disk(&p, "dd000004")];
        m.disk_bus = "sata".into();
        let iso = p.images().join("x.iso");
        std::fs::write(&iso, b"iso").unwrap();
        m.cdrom = Some("images/x.iso".into());
        let c = ctx(&p, &m.id, false);
        let a = build_argv(&p, &m, &c).unwrap();
        let s = a.join(" ");
        assert!(s.contains("ide-hd,drive=d0,bus=ide.0,bootindex=1"), "{s}");
        assert!(s.contains("ide-cd,drive=cd0,bus=ide.1,bootindex=5"), "{s}");
        assert!(!s.contains("virtio-blk"));
        assert!(!s.contains("qemu-xhci"));
        let _ = std::fs::remove_dir_all(&d);
    }
}
