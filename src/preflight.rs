//! Startup preflight checks with persistent "do not show again" dismissals.

use crate::paths::Paths;
use crate::qemu::{firmware, probe};
use crate::vm;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct UiPrefs {
    pub dismissed_preflight: Vec<String>,
}

pub fn prefs_path(paths: &Paths) -> std::path::PathBuf {
    paths.state().join("ui.toml")
}

pub fn load_prefs(paths: &Paths) -> UiPrefs {
    std::fs::read_to_string(prefs_path(paths))
        .ok()
        .and_then(|s| vm::from_toml::<UiPrefs>(&s).ok())
        .unwrap_or_default()
}

pub fn save_prefs(paths: &Paths, p: &UiPrefs) -> Result<(), String> {
    let s = vm::to_toml(p)?;
    crate::fsutil::atomic_write(&prefs_path(paths), s.as_bytes()).map_err(|e| e.to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Everything fine.
    Ok,
    /// Warning: feature degraded but app works.
    Warn,
    /// Cannot proceed without fixing.
    Block,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub id: &'static str,
    pub label: String,
    pub level: Level,
    pub detail: String,
}

fn which(bin: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
        .unwrap_or(false)
}

/// Run all preflight checks. `arches` = arches the user cares about (from recipe if any).
pub fn run_checks(paths: &Paths, arches: &[String]) -> Vec<Check> {
    let mut out = Vec::new();

    // KVM
    let kvm = crate::qemu::run::kvm_available();
    out.push(Check {
        id: "kvm",
        label: "KVM".into(),
        level: if kvm { Level::Ok } else { Level::Warn },
        detail: if kvm {
            "/dev/kvm is usable; x86_64 guests get hardware acceleration".into()
        } else {
            "/dev/kvm not openable: x86_64 guests fall back to TCG (slow)".into()
        },
    });

    // Wayland session
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    out.push(Check {
        id: "wayland",
        label: "Wayland session".into(),
        level: if wayland { Level::Ok } else { Level::Warn },
        detail: if wayland {
            "WAYLAND_DISPLAY set; QEMU SDL windows use Wayland".into()
        } else {
            "WAYLAND_DISPLAY not set: SDL/QEMU windows may not open (Wayland-only design)".into()
        },
    });

    // build toolchain (system-provided, C1).
    // NOTE: meson is NOT required on PATH — QEMU's configure bootstraps meson into its own
    // python venv (mkvenv, needs network the first time). A C compiler (gcc or clang),
    // ninja, python3 (with venv+ensurepip), pkg-config, tar, curl and git are needed.
    let mut missing: Vec<&str> = Vec::new();
    let have_gcc = which("gcc");
    let have_clang = which("clang");
    if !have_gcc && !have_clang {
        missing.push("gcc (or clang)");
    }
    for tool in ["ninja", "python3", "pkg-config", "tar", "curl", "git"] {
        if !which(tool) {
            missing.push(tool);
        }
    }
    let py_venv_ok = if which("python3") {
        Command::new("python3")
            .args(["-c", "import venv, ensurepip"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        false
    };
    if which("python3") && !py_venv_ok {
        missing.push("python3 venv/ensurepip module");
    }
    let meson_on_path = which("meson");
    out.push(Check {
        id: "toolchain",
        label: "QEMU build toolchain".into(),
        level: if missing.is_empty() { Level::Ok } else { Level::Warn },
        detail: if missing.is_empty() {
            let cc = if have_clang { "clang" } else { "gcc" };
            let meson_note = if meson_on_path {
                "meson"
            } else {
                "meson bootstrapped by QEMU configure (needs network once)"
            };
            format!("{cc}, ninja, python3, pkg-config, tar, curl, git found; {meson_note}")
        } else {
            format!("missing build tools: {} (needed to build QEMU)", missing.join(", "))
        },
    });

    // SDL2 dev (for --enable-sdl)
    let sdl = Command::new("pkg-config")
        .args(["--exists", "sdl2"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    out.push(Check {
        id: "sdl2",
        label: "SDL2 development files".into(),
        level: if sdl { Level::Ok } else { Level::Warn },
        detail: if sdl {
            "pkg-config sdl2 found (QEMU SDL display/audio)".into()
        } else {
            "pkg-config sdl2 missing: QEMU configure --enable-sdl will fail; install SDL2 dev headers".into()
        },
    });

    // free disk space
    let free = crate::fsutil::free_space(&paths.data.max_parent_exists());
    let need = 15u64 << 30;
    out.push(Check {
        id: "disk_space",
        label: "Free disk space".into(),
        level: if free >= need { Level::Ok } else { Level::Warn },
        detail: format!("{:.1} GiB free under data dir (QEMU build needs ~10+ GiB)", free as f64 / (1u64 << 30) as f64),
    });

    // qemu install status (info)
    let installed = probe::installed_arches(paths);
    let built_ok = !arches.is_empty() && arches.iter().all(|a| installed.contains(a));
    let has_any = !installed.is_empty();
    out.push(Check {
        id: "qemu",
        label: "QEMU build".into(),
        level: if built_ok || (arches.is_empty() && has_any) { Level::Ok } else { Level::Warn },
        detail: if installed.is_empty() {
            "no QEMU built yet: use the QEMU Build tab to fetch + compile".into()
        } else if built_ok {
            format!("installed: {}", installed.join(", "))
        } else {
            format!("installed: {} (recipe asks for: {})", installed.join(", "), arches.join(", "))
        },
    });

    // firmware for the arches in use (only aarch64/riscv64/loongarch64 need an edk2 blob;
    // x86/i386 use SeaBIOS, ppc64/s390x QEMU's built-in firmware, arm has no prebuilt blob)
    let mut missing_fw: Vec<String> = Vec::new();
    let mut blobless: Vec<String> = Vec::new();
    for a in arches {
        if firmware::needs_edk2_blobs(a) {
            if !firmware::arch_firmware_available(paths, a) {
                missing_fw.push(a.clone());
            }
        } else if !firmware::edk2_arches().iter().any(|e| e == a) {
            blobless.push(a.clone());
        }
    }
    if !arches.is_empty() {
        out.push(Check {
            id: "firmware",
            label: "Guest firmware".into(),
            level: if missing_fw.is_empty() { Level::Ok } else { Level::Warn },
            detail: if !missing_fw.is_empty() {
                format!(
                    "prebuilt edk2 blobs missing for: {} (press 'Fetch edk2 blobs' in the QEMU Build tab)",
                    missing_fw.join(", ")
                )
            } else if blobless.is_empty() {
                "firmware blobs available for the selected guest arches".into()
            } else {
                format!(
                    "firmware blobs available; {} need no edk2 blob (ppc64/s390x use QEMU built-in firmware, arm needs a custom blob per VM)",
                    blobless.join(", ")
                )
            },
        });
    }

    out
}

trait MaxParentExists {
    fn max_parent_exists(&self) -> std::path::PathBuf;
}

impl MaxParentExists for std::path::PathBuf {
    fn max_parent_exists(&self) -> std::path::PathBuf {
        let mut p = self.clone();
        while !p.exists() {
            match p.parent() {
                Some(par) if par != Path::new("") => p = par.to_path_buf(),
                _ => return std::path::PathBuf::from("/"),
            }
        }
        p
    }
}

/// Checks that are not dismissed and not Ok (shown in the warning banner).
pub fn visible_warnings(checks: &[Check], prefs: &UiPrefs) -> Vec<Check> {
    checks
        .iter()
        .filter(|c| c.level != Level::Ok && !prefs.dismissed_preflight.iter().any(|d| d == c.id))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firmware_check_only_requires_edk2_for_its_arches() {
        let d = std::env::temp_dir().join(format!("mymkvm-pf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let paths = Paths::from_data(&d);
        paths.create_all().unwrap();
        // all 8 arches with no blobs fetched: only aarch64/riscv64/loongarch64 should complain
        let arches: Vec<String> = vec!["x86_64", "i386", "aarch64", "arm", "riscv64", "ppc64", "s390x", "loongarch64"]
            .into_iter()
            .map(String::from)
            .collect();
        let checks = run_checks(&paths, &arches);
        let fw = checks.iter().find(|c| c.id == "firmware").expect("firmware check");
        assert_eq!(fw.level, Level::Warn, "{}", fw.detail);
        assert!(fw.detail.contains("aarch64") && fw.detail.contains("riscv64") && fw.detail.contains("loongarch64"), "{}", fw.detail);
        for a in ["arm", "ppc64", "s390x", "x86_64", "i386"] {
            assert!(!fw.detail.contains(&format!("missing for: {a}")), "should not demand a blob for {a}: {}", fw.detail);
        }
        // fetch the blobs for aarch64/riscv64/loongarch64 -> check turns Ok
        for a in ["aarch64", "riscv64", "loongarch64"] {
            let dir = paths.firmware().join(a);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("code.fd"), b"CODE").unwrap();
            std::fs::write(dir.join("vars.fd"), b"VARS").unwrap();
        }
        let checks = run_checks(&paths, &arches);
        let fw = checks.iter().find(|c| c.id == "firmware").unwrap();
        assert_eq!(fw.level, Level::Ok, "{}", fw.detail);
        let _ = std::fs::remove_dir_all(&d);
    }
}
