//! Probe the built QEMU installation under `data/qemu/inst`.

use crate::paths::Paths;
use crate::vm;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Path of `qemu-system-<arch>` in our install prefix.
pub fn qemu_bin(paths: &Paths, arch: &str) -> PathBuf {
    paths.qemu_inst().join("bin").join(format!("qemu-system-{arch}"))
}

/// Arches whose qemu-system binary is installed.
pub fn installed_arches(paths: &Paths) -> Vec<String> {
    let mut out = Vec::new();
    for (arch, _, _) in vm::ARCHES {
        if qemu_bin(paths, arch).is_file() {
            out.push(arch.to_string());
        }
    }
    out
}

pub fn is_built(paths: &Paths, arches: &[String]) -> bool {
    arches.iter().all(|a| qemu_bin(paths, a).is_file())
}

/// qemu-img: our built one first, system PATH fallback.
pub fn qemu_img(paths: &Paths) -> PathBuf {
    let built = paths.qemu_inst().join("bin").join("qemu-img");
    if built.is_file() {
        built
    } else {
        PathBuf::from("qemu-img")
    }
}

pub fn qemu_version(paths: &Paths, arch: &str) -> Option<String> {
    let bin = qemu_bin(paths, arch);
    if !bin.is_file() {
        return None;
    }
    let out = Command::new(&bin).arg("--version").output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    s.lines().next().map(|l| l.to_string())
}

/// Machine types supported by the built `qemu-system-<arch>` (parsed from `-machine help`).
/// Returns `(name, description)` pairs; empty when the binary is missing.
pub fn machine_types(paths: &Paths, arch: &str) -> Vec<(String, String)> {
    let bin = qemu_bin(paths, arch);
    if !bin.is_file() {
        return Vec::new();
    }
    let out = match Command::new(&bin).args(["-machine", "help"]).output() {
        Ok(o) => o,
        Err(_) => return Vec::new(),
    };
    let s = String::from_utf8_lossy(&out.stdout);
    let mut v = Vec::new();
    for line in s.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() || line.starts_with("Supported machines") {
            continue;
        }
        let (name, desc) = match line.find(char::is_whitespace) {
            Some(i) => (line[..i].to_string(), line[i..].trim().to_string()),
            None => (line.trim().to_string(), String::new()),
        };
        if !name.is_empty() {
            v.push((name, desc));
        }
    }
    if arch == "aarch64" {
        // qemu-system-aarch64 also lists ~90 32-bit ARM boards (integratorcp, cortex-A7/A9
        // BMCs, ...) that cannot run an aarch64 guest; keep the 64-bit capable ones.
        v.retain(|(name, _)| is_aarch64_capable_machine(name));
    }
    v
}

/// 64-bit (aarch64) capable ARM machines: virt family, SBSA, Versal/ZynqMP, RPi 3/4, i.MX8, ...
fn is_aarch64_capable_machine(name: &str) -> bool {
    name.starts_with("virt")
        || name == "sbsa-ref"
        || name.starts_with("xlnx-")
        || name.starts_with("amd-versal")
        || name.starts_with("raspi3")
        || name.starts_with("raspi4")
        || name.starts_with("imx8")
        || name.starts_with("ast2700")
        || name.starts_with("npcm845")
}

/// Firmware search path for the built QEMU (pc-bios with SeaBIOS lives under inst/share/qemu).
pub fn share_dir(paths: &Paths) -> PathBuf {
    paths.qemu_inst().join("share").join("qemu")
}

pub fn exists(paths: &Paths, arch: &str) -> bool {
    qemu_bin(paths, arch).is_file()
}

#[allow(dead_code)]
pub fn probe_path(p: &Path) -> bool {
    p.is_file()
}

#[cfg(test)]
mod tests {
    use super::is_aarch64_capable_machine;

    #[test]
    fn aarch64_machine_filter_keeps_64bit_boards() {
        for ok in ["virt", "virt-11.2", "virt-6.1", "sbsa-ref", "xlnx-zcu102", "xlnx-versal-virt", "amd-versal-virt", "raspi3b", "raspi4b", "imx8mm-evk", "ast2700-evb"] {
            assert!(is_aarch64_capable_machine(ok), "{ok} should be kept for aarch64");
        }
        for bad in ["integratorcp", "versatilepb", "vexpress-a9", "realview-eb", "ast2600-evb", "mcimx7d-sabre", "raspi2b", "microbit", "none"] {
            assert!(!is_aarch64_capable_machine(bad), "{bad} must be filtered out for aarch64");
        }
    }
}
