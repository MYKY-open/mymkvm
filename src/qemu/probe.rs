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
    v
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
