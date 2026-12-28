//! mymkvm entry point: GUI (default) or headless maintenance subcommands.

use mymkvm::paths::Paths;
use mymkvm::pool::Pool;
use mymkvm::qemu::firmware;
use mymkvm::qemu::recipe::{self, RefChoice};
use mymkvm::{app, vm};
use std::process::exit;

const USAGE: &str = "mymkvm — rootless QEMU VM manager with a content-addressed chunk pool

USAGE:
  mymkvm [--data-dir DIR]                 launch the GUI (data dir defaults to <binary dir>/data)
  mymkvm build-qemu --arches aarch64,x86_64 [--ref latest|main]
                    [--compiler auto|gcc|clang] [--no-lto] [--no-native] [--keep-source]
                    [--rebuild]   rebuild the pinned recipe as-is (re-applies source patches)
  mymkvm fetch-firmware                   fetch pinned prebuilt edk2 blobs
  mymkvm gc                               offline GC (all VMs must be stopped)
  mymkvm list                             list VMs
  mymkvm --version | --help
";

fn main() {
    let mut args = std::env::args().skip(1).peekable();
    let mut data_dir: Option<String> = None;
    let mut cmd: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--version" | "-V" => {
                println!("mymkvm {}", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                print!("{USAGE}");
                return;
            }
            "--data-dir" => {
                data_dir = args.next();
            }
            "build-qemu" | "fetch-firmware" | "gc" | "list" | "start" if cmd.is_none() => {
                cmd = Some(a);
            }
            _ => rest.push(a),
        }
    }
    let paths = match data_dir {
        Some(d) => Paths::from_data(d),
        None => Paths::discover(),
    };
    if let Err(e) = paths.create_all() {
        eprintln!("mymkvm: cannot create data dirs under {}: {e}", paths.data.display());
        exit(1);
    }
    let code = match cmd.as_deref() {
        None => match app::run_gui(paths) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("mymkvm: GUI error: {e}");
                1
            }
        },
        Some("build-qemu") => cmd_build_qemu(&paths, &rest),
        Some("fetch-firmware") => cmd_fetch_firmware(&paths),
        Some("gc") => cmd_gc(&paths),
        Some("list") => cmd_list(&paths),
        Some("start") => cmd_start(&paths, &rest),
        Some(_) => 2,
    };
    if code != 0 {
        exit(code);
    }
}

fn cmd_build_qemu(paths: &Paths, rest: &[String]) -> i32 {
    let mut choice = RefChoice::LatestRelease;
    let mut arches: Vec<String> = Vec::new();
    let mut opts = mymkvm::qemu::build::load_options(paths);
    let mut opts_changed = false;
    let mut rebuild = false;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--ref" => {
                choice = match it.next().map(|s| s.as_str()) {
                    Some("main") => RefChoice::GitMain,
                    _ => RefChoice::LatestRelease,
                };
            }
            "--arches" => {
                if let Some(v) = it.next() {
                    arches = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
                }
            }
            "--compiler" => {
                match it.next().map(|s| s.as_str()) {
                    Some(c @ ("auto" | "gcc" | "clang")) => opts.compiler = c.to_string(),
                    other => {
                        eprintln!("--compiler expects auto|gcc|clang (got {:?})", other);
                        return 2;
                    }
                }
                opts_changed = true;
            }
            "--no-lto" => {
                opts.lto = false;
                opts_changed = true;
            }
            "--no-native" => {
                opts.native = false;
                opts_changed = true;
            }
            "--keep-source" => {
                opts.delete_source = false;
                opts_changed = true;
            }
            "--rebuild" => {
                rebuild = true;
            }
            other => {
                eprintln!("unknown option {other}");
                return 2;
            }
        }
    }
    if opts_changed {
        if let Err(e) = mymkvm::qemu::build::save_options(paths, &opts) {
            eprintln!("mymkvm: cannot save build options: {e}");
            return 1;
        }
    }
    if arches.is_empty() && !rebuild {
        eprintln!("choose the guest arches to build, e.g. --arches x86_64,aarch64");
        return 2;
    }
    let log = |s: String| {
        println!("{s}");
    };
    let r = if rebuild {
        match recipe::read_recipe(paths) {
            Some(r) => {
                log(format!("rebuilding pinned recipe {} ({})", r.git_ref, r.ref_kind));
                r
            }
            None => {
                eprintln!("--rebuild: no pinned recipe at {}", paths.recipe().display());
                return 1;
            }
        }
    } else {
        match recipe::ensure_recipe(paths, choice, &arches, true, &log) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("mymkvm: recipe resolve failed: {e}");
                return 1;
            }
        }
    };
    match mymkvm::qemu::build::build_all(paths, &r, &log) {
        Ok(r2) => {
            println!("built QEMU {} -> {}", r2.git_ref, paths.qemu_inst().display());
            0
        }
        Err(e) => {
            eprintln!("mymkvm: build failed: {e}");
            1
        }
    }
}

fn cmd_fetch_firmware(paths: &Paths) -> i32 {
    let log = |s: String| println!("{s}");
    match firmware::fetch_edk2(paths, &log) {
        Ok(st) => {
            println!("firmware {} ready ({} blobs)", st.edk2_release, st.blobs.len());
            0
        }
        Err(e) => {
            eprintln!("mymkvm: firmware fetch failed: {e}");
            1
        }
    }
}

fn cmd_gc(paths: &Paths) -> i32 {
    let pool = match Pool::open_or_init(&paths.data) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mymkvm: pool open failed: {e}");
            return 1;
        }
    };
    match pool.gc() {
        Ok(g) => {
            println!(
                "GC done: folded {} disk(s), swept {} objects ({} bytes), kept {} objects ({} bytes), generation {}",
                g.fold.disks.len(),
                g.swept_objects,
                g.swept_bytes,
                g.kept_objects,
                g.kept_bytes,
                g.generation
            );
            0
        }
        Err(e) => {
            eprintln!("mymkvm: GC failed: {e}");
            1
        }
    }
}

static STOP_FLAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_stop_signal(_sig: libc::c_int) {
    STOP_FLAG.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// `mymkvm start <vmid>`: boot the VM headless of the GUI (QEMU opens its own window),
/// wait for it, fold on exit. SIGINT/SIGTERM trigger a graceful guest shutdown.
fn cmd_start(paths: &Paths, rest: &[String]) -> i32 {
    let mut vmid: Option<String> = None;
    for a in rest {
        if a.starts_with('-') {
            eprintln!("unknown option {a}");
            return 2;
        }
        if vmid.is_none() {
            vmid = Some(a.clone());
        }
    }
    let Some(vmid) = vmid else {
        eprintln!("usage: mymkvm [--data-dir DIR] start <vmid>");
        return 2;
    };
    let pool = match Pool::open_or_init(&paths.data) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mymkvm: pool open failed: {e}");
            return 1;
        }
    };
    let meta = match pool.read_meta(&vmid) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("mymkvm: {e}");
            return 1;
        }
    };
    let _lock = match mymkvm::fsutil::PoolLock::try_shared(&paths.data) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("mymkvm: pool lock: {e}");
            return 1;
        }
    };
    let ctx = mymkvm::qemu::run::RunCtx::for_vm(paths, &vmid);
    let argv = match mymkvm::qemu::run::build_argv(paths, &meta, &ctx) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("mymkvm: cannot start VM: {e}");
            return 1;
        }
    };
    let _ = std::fs::create_dir_all(paths.logs());
    let _ = std::fs::remove_file(&ctx.qmp_socket);
    let _ = std::fs::remove_file(&ctx.qga_socket);
    let live = match pool.start_live(&vmid) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("mymkvm: {e}");
            return 1;
        }
    };
    unsafe {
        libc::signal(libc::SIGINT, on_stop_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_stop_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let pin = mymkvm::qemu::run::pin_plan(&meta);
    let mut qenv: Vec<(String, String)> = Vec::new();
    match meta.window_scale.trim() {
        "pixel" => qenv.push(("MYMKVM_SDL_SCALE".into(), "pixel".into())),
        "integer" => qenv.push(("MYMKVM_SDL_SCALE".into(), "integer".into())),
        _ => {}
    }
    let mut child = match mymkvm::qemu::run::spawn_qemu_with_env(&argv, &qenv) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mymkvm: {e}");
            live.stop();
            return 1;
        }
    };
    if !pin.is_empty() {
        mymkvm::qemu::run::pin_vcpu_threads(child.id() as i32, pin);
    }
    println!("mymkvm: {} ({}) running — close the QEMU window or send SIGINT/SIGTERM to stop", meta.name, vmid);
    let mut stopping = false;
    let code: i32 = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().unwrap_or(-1),
            Ok(None) => {}
            Err(e) => {
                eprintln!("mymkvm: wait failed: {e}");
                break -1;
            }
        }
        if STOP_FLAG.load(std::sync::atomic::Ordering::SeqCst) && !stopping {
            stopping = true;
            println!("mymkvm: stopping {}...", meta.name);
            let qga = mymkvm::guest_agent::socket_path(&paths.data, &vmid);
            let mut asked = false;
            if meta.guest_agent && mymkvm::guest_agent::ping(&qga) && mymkvm::guest_agent::shutdown(&qga).is_ok() {
                asked = true;
            }
            if !asked {
                let _ = mymkvm::qmp::system_powerdown(&ctx.qmp_socket, std::time::Duration::from_secs(5));
            }
            let wait_for = |child: &mut std::process::Child, secs: u64| -> bool {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
                while std::time::Instant::now() < deadline {
                    if let Ok(Some(_)) = child.try_wait() {
                        return true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                false
            };
            if !wait_for(&mut child, 20) {
                unsafe {
                    libc::kill(child.id() as i32, libc::SIGTERM);
                }
                if !wait_for(&mut child, 5) {
                    unsafe {
                        libc::kill(child.id() as i32, libc::SIGKILL);
                    }
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    live.stop();
    println!("mymkvm: {} exited (code {code}); folding deltas...", meta.name);
    match pool.fold_vm(&vmid) {
        Ok(r) => {
            println!(
                "mymkvm: folded {} disk(s): {} new objects, {} rechunked",
                r.disks.len(),
                r.new_objects,
                r.bytes_rechunked
            );
            let cfg = mymkvm::pool::load_auto_gc(paths);
            match pool.auto_gc_if_needed(&cfg) {
                Ok(Some(g)) => println!("mymkvm: auto-GC swept {} objects ({} bytes)", g.swept_objects, g.swept_bytes),
                Ok(None) => {}
                Err(e) => eprintln!("mymkvm: auto-GC failed: {e}"),
            }
        }
        Err(e) => {
            eprintln!("mymkvm: fold failed: {e}");
            return 1;
        }
    }
    0
}

fn cmd_list(paths: &Paths) -> i32 {
    let pool = match Pool::open_or_init(&paths.data) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("mymkvm: pool open failed: {e}");
            return 1;
        }
    };
    for m in pool.list_vms().unwrap_or_default() {
        let disks: Vec<String> = m
            .disks
            .iter()
            .map(|d| match d.kind {
                vm::DiskKind::Pool => {
                    match pool.read_disk(d.disk.trim()) {
                        Ok(pd) => format!("{}({}M{})", pd.name, pd.size_mb, if d.readonly { ",ro" } else { "" }),
                        Err(_) => format!("?{}", d.disk),
                    }
                }
                vm::DiskKind::Image => format!("image:{}", d.path),
            })
            .collect();
        println!(
            "{}  {:<20} arch={} vcpus={} ram={}M disks=[{}]",
            m.id,
            m.name,
            m.arch,
            m.vcpus,
            m.ram_mb,
            disks.join(", ")
        );
    }
    0
}
