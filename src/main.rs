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
  mymkvm build-qemu [--ref latest|main] [--arches aarch64,x86_64]
                    [--compiler auto|gcc|clang] [--no-lto] [--no-native] [--keep-source]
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
            "build-qemu" | "fetch-firmware" | "gc" | "list" if cmd.is_none() => {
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
    if arches.is_empty() {
        arches = vec!["x86_64".into(), "aarch64".into()];
    }
    let log = |s: String| {
        println!("{s}");
    };
    let r = match recipe::ensure_recipe(paths, choice, &arches, true, &log) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("mymkvm: recipe resolve failed: {e}");
            return 1;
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
                vm::DiskKind::Pool => format!("pool:{}M", d.size_mb),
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
