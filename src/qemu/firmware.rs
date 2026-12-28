//! Prebuilt edk2 firmware blobs (F1): pinned tarball from rust-osdev/ovmf-prebuilt,
//! fetched into `data/firmware/<arch>/{code.fd,vars.fd}`, sha256 verified.
//! x86_64 SeaBIOS ships inside the QEMU build (no firmware step needed).

use crate::paths::Paths;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EDK2_RELEASE: &str = "edk2-stable202611-r1";
pub const EDK2_URL: &str =
    "https://github.com/rust-osdev/ovmf-prebuilt/releases/download/edk2-stable202611-r1/edk2-stable202611-r1-bin.tar.xz";
pub const EDK2_SHA256: &str = "b8d88df5e1e8c485b133e704bb8c2bf73b054fb721de6832e8f926319a923554";

/// Arch dirs present in the prebuilt tarball -> normalized arch names.
const TARBALL_ARCHES: &[(&str, &str)] = &[
    ("x64", "x86_64"),
    ("aarch64", "aarch64"),
    ("riscv64", "riscv64"),
    ("loongarch64", "loongarch64"),
];

/// Arches that have a prebuilt edk2 blob in the pinned tarball.
pub fn edk2_arches() -> Vec<&'static str> {
    TARBALL_ARCHES.iter().map(|(_, n)| *n).collect()
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct FirmwareState {
    pub edk2_release: String,
    pub edk2_sha256: String,
    pub fetched_unix: u64,
    /// arch -> relative path of code.fd under data/firmware
    pub blobs: Vec<(String, String)>,
}

pub fn firmware_dir(paths: &Paths) -> PathBuf {
    paths.firmware()
}

/// Path of the edk2 code blob for an arch (may not exist yet).
pub fn code_fd(paths: &Paths, arch: &str) -> PathBuf {
    paths.firmware().join(arch).join("code.fd")
}

pub fn vars_fd(paths: &Paths, arch: &str) -> PathBuf {
    paths.firmware().join(arch).join("vars.fd")
}

/// Arch needs the prebuilt edk2 pflash pair for its default ("auto") firmware.
pub fn needs_edk2_blobs(arch: &str) -> bool {
    matches!(arch, "aarch64" | "riscv64" | "loongarch64")
}

/// True when the arch's firmware requirement can be satisfied right now.
/// x86_64 / i386 fall back to SeaBIOS from the QEMU build; ppc64 / s390x use QEMU's built-in
/// machine firmware (SLOF / s390-ccw); arm has no prebuilt blob (custom blob needed per VM);
/// aarch64 / riscv64 / loongarch64 need the fetched edk2 pair.
pub fn arch_firmware_available(paths: &Paths, arch: &str) -> bool {
    if !needs_edk2_blobs(arch) {
        return true;
    }
    code_fd(paths, arch).is_file() && vars_fd(paths, arch).is_file()
}

pub fn state_path(paths: &Paths) -> PathBuf {
    paths.firmware().join("state.toml")
}

pub fn read_state(paths: &Paths) -> Option<FirmwareState> {
    let s = fs::read_to_string(state_path(paths)).ok()?;
    crate::vm::from_toml::<FirmwareState>(&s).ok()
}

pub fn is_fetched(paths: &Paths) -> bool {
    read_state(paths).map(|s| s.edk2_release == EDK2_RELEASE && !s.blobs.is_empty()).unwrap_or(false)
}

/// Fetch the pinned prebuilt edk2 tarball, verify sha256, extract per-arch blobs.
pub fn fetch_edk2(paths: &Paths, log: &dyn Fn(String)) -> Result<FirmwareState, String> {
    fs::create_dir_all(paths.firmware()).map_err(|e| e.to_string())?;
    let (tarball, _sha) =
        crate::qemu::recipe::fetch_verified(EDK2_URL, Some(EDK2_SHA256), &paths.cache(), log)?;
    let tmp = paths.cache().join("edk2-extract");
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    log("extracting edk2 blobs".into());
    let st = Command::new("tar")
        .arg("-xf")
        .arg(&tarball)
        .arg("-C")
        .arg(&tmp)
        .status()
        .map_err(|e| format!("run tar: {e}"))?;
    if !st.success() {
        let _ = fs::remove_dir_all(&tmp);
        return Err(format!("tar failed extracting edk2 ({st})"));
    }
    // find the extracted top-level dir
    let top = fs::read_dir(&tmp)
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .ok_or("tarball had no directory")?;
    let mut blobs = Vec::new();
    for (src_name, norm) in TARBALL_ARCHES {
        let sdir = top.join(src_name);
        if !sdir.is_dir() {
            continue;
        }
        let dd = paths.firmware().join(norm);
        fs::create_dir_all(&dd).map_err(|e| e.to_string())?;
        for f in ["code.fd", "vars.fd", "shell.efi"] {
            let sp = sdir.join(f);
            if sp.is_file() {
                fs::copy(&sp, dd.join(f)).map_err(|e| format!("copy {}: {e}", sp.display()))?;
            }
        }
        if dd.join("code.fd").is_file() && dd.join("vars.fd").is_file() {
            blobs.push((norm.to_string(), format!("{norm}/code.fd")));
        }
    }
    let _ = fs::remove_dir_all(&tmp);
    if blobs.is_empty() {
        return Err("no edk2 blobs found in tarball".into());
    }
    let state = FirmwareState {
        edk2_release: EDK2_RELEASE.to_string(),
        edk2_sha256: EDK2_SHA256.to_string(),
        fetched_unix: crate::pool::now_unix(),
        blobs,
    };
    let s = crate::vm::to_toml(&state)?;
    crate::fsutil::atomic_write(&state_path(paths), s.as_bytes()).map_err(|e| e.to_string())?;
    log(format!("edk2 {} installed: {} arches", EDK2_RELEASE, state.blobs.len()));
    Ok(state)
}

/// Per-VM UEFI vars file (writable copy of vars.fd).
pub fn vm_vars_path(vm_dir: &Path) -> PathBuf {
    vm_dir.join("efivars.fd")
}

/// Ensure a VM's efivars file exists (copied from the fetched vars.fd).
pub fn ensure_vars_copy(paths: &Paths, arch: &str, vm_dir: &Path) -> Result<PathBuf, String> {
    let dst = vm_vars_path(vm_dir);
    if dst.is_file() {
        return Ok(dst);
    }
    let src = vars_fd(paths, arch);
    if !src.is_file() {
        return Err(format!("missing firmware vars blob {} (run firmware fetch)", src.display()));
    }
    fs::create_dir_all(vm_dir).map_err(|e| e.to_string())?;
    fs::copy(&src, &dst).map_err(|e| format!("copy vars: {e}"))?;
    Ok(dst)
}
