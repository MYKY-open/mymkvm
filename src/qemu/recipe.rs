//! Build recipe: resolve a QEMU ref (latest release tag or git main), pin ref + sha256
//! into `data/recipe.toml`, fetch with system curl, verify the hash.

use crate::fsutil;
use crate::paths::Paths;
use crate::vm;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const QEMU_GITLAB: &str = "https://gitlab.com/qemu-project/qemu.git";
pub const QEMU_GITHUB: &str = "https://github.com/qemu/qemu.git";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Recipe {
    /// "release" (pinned release tag) or "main" (pinned commit sha of git main).
    pub ref_kind: String,
    /// Exact tag (e.g. v10.1.0) or commit sha.
    pub git_ref: String,
    pub url: String,
    pub sha256: String,
    /// Guest arches ticked (qemu binary suffixes), e.g. ["aarch64", "x86_64"].
    pub arches: Vec<String>,
    /// configure --target-list values, derived from `arches`.
    pub target_list: Vec<String>,
    pub configure_flags: Vec<String>,
    pub created_unix: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefChoice {
    LatestRelease,
    GitMain,
}

pub fn read_recipe(paths: &Paths) -> Option<Recipe> {
    let s = std::fs::read_to_string(paths.recipe()).ok()?;
    vm::from_toml::<Recipe>(&s).ok()
}

pub fn write_recipe(paths: &Paths, r: &Recipe) -> Result<(), String> {
    let s = vm::to_toml(r)?;
    fsutil::atomic_write(&paths.recipe(), s.as_bytes()).map_err(|e| e.to_string())
}

/// `git ls-remote` helper (returns (sha, refname) pairs for the given pattern).
fn ls_remote(repo_urls: &[&str], pattern: &str) -> Result<Vec<(String, String)>, String> {
    let mut last_err = String::new();
    for url in repo_urls {
        let out = Command::new("git")
            .args(["ls-remote", url, pattern])
            .output()
            .map_err(|e| format!("run git: {e}"))?;
        if !out.status.success() {
            last_err = format!("git ls-remote {url}: {}", String::from_utf8_lossy(&out.stderr).trim());
            continue;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut v = Vec::new();
        for line in text.lines() {
            let mut it = line.split_whitespace();
            if let (Some(sha), Some(refname)) = (it.next(), it.next()) {
                v.push((sha.to_string(), refname.to_string()));
            }
        }
        if !v.is_empty() {
            return Ok(v);
        }
        last_err = format!("no matching refs at {url}");
    }
    Err(if last_err.is_empty() { "git ls-remote failed".into() } else { last_err })
}

fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
    let v = tag.strip_prefix('v')?;
    let mut parts = v.split('.');
    let a = parts.next()?.parse::<u64>().ok()?;
    let b = parts.next()?.parse::<u64>().ok()?;
    let c = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((a, b, c))
}

/// Latest final release tag of mainline QEMU (rc/beta tags skipped).
pub fn resolve_latest_release() -> Result<(String, String), String> {
    let refs = ls_remote(&[QEMU_GITLAB, QEMU_GITHUB], "refs/tags/v*")?;
    let mut best: Option<((u64, u64, u64), String)> = None;
    for (_sha, refname) in refs {
        let Some(tag) = refname.strip_prefix("refs/tags/") else { continue };
        if let Some(v) = parse_semver(tag) {
            if best.as_ref().map(|(bv, _)| v > *bv).unwrap_or(true) {
                best = Some((v, tag.to_string()));
            }
        }
    }
    let (_, tag) = best.ok_or("no release tags found on mainline QEMU repo")?;
    let ver = tag.trim_start_matches('v');
    let url = format!("https://download.qemu.org/qemu-{ver}.tar.xz");
    Ok((tag, url))
}

/// Current commit of mainline `master` (git main option).
pub fn resolve_git_main() -> Result<(String, String), String> {
    let refs = ls_remote(&[QEMU_GITLAB, QEMU_GITHUB], "refs/heads/master")?;
    let sha = refs
        .iter()
        .find(|(_, r)| r == "refs/heads/master")
        .map(|(s, _)| s.clone())
        .ok_or("no refs/heads/master found")?;
    let url = format!("https://gitlab.com/qemu-project/qemu/-/archive/{sha}/qemu-{sha}.tar.bz2");
    Ok((sha, url))
}

/// Resolve the choice into an (unfetched) recipe. Empty `arches` picks the two default arches.
pub fn resolve(choice: RefChoice, arches: &[String]) -> Result<Recipe, String> {
    let arches: Vec<String> = if arches.is_empty() {
        vec!["x86_64".into(), "aarch64".into()]
    } else {
        arches.to_vec()
    };
    for a in &arches {
        if vm::target_for_arch(a).is_none() {
            return Err(format!("unknown guest arch {a}"));
        }
    }
    let (ref_kind, git_ref, url) = match choice {
        RefChoice::LatestRelease => {
            let (tag, url) = resolve_latest_release()?;
            ("release".to_string(), tag, url)
        }
        RefChoice::GitMain => {
            let (sha, url) = resolve_git_main()?;
            ("main".to_string(), sha, url)
        }
    };
    let target_list: Vec<String> = arches.iter().filter_map(|a| vm::target_for_arch(a)).map(|s| s.to_string()).collect();
    Ok(Recipe {
        ref_kind,
        git_ref,
        url,
        sha256: String::new(), // filled at fetch time (pinned)
        arches,
        target_list,
        configure_flags: Vec::new(), // filled by build::default_configure_flags at build time
        created_unix: crate::pool::now_unix(),
    })
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn cache_path_for(url: &str, cache_dir: &Path) -> PathBuf {
    let name = url.rsplit('/').next().unwrap_or("qemu-src.tar");
    cache_dir.join(name)
}

/// Download `url` into `cache_dir` with system curl (no progress spam), verify/pin sha256.
/// Returns (tarball path, sha256). If the tarball is cached and matches the pinned hash, no
/// network access happens (offline re-runs).
pub fn fetch_verified(url: &str, expected_sha: Option<&str>, cache_dir: &Path, log: &dyn Fn(String)) -> Result<(PathBuf, String), String> {
    std::fs::create_dir_all(cache_dir).map_err(|e| e.to_string())?;
    let dest = cache_path_for(url, cache_dir);
    if dest.is_file() {
        let sha = sha256_file(&dest)?;
        match expected_sha {
            Some(exp) if exp.eq_ignore_ascii_case(&sha) => {
                log(format!("cache hit {} (sha256 verified)", dest.display()));
                return Ok((dest, sha));
            }
            None => {
                log(format!("cache hit {} (sha256 {sha})", dest.display()));
                return Ok((dest, sha));
            }
            Some(exp) => {
                log(format!("cached tarball sha256 mismatch (have {sha}, want {exp}); re-downloading"));
            }
        }
    }
    let part = dest.with_extension("part");
    let _ = std::fs::remove_file(&part);
    log(format!("fetching {url}"));
    let st = Command::new("curl")
        .args(["-sS", "--fail", "-L", "--retry", "3", "-o"])
        .arg(&part)
        .arg(url)
        .status()
        .map_err(|e| format!("run curl: {e}"))?;
    if !st.success() {
        let _ = std::fs::remove_file(&part);
        return Err(format!("curl failed for {url} ({st})"));
    }
    let sha = sha256_file(&part)?;
    if let Some(exp) = expected_sha {
        if !exp.eq_ignore_ascii_case(&sha) {
            let _ = std::fs::remove_file(&part);
            return Err(format!("sha256 mismatch for {url}: got {sha}, recipe pins {exp}"));
        }
    }
    std::fs::rename(&part, &dest).map_err(|e| e.to_string())?;
    fsutil::sync_dir(cache_dir).ok();
    log(format!("downloaded {} ({} bytes, sha256 {sha})", dest.display(), std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)));
    Ok((dest, sha))
}

/// Ensure `data/recipe.toml` exists for the given arches; reuses pinned recipe unless
/// `explicit_update` or arches changed.
pub fn ensure_recipe(paths: &Paths, choice: RefChoice, arches: &[String], explicit_update: bool, log: &dyn Fn(String)) -> Result<Recipe, String> {
    if !explicit_update {
        if let Some(mut r) = read_recipe(paths) {
            let mut want_arches = arches.to_vec();
            if want_arches.is_empty() {
                want_arches = r.arches.clone();
            }
            if r.arches == want_arches {
                log(format!("using pinned recipe {} ({})", r.git_ref, r.ref_kind));
                return Ok(r);
            }
            // same ref, new arch selection: keep ref+sha, update targets
            r.arches = want_arches;
            r.target_list = r.arches.iter().filter_map(|a| vm::target_for_arch(a)).map(|s| s.to_string()).collect();
            r.configure_flags.clear();
            write_recipe(paths, &r)?;
            return Ok(r);
        }
    }
    log(format!("resolving QEMU ref ({choice:?})..."));
    let r = resolve(choice, arches)?;
    log(format!("resolved {} -> {}", r.git_ref, r.url));
    write_recipe(paths, &r)?;
    Ok(r)
}

/// Write an updated recipe (once sha256 is pinned / flags settled).
pub fn update_recipe(paths: &Paths, r: &Recipe) -> Result<(), String> {
    write_recipe(paths, r)
}

#[allow(dead_code)]
pub fn _touch(_: &mut File) {
    let _ = std::io::stdout().flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parse() {
        assert_eq!(parse_semver("v10.1.0"), Some((10, 1, 0)));
        assert_eq!(parse_semver("v9.2.13"), Some((9, 2, 13)));
        assert_eq!(parse_semver("v10.1.0-rc2"), None);
        assert_eq!(parse_semver("10.1.0"), None);
        assert_eq!(parse_semver("v10.1"), None);
    }

    #[test]
    fn cache_path_naming() {
        assert_eq!(cache_path_for("https://download.qemu.org/qemu-10.1.0.tar.xz", Path::new("/c")), PathBuf::from("/c/qemu-10.1.0.tar.xz"));
    }

    #[test]
    fn resolve_rejects_unknown_arch() {
        assert!(resolve(RefChoice::LatestRelease, &["mips64".into()]).is_err());
    }
}
