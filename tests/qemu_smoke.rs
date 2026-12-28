//! Real-QEMU smoke test against the built install (run manually, env-gated):
//!
//!   MYKKVM_SMOKE_DATA=/abs/path/to/data cargo test --test qemu_smoke -- --nocapture
//!
//! It creates throwaway VMs in that data dir's pool, starts our in-process NBD server,
//! spawns the *built* qemu-system-<arch> with the argv our run module produces, checks the
//! process stays alive with the NBD disk attached and exits cleanly on SIGTERM, then folds.

use mymkvm::paths::Paths;
use mymkvm::pool::Pool;
use mymkvm::qemu::probe;
use mymkvm::qemu::run::{self, RunCtx};
use mymkvm::vm::{DiskCfg, VmMeta};
use std::time::Duration;

fn data_dir() -> Option<Paths> {
    let d = std::env::var("MYKKVM_SMOKE_DATA").ok()?;
    Some(Paths::from_data(d))
}

fn smoke_arch(paths: &Paths, arch: &str) {
    if !probe::qemu_bin(paths, arch).is_file() {
        eprintln!("[smoke] qemu-system-{arch} not built, skipping");
        return;
    }
    let pool = Pool::open_or_init(&paths.data).unwrap();
    let id = format!("5{},{}", if arch == "x86_64" { "1" } else { "2" }, std::process::id() % 1000);
    let id: String = id.chars().filter(|c| c.is_ascii_hexdigit()).take(8).collect();
    let id = format!("{id:0<8}");
    let mut meta = VmMeta::new_default(id.clone(), format!("smoke-{arch}"), arch.into());
    meta.ram_mb = 256;
    meta.vcpus = 1;
    let _ = pool.delete_vm(&id);
    let d = pool.create_disk(&format!("smoke-{arch}-disk0"), 64).unwrap();
    meta.disks = vec![DiskCfg::attach(d.id)];
    meta.guest_agent = true;
    meta.serial = true;
    pool.create_vm(&meta).unwrap();

    let live = pool.start_live(&id).unwrap();
    let ctx = RunCtx::for_vm(paths, &id);
    let argv = run::build_argv(paths, &meta, &ctx).unwrap();
    eprintln!("[smoke] {arch} argv: {}", argv.join(" "));
    let mut child = run::spawn_qemu(&argv).unwrap();

    // give QEMU time to connect to NBD, load firmware, enter main loop
    std::thread::sleep(Duration::from_secs(5));
    match child.try_wait().unwrap() {
        Some(st) => {
            let serial = std::fs::read_to_string(&ctx.serial_log).unwrap_or_default();
            let _ = std::fs::remove_file(&ctx.serial_log);
            panic!("qemu-system-{arch} exited early: {st}\nserial log:\n{serial}");
        }
        None => eprintln!("[smoke] {arch}: qemu alive after 5s (pid {})", child.id()),
    }
    // NBD socket exists; qemu-img can talk to our server while the VM is up
    assert!(live.socket.exists(), "nbd socket missing");
    let url = format!("nbd+unix:///disk0?socket={}", live.socket.display());
    let out = std::process::Command::new("qemu-img").args(["info", "--output=json", &url]).output().unwrap();
    assert!(out.status.success(), "qemu-img info failed while VM running: {}", String::from_utf8_lossy(&out.stderr));

    // graceful-ish kill then wait
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let st = child.wait().unwrap();
    eprintln!("[smoke] {arch}: qemu exited on SIGTERM ({st})");
    live.stop(); // commits buffered block writes
    eprintln!("[smoke] {arch}: live stop + commit ok");
    let did = meta.disks.first().map(|d| d.disk.clone()).unwrap_or_default();
    pool.delete_vm(&id).unwrap();
    if !did.is_empty() {
        let _ = pool.delete_disk(&did);
    }
    let _ = std::fs::remove_file(&ctx.serial_log);
    let _ = std::fs::remove_file(&ctx.qmp_socket);
    let _ = std::fs::remove_file(&ctx.qga_socket);
}

#[test]
fn boot_x86_64_and_aarch64_with_built_qemu() {
    let Some(paths) = data_dir() else {
        eprintln!("MYKKVM_SMOKE_DATA not set, skipping real-QEMU smoke test");
        return;
    };
    smoke_arch(&paths, "x86_64");
    smoke_arch(&paths, "aarch64");
}
