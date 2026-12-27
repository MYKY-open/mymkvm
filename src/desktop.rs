//! Desktop/application launcher (.desktop) generator for VMs.
//! The shortcut runs `mymkvm --data-dir DIR start <vmid>` (headless boot; QEMU opens its window).

use crate::paths::Paths;
use crate::vm::VmMeta;
use std::path::{Path, PathBuf};

/// `$XDG_DESKTOP_DIR` from ~/.config/user-dirs.dirs, else `$HOME/Desktop`.
pub fn desktop_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    if let Ok(s) = std::fs::read_to_string(home.join(".config/user-dirs.dirs")) {
        for line in s.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("XDG_DESKTOP_DIR=") {
                let v = v.trim().trim_matches('"');
                if let Some(rest) = v.strip_prefix("$HOME/") {
                    return Some(home.join(rest));
                }
                if !v.is_empty() {
                    return Some(PathBuf::from(v));
                }
            }
        }
    }
    Some(home.join("Desktop"))
}

fn quote_exec(s: &str) -> String {
    // Desktop Entry spec: quote args containing spaces; `%` is a field code -> `%%`
    let esc = s.replace('%', "%%").replace('"', "\\\"");
    format!("\"{esc}\"")
}

/// .desktop file contents for booting `meta.id` with the given binary and data dir.
pub fn desktop_entry_text(exe: &Path, data_dir: &Path, meta: &VmMeta) -> String {
    let mut name = meta.name.trim().to_string();
    if name.is_empty() {
        name = meta.id.clone();
    }
    let exe = exe.display().to_string();
    let dd = data_dir.display().to_string();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name={name}\n\
         Comment=mymkvm virtual machine {name} ({id})\n\
         Exec={exe} --data-dir {dd} start {id}\n\
         Icon=computer\n\
         Terminal=false\n\
         Categories=System;Emulator;\n",
        exe = quote_exec(&exe),
        dd = quote_exec(&dd),
        id = meta.id,
        name = name.replace('\n', " "),
    )
}

fn write_desktop_file(path: &Path, text: &str) -> Result<(), String> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("create {}: {e}", d.display()))?;
    }
    std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

/// Create the launcher in the applications menu and (if available) on the desktop.
/// Returns a user-facing message listing the files written.
pub fn create_shortcut(paths: &Paths, meta: &VmMeta) -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current exe: {e}"))?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let text = desktop_entry_text(&exe, &paths.data, meta);
    let file = format!("mymkvm-{}.desktop", meta.id);
    let mut written = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if let Some(h) = home {
        let app = h.join(".local/share/applications").join(&file);
        write_desktop_file(&app, &text)?;
        written.push(app.display().to_string());
    }
    if let Some(dd) = desktop_dir() {
        let p = dd.join(&file);
        if let Err(e) = write_desktop_file(&p, &text) {
            written.push(format!("(desktop copy skipped: {e})"));
        } else {
            written.push(p.display().to_string());
            // GNOME/Nautilus: mark the launcher as trusted so a double-click runs it
            if which("gio").is_some() {
                let _ = std::process::Command::new("gio")
                    .args(["set", &p.display().to_string(), "metadata::trusted", "true"])
                    .status();
            }
        }
    }
    Ok(format!("desktop shortcut created: {}", written.join(", ")))
}

fn which(bin: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")
        .and_then(|p| std::env::split_paths(&p).find(|d| d.join(bin).is_file()))
        .map(|d| d.join(bin))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_text_is_valid_and_escaped() {
        let mut m = VmMeta::new_default("7f71845a".into(), "Win 10 — test".into(), "x86_64".into());
        m.name = "win10 100%".into();
        let t = desktop_entry_text(Path::new("/home/u/my dir/mymkvm"), Path::new("/home/u/my dir/data"), &m);
        assert!(t.contains("[Desktop Entry]"));
        assert!(t.contains("Type=Application"));
        assert!(t.contains("Name=win10 100%"), "{t}");
        // quoted exec args, `%` escaped as `%%`, --data-dir + start <id> present
        assert!(t.contains("Exec=\"/home/u/my dir/mymkvm\" --data-dir \"/home/u/my dir/data\" start 7f71845a"), "{t}");
        assert!(t.contains("Terminal=false"));
    }
}
