//! QEMU build orchestrator: fetch -> verify -> unpack -> configure -> ninja -> ninja install.
//! Output is streamed to the UI log callback and appended to `data/logs/build.log`.

use crate::paths::Paths;
use crate::qemu::recipe::{self, Recipe};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

/// User-selectable build options (persisted in `data/state/build.toml`, applied on next build).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub struct BuildOptions {
    /// Compiler: "auto" (clang+lld when installed, else gcc) | "gcc" | "clang".
    #[serde(default = "d_auto")]
    pub compiler: String,
    /// Link-time optimization (`-Db_lto`).
    #[serde(default = "d_true")]
    pub lto: bool,
    /// `-march=native -mtune=native` (host-specific; off = portable binary).
    #[serde(default = "d_true")]
    pub native: bool,
    /// Delete the unpacked source tree + build dir after a successful install.
    #[serde(default = "d_true")]
    pub delete_source: bool,
}

fn d_auto() -> String {
    "auto".into()
}
fn d_true() -> bool {
    true
}

impl Default for BuildOptions {
    fn default() -> Self {
        BuildOptions { compiler: d_auto(), lto: true, native: true, delete_source: true }
    }
}

pub fn options_path(paths: &Paths) -> PathBuf {
    paths.state().join("build.toml")
}

pub fn load_options(paths: &Paths) -> BuildOptions {
    std::fs::read_to_string(options_path(paths))
        .ok()
        .and_then(|s| toml::from_str::<BuildOptions>(&s).ok())
        .unwrap_or_default()
}

pub fn save_options(paths: &Paths, o: &BuildOptions) -> Result<(), String> {
    let s = toml::to_string_pretty(o).map_err(|e| e.to_string())?;
    crate::fsutil::atomic_write(&options_path(paths), s.as_bytes()).map_err(|e| e.to_string())
}

pub fn have_bin(bin: &str) -> bool {
    Command::new(bin).arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
}

/// True when the requested compiler (or the auto-detected one) is usable on this machine.
pub fn compiler_available(compiler: &str) -> bool {
    match compiler.trim() {
        "clang" => have_bin("clang") && have_bin("clang++"),
        "gcc" | "auto" => true,
        _ => true,
    }
}

/// Compiler flags. clang + lld measured 5-15% faster on QEMU host paths than gcc here
/// (buffer_is_zero +7-10%, qht +17%, block/NBD path +1-5%; KVM guests are unaffected).
fn compiler_flags(o: &BuildOptions) -> Vec<String> {
    let clang_ok = have_bin("clang") && have_bin("clang++");
    let use_clang = match o.compiler.trim() {
        "clang" => true,
        "gcc" => false,
        _ => clang_ok, // auto
    };
    if use_clang && clang_ok {
        let mut v = vec!["--cc=clang".to_string(), "--cxx=clang++".to_string()];
        if have_bin("ld.lld") {
            v.push("--extra-ldflags=-fuse-ld=lld".into());
        }
        v
    } else {
        vec!["--cc=gcc".into(), "--cxx=g++".into()]
    }
}

/// Configure flags settled at build phase (O4).
pub fn default_configure_flags(prefix: &Path, target_list: &[String], opts: &BuildOptions) -> Vec<String> {
    let mut f = vec![
        format!("--target-list={}", target_list.join(",")),
        format!("--prefix={}", prefix.display()),
        // display: QEMU's own SDL window (Wayland via SDL2)
        "--enable-sdl".into(),
        "--disable-gtk".into(),
        // no embedded consoles in v1
        "--disable-vnc".into(),
        "--disable-spice".into(),
        // docs are not built
        "--disable-docs".into(),
        "--disable-werror".into(),
        // build-time only guest agent tool is not needed
        "--disable-guest-agent".into(),
        // slirp user-mode networking (bundled subprojects or system lib)
        "--enable-slirp".into(),
        // membarrier system call: QEMU's meson default is 'disabled'. With it, RCU
        // read-side barriers are a compiler barrier + syscall instead of a full smp_mb()
        // on every RCU lock/unlock (Linux 4.14+; this project is Linux-only).
        "--enable-membarrier".into(),
        // always: -O3 host code
        "-Doptimization=3".into(),
    ];
    f.extend(compiler_flags(opts));
    if opts.lto {
        f.push("--enable-lto".into());
    }
    if opts.native {
        f.push("--extra-cflags=-march=native -mtune=native".into());
    }
    f
}

fn log_file(paths: &Paths, reset: bool) -> Arc<Mutex<fs::File>> {
    let p = paths.logs().join("build.log");
    let _ = fs::create_dir_all(paths.logs());
    let f = if reset {
        OpenOptions::new().create(true).write(true).truncate(true).open(&p)
    } else {
        OpenOptions::new().create(true).append(true).open(&p)
    }
    .unwrap_or_else(|_| fs::File::create(&p).unwrap());
    Arc::new(Mutex::new(f))
}

/// Run a command with stdout+stderr streamed line by line to the log callback and file.
pub fn run_logged(cmd: &mut Command, cwd: &Path, file: &Arc<Mutex<fs::File>>, log: &dyn Fn(String)) -> Result<(), String> {
    cmd.current_dir(cwd).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| format!("spawn {:?}: {e}", cmd.get_program()))?;
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    // pump both pipes into one channel, deliver lines on this thread
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let tx1 = tx.clone();
    let tx2 = tx.clone();
    let f1 = file.clone();
    let t1 = std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Ok(mut f) = f1.lock() {
                let _ = writeln!(f, "{line}");
            }
            let _ = tx1.send(line);
        }
    });
    let f2 = file.clone();
    let t2 = std::thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            if let Ok(mut f) = f2.lock() {
                let _ = writeln!(f, "{line}");
            }
            let _ = tx2.send(line);
        }
    });
    drop(tx);
    for line in rx {
        log(line);
    }
    let _ = t1.join();
    let _ = t2.join();
    let st = child.wait().map_err(|e| format!("wait: {e}"))?;
    if !st.success() {
        return Err(format!("command failed ({}): {}", st, cmd.get_program().to_string_lossy()));
    }
    Ok(())
}

/// Fetch + verify the source tarball, unpack into `data/qemu/src`.
pub fn fetch_source(paths: &Paths, r: &Recipe, log: &dyn Fn(String)) -> Result<PathBuf, String> {
    let tarball = recipe::fetch_verified(&r.url, Some(&r.sha256), &paths.cache(), log)?;
    Ok(tarball.0)
}

pub fn unpack(paths: &Paths, tarball: &Path, log: &dyn Fn(String)) -> Result<(), String> {
    let src = paths.qemu_src();
    if src.join("configure").is_file() && src.join("meson.build").is_file() {
        log("source tree already unpacked".into());
        return Ok(());
    }
    let _ = fs::remove_dir_all(&src);
    fs::create_dir_all(&src).map_err(|e| e.to_string())?;
    log(format!("unpacking {} into {}", tarball.display(), src.display()));
    let st = Command::new("tar")
        .arg("-xf")
        .arg(tarball)
        .arg("-C")
        .arg(&src)
        .arg("--strip-components=1")
        .status()
        .map_err(|e| format!("run tar: {e}"))?;
    if !st.success() {
        return Err(format!("tar unpack failed ({st})"));
    }
    if !src.join("configure").is_file() {
        return Err("unpacked source has no configure script".into());
    }
    Ok(())
}

/// Apply our small SDL2 UI patch: destination-rect blit so the VM window can be
/// pixel-perfect 1:1 or integer-scaled (`MYMKVM_SDL_SCALE=pixel|integer`; unset = QEMU's fit).
/// Fail-safe: unrecognised source layout -> Ok(false), build continues unpatched (modes = fit).
pub fn apply_sdl_scale_patch(src: &Path) -> Result<bool, String> {
    let mut ok = false;

    // --- SDL 2D renderer path (plain `-display sdl`) ---
    let f = src.join("ui/sdl2-2d.c");
    if let Ok(mut s) = fs::read_to_string(&f) {
        if s.contains("MYMKVM_PATCH") {
            ok = true;
        } else {
            let old_set = "    SDL_RenderSetLogicalSize(scon->real_renderer,\n                             surface_width(new_surface),\n                             surface_height(new_surface));";
            let new_set = "    /* MYMKVM_PATCH: logical-size scaling disabled; sdl2_2d_update() computes the destination rect */";
            let old_blit = "    SDL_RenderClear(scon->real_renderer);\n    SDL_RenderCopy(scon->real_renderer, scon->texture, NULL, NULL);";
            let new_blit = r#"    {
        /* MYMKVM_PATCH: scale modes via env MYMKVM_SDL_SCALE (pixel | integer | unset=fit) */
        const char *mscale = g_getenv("MYMKVM_SDL_SCALE");
        int sw = surface_width(surf);
        int sh = surface_height(surf);
        int ww = sw, wh = sh;
        SDL_GetWindowSize(scon->real_window, &ww, &wh);
        SDL_Rect dst;
        if (mscale && strcmp(mscale, "pixel") == 0) {
            dst.w = sw;
            dst.h = sh;
        } else if (mscale && strcmp(mscale, "integer") == 0) {
            int kx = sw > 0 ? ww / sw : 1;
            int ky = sh > 0 ? wh / sh : 1;
            int k = kx < ky ? kx : ky;
            if (k < 1) {
                k = 1;
            }
            dst.w = sw * k;
            dst.h = sh * k;
        } else {
            dst.w = ww;
            dst.h = wh;
            if (sw > 0 && sh > 0 && ww > 0 && wh > 0) {
                double sx = (double)ww / (double)sw;
                double sy = (double)wh / (double)sh;
                double s = sx < sy ? sx : sy;
                dst.w = (int)(sw * s + 0.5);
                dst.h = (int)(sh * s + 0.5);
            }
        }
        dst.x = (ww - dst.w) / 2;
        dst.y = (wh - dst.h) / 2;
        SDL_RenderClear(scon->real_renderer);
        SDL_RenderCopy(scon->real_renderer, scon->texture, NULL, &dst);
    }"#;
            if s.contains(old_set) && s.contains(old_blit) {
                s = s.replace(old_set, new_set);
                s = s.replace(old_blit, new_blit);
                fs::write(&f, s).map_err(|e| format!("write {}: {e}", f.display()))?;
                ok = true;
            }
        }
    }

    // --- OpenGL console path (`-display sdl,gl=on`, virgl): viewport scaling ---
    let fgl = src.join("ui/console-gl.c");
    if let Ok(mut s) = fs::read_to_string(&fgl) {
        if s.contains("MYMKVM_PATCH") {
            ok = true;
        } else {
            let old = "    gw = surface_width(surface);\n    gh = surface_height(surface);\n\n    sw = (float)ww/gw;";
            let new = r#"    gw = surface_width(surface);
    gh = surface_height(surface);

    /* MYMKVM_PATCH: scale modes via env MYMKVM_SDL_SCALE (pixel | integer | unset=fit) */
    {
        const char *mscale = g_getenv("MYMKVM_SDL_SCALE");
        if (mscale && (strcmp(mscale, "pixel") == 0 || strcmp(mscale, "integer") == 0)) {
            int dw, dh;
            if (strcmp(mscale, "pixel") == 0) {
                dw = gw;
                dh = gh;
            } else {
                int kx = gw > 0 ? ww / gw : 1;
                int ky = gh > 0 ? wh / gh : 1;
                int k = kx < ky ? kx : ky;
                if (k < 1) {
                    k = 1;
                }
                dw = gw * k;
                dh = gh * k;
            }
            glViewport((ww - dw) / 2, (wh - dh) / 2, dw, dh);
            return;
        }
    }

    sw = (float)ww/gw;"#;
            if s.contains(old) {
                s = s.replacen(old, new, 1);
                fs::write(&fgl, s).map_err(|e| format!("write {}: {e}", fgl.display()))?;
                ok = true;
            }
        }
    }

    // --- OpenGL scanout (dmabuf / blob) path: egl_fb_blit destination rect ---
    let fsg = src.join("ui/sdl2-gl.c");
    if let Ok(mut s) = fs::read_to_string(&fsg) {
        if s.contains("MYMKVM_PATCH") {
            ok = true;
        } else {
            let old = "    SDL_GetWindowSize(scon->real_window, &ww, &wh);\n    egl_fb_setup_default(&scon->win_fb, ww, wh, 0, 0);\n    egl_fb_blit(&scon->win_fb, &scon->guest_fb, !scon->y0_top);";
            let new = r#"    SDL_GetWindowSize(scon->real_window, &ww, &wh);
    egl_fb_setup_default(&scon->win_fb, ww, wh, 0, 0);
    /* MYMKVM_PATCH: scale modes via env MYMKVM_SDL_SCALE (pixel | integer | unset=fit) */
    {
        const char *mscale = g_getenv("MYMKVM_SDL_SCALE");
        if (mscale && (strcmp(mscale, "pixel") == 0 || strcmp(mscale, "integer") == 0)) {
            int gw = scon->guest_fb.width;
            int gh = scon->guest_fb.height;
            int dw = gw, dh = gh;
            if (strcmp(mscale, "integer") == 0) {
                int kx = gw > 0 ? ww / gw : 1;
                int ky = gh > 0 ? wh / gh : 1;
                int k = kx < ky ? kx : ky;
                if (k < 1) {
                    k = 1;
                }
                dw = gw * k;
                dh = gh * k;
            }
            scon->win_fb.x = (ww - dw) / 2;
            scon->win_fb.y = (wh - dh) / 2;
            scon->win_fb.width = dw;
            scon->win_fb.height = dh;
        }
    }
    egl_fb_blit(&scon->win_fb, &scon->guest_fb, !scon->y0_top);"#;
            if s.contains(old) {
                s = s.replacen(old, new, 1);
                fs::write(&fsg, s).map_err(|e| format!("write {}: {e}", fsg.display()))?;
                ok = true;
            }
        }
    }
    Ok(ok)
}

/// Full build: fetch, verify, unpack, configure, ninja, install. Returns the settled recipe
/// (with pinned sha256 + configure flags) after writing it to `data/recipe.toml`.
pub fn build_all(paths: &Paths, recipe_in: &Recipe, log: &dyn Fn(String)) -> Result<Recipe, String> {
    let file = log_file(paths, true);
    let logf = |s: String| log(s);
    let mut r = recipe_in.clone();

    // 1. fetch + pin sha256
    let (tarball, sha) = recipe::fetch_verified(&r.url, if r.sha256.is_empty() { None } else { Some(&r.sha256) }, &paths.cache(), &logf)?;
    r.sha256 = sha;
    // 2. unpack
    unpack(paths, &tarball, &logf)?;

    // 2b. SDL window-scale patch (pixel-perfect / integer scaling modes)
    match apply_sdl_scale_patch(&paths.qemu_src()) {
        Ok(true) => logf("applied SDL window-scale patch (pixel/integer modes)".into()),
        Ok(false) => logf(
            "note: SDL window-scale patch not applied (unknown QEMU source layout); window scale modes fall back to fit".into(),
        ),
        Err(e) => logf(format!("warning: SDL window-scale patch failed: {e}")),
    }

    // 3. configure flags + recipe persisted once settled
    let prefix = paths.qemu_inst();
    if !prefix.is_absolute() {
        return Err(format!("internal error: install prefix is not absolute ({})", prefix.display()));
    }
    let opts = load_options(paths);
    logf(format!("build options: compiler={} lto={} native={} delete_source={}", opts.compiler, opts.lto, opts.native, opts.delete_source));
    let flags = default_configure_flags(&prefix, &r.target_list, &opts);
    r.configure_flags = flags.clone();
    recipe::update_recipe(paths, &r)?;

    // 4. configure
    let build_dir = paths.qemu_build();
    fs::create_dir_all(&build_dir).map_err(|e| e.to_string())?;
    let configure = paths.qemu_src().join("configure");
    logf(format!("configure ({})", flags.join(" ")));
    let mut cmd = Command::new(&configure);
    cmd.args(&flags);
    run_logged(&mut cmd, &build_dir, &file, &logf)?;

    // 5. ninja
    let jobs = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    logf(format!("building with ninja -j{jobs}"));
    let mut cmd = Command::new("ninja");
    cmd.arg(format!("-j{jobs}"));
    run_logged(&mut cmd, &build_dir, &file, &logf)?;

    // 6. install
    logf("installing".into());
    let mut cmd = Command::new("ninja");
    cmd.arg("install");
    run_logged(&mut cmd, &build_dir, &file, &logf)?;

    // 7. verify binaries present
    let missing: Vec<String> = r
        .arches
        .iter()
        .filter(|a| !crate::qemu::probe::qemu_bin(paths, a).is_file())
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(format!("build finished but qemu binaries missing for: {}", missing.join(", ")));
    }
    logf(format!("qemu {} installed under {}", r.git_ref, prefix.display()));

    // 8. optional cleanup: keep only the installed tree (src + build dir are big)
    if opts.delete_source {
        for d in [paths.qemu_src(), paths.qemu_build()] {
            if d.exists() {
                logf(format!("removing {}", d.display()));
                match fs::remove_dir_all(&d) {
                    Ok(()) => {}
                    Err(e) => logf(format!("warning: could not remove {}: {e}", d.display())),
                }
            }
        }
    }
    Ok(r)
}

#[allow(dead_code)]
fn _keep(_: &Paths, _: &str) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdl_scale_patch_applies_and_is_idempotent() {
        let d = std::env::temp_dir().join(format!("mymkvm-sdlpatch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("ui")).unwrap();
        let src = d.join("ui/sdl2-2d.c");
        let orig = "void f(void) {\n    SDL_RenderSetLogicalSize(scon->real_renderer,\n                             surface_width(new_surface),\n                             surface_height(new_surface));\n}\nvoid g(void) {\n    SDL_RenderClear(scon->real_renderer);\n    SDL_RenderCopy(scon->real_renderer, scon->texture, NULL, NULL);\n    SDL_RenderPresent(scon->real_renderer);\n}\n";
        fs::write(&src, orig).unwrap();
        // synthetic OpenGL path files (console-gl.c viewport + sdl2-gl.c scanout blit)
        let glc = d.join("ui/console-gl.c");
        fs::write(
            &glc,
            "void v(void) {\n    gw = surface_width(surface);\n    gh = surface_height(surface);\n\n    sw = (float)ww/gw;\n}\n",
        )
        .unwrap();
        let sgl = d.join("ui/sdl2-gl.c");
        fs::write(
            &sgl,
            "void s(void) {\n    SDL_GetWindowSize(scon->real_window, &ww, &wh);\n    egl_fb_setup_default(&scon->win_fb, ww, wh, 0, 0);\n    egl_fb_blit(&scon->win_fb, &scon->guest_fb, !scon->y0_top);\n}\n",
        )
        .unwrap();
        assert_eq!(apply_sdl_scale_patch(&d).unwrap(), true);
        let patched = fs::read_to_string(&src).unwrap();
        assert!(patched.contains("MYMKVM_PATCH"));
        assert!(patched.contains("MYMKVM_SDL_SCALE"));
        assert!(!patched.contains("SDL_RenderSetLogicalSize"));
        let glp = fs::read_to_string(&glc).unwrap();
        assert!(glp.contains("MYMKVM_PATCH") && glp.contains("glViewport((ww - dw) / 2, (wh - dh) / 2, dw, dh)"), "{glp}");
        let sgp = fs::read_to_string(&sgl).unwrap();
        assert!(sgp.contains("MYMKVM_PATCH") && sgp.contains("scon->win_fb.width = dw"), "{sgp}");
        assert_eq!(fs::read_to_string(&glc).unwrap(), glp);
        assert_eq!(fs::read_to_string(&sgl).unwrap(), sgp);
        // idempotent
        assert_eq!(apply_sdl_scale_patch(&d).unwrap(), true);
        assert_eq!(fs::read_to_string(&src).unwrap(), patched);
        // unknown layout (all files unrecognized) -> false, files untouched
        fs::write(&src, "int x;\n").unwrap();
        fs::write(&glc, "int x;\n").unwrap();
        fs::write(&sgl, "int x;\n").unwrap();
        assert_eq!(apply_sdl_scale_patch(&d).unwrap(), false);
        assert_eq!(fs::read_to_string(&src).unwrap(), "int x;\n");
        assert_eq!(fs::read_to_string(&glc).unwrap(), "int x;\n");
        assert_eq!(fs::read_to_string(&sgl).unwrap(), "int x;\n");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn configure_flags_shape() {
        let o = BuildOptions::default();
        let f = default_configure_flags(Path::new("/x/inst"), &["aarch64-softmmu".into(), "x86_64-softmmu".into()], &o);
        assert!(f.contains(&"--target-list=aarch64-softmmu,x86_64-softmmu".to_string()));
        assert!(f.contains(&"--prefix=/x/inst".to_string()));
        assert!(f.iter().any(|x| x == "--enable-sdl"));
        assert!(f.iter().any(|x| x == "--disable-gtk"));
        assert!(f.iter().any(|x| x == "--enable-slirp"));
        assert!(f.iter().any(|x| x == "--enable-membarrier"));
        assert!(f.iter().any(|x| x == "-Doptimization=3"));
        assert!(f.iter().any(|x| x == "--enable-lto"));
        assert!(f.iter().any(|x| x.contains("-march=native")));

        // LTO + native off -> portable build, no lto/native flags
        let port = BuildOptions { lto: false, native: false, compiler: "gcc".into(), delete_source: false };
        let f = default_configure_flags(Path::new("/x/inst"), &["x86_64-softmmu".into()], &port);
        assert!(!f.iter().any(|x| x == "--enable-lto"));
        assert!(!f.iter().any(|x| x.contains("-march=native")));
        assert!(f.iter().any(|x| x == "--cc=gcc"));
        assert!(f.iter().any(|x| x == "-Doptimization=3"));
    }
}
