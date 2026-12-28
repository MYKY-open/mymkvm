//! End-to-end pool integration tests: write-back block cache -> commit -> GC, dedup,
//! snapshots, resize, import/export, shared pool disks, real qemu-io NBD checks, offline trim.

use mymkvm::pool::{Pool, ResizeOutcome};
use mymkvm::paths::Paths;
use mymkvm::vm::{DiskCfg, VmMeta};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn setup(name: &str) -> (Paths, Pool) {
    let d = std::env::temp_dir().join(format!("mymkvm-it-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    let p = Paths::from_data(&d);
    p.create_all().unwrap();
    let pool = Pool::open_or_init(&p.data).unwrap();
    (p, pool)
}

fn mkvm(pool: &Pool, id: &str, size_mb: u64) -> VmMeta {
    let d = pool.create_disk(&format!("{id}-disk0"), size_mb).unwrap();
    let mut m = VmMeta::new_default(id.into(), format!("vm-{id}"), "x86_64".into());
    m.disks = vec![DiskCfg::attach(d.id)];
    pool.create_vm(&m).unwrap();
    m
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    let mut x = (seed as u64) | 1;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        for b in x.to_le_bytes() {
            if out.len() < len {
                out.push(b);
            }
        }
    }
    out
}

fn rand_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        for b in (x >> 32).to_le_bytes() {
            if out.len() < len {
                out.push(b);
            }
        }
    }
    out
}

fn read_disk(pool: &Pool, vmid: &str, disk: usize, off: u64, len: usize) -> Vec<u8> {
    let map = pool.load_map(vmid, disk).unwrap();
    let mut buf = vec![0u8; len];
    map.read(&pool.backing(), off, &mut buf).unwrap();
    buf
}

/// Write through the live NBD disk and commit on stop.
fn write_committed(pool: &Pool, vmid: &str, disk: usize, writes: &[(u64, &[u8])]) {
    let live = pool.start_live(vmid).unwrap();
    let ld = live.disks[disk].clone();
    for (off, data) in writes {
        ld.write(*off, data).unwrap();
    }
    drop(ld);
    live.stop();
}

/// Buffered write-back: nothing hits the object store until commit (guest FLUSH / stop / cap).
#[test]
fn write_back_buffers_until_commit_then_gc_sweeps() {
    let (_p, pool) = setup("live");
    let m = mkvm(&pool, "aaaa0001", 8);
    let live = pool.start_live("aaaa0001").unwrap();
    let ld = live.disks[0].clone();
    ld.write(4096, &pattern(8192, 3)).unwrap();
    ld.write(100_000, b"middle").unwrap();
    ld.zero(5000, 100).unwrap();
    // still buffered: no objects written, map on disk untouched
    assert_eq!(pool.objects.list().len(), 0, "writes must not touch the object store before commit");
    assert!(ld.dirty_bytes() > 0);
    assert_eq!(pool.stats().unwrap().objects_bytes, 0);
    // reads see the buffered data
    let cache = mymkvm::pool::cache::ChunkCache::new(1 << 20);
    let mut b = vec![0u8; 8192];
    ld.read(4096, &mut b, &cache).unwrap();
    assert_eq!(&b[..904], &pattern(8192, 3)[..904]);
    assert!(b[904..1004].iter().all(|&x| x == 0));
    // commit on stop
    drop(ld);
    live.stop();
    assert!(pool.objects.list().len() > 0, "commit must write objects");
    let got = read_disk(&pool, "aaaa0001", 0, 4096, 8192);
    let want = pattern(8192, 3);
    assert_eq!(&got[..904], &want[..904], "prefix before zeroed range");
    assert!(got[904..1004].iter().all(|&x| x == 0), "trimmed range zero");
    assert_eq!(&got[1004..], &want[1004..], "suffix after zeroed range");
    assert_eq!(read_disk(&pool, "aaaa0001", 0, 100_000, 6), b"middle");
    assert_eq!(pool.load_map("aaaa0001", 0).unwrap().size, 8 * 1024 * 1024);

    // overwrite the same region: old block objects become dead -> GC sweeps them
    write_committed(&pool, "aaaa0001", 0, &[(4096, &pattern(8192, 9))]);
    let st = pool.stats().unwrap();
    assert!(st.dead_bytes > 0, "overwritten blocks are dead: {}", st.dead_bytes);
    assert!(st.gc_recommended());
    let g = pool.gc().unwrap();
    assert!(g.swept_objects > 0);
    assert_eq!(g.swept_bytes, st.dead_bytes);
    assert_eq!(pool.stats().unwrap().dead_bytes, 0);
    // content after GC is the new pattern
    assert_eq!(read_disk(&pool, "aaaa0001", 0, 4096, 8192), pattern(8192, 9));

    // deleting the pool disk makes all its objects dead -> GC empties the store
    pool.delete_vm("aaaa0001").unwrap();
    assert_eq!(pool.stats().unwrap().dead_bytes, 0, "pool disk keeps objects alive");
    pool.delete_disk(&m.disks[0].disk).unwrap();
    pool.gc().unwrap();
    assert_eq!(pool.stats().unwrap().object_count, 0);
    assert_eq!(pool.stats().unwrap().physical, 0);
}

/// Identical blocks across disks dedup to one object; all-zero blocks store nothing.
#[test]
fn block_dedup_and_zero_blocks() {
    let (_p, pool) = setup("dedup");
    let a = mkvm(&pool, "bbbb0010", 8);
    let b = mkvm(&pool, "bbbb0011", 8);
    let shared = rand_bytes(256 << 10, 42);
    write_committed(&pool, &a.id, 0, &[(0, &shared)]);
    let objs_a = pool.objects.list().len();
    assert_eq!(objs_a, 4, "256 KiB random = 4 distinct blocks");
    // identical data in another VM: dedup -> no new objects
    write_committed(&pool, &b.id, 0, &[(0, &shared)]);
    assert_eq!(pool.objects.list().len(), objs_a, "identical blocks are stored once");
    // zero blocks: clearing a block stores nothing
    write_committed(&pool, &a.id, 0, &[(64 << 10, &vec![0u8; 64 << 10])]);
    assert_eq!(pool.load_map(&a.id, 0).unwrap().blocks.len(), 3);
    let st = pool.stats().unwrap();
    assert!(st.dedup_ratio() > 1.5, "dedup ratio {}", st.dedup_ratio());
    assert!(st.shared_bytes > 0 && st.exclusive_bytes > 0);
    let _ = b;
}

/// Snapshot create / rollback / clone / delete; snapshots pin objects.
#[test]
fn snapshots_create_rollback_clone_delete() {
    let (_p, pool) = setup("snap");
    mkvm(&pool, "bbbb0001", 4);
    let data = pattern(1024 * 1024, 9);
    pool.import_raw_reader("bbbb0001", 0, &mut data.as_slice()).unwrap();
    let info = pool.snapshot_create("bbbb0001", "clean").unwrap();
    assert_eq!(info.size, 4 * 1024 * 1024);
    assert!(pool.snapshot_create("bbbb0001", "clean").is_err(), "duplicate name rejected");
    assert!(pool.snapshot_create("bbbb0001", "../bad").is_err());

    // overwrite disk content and gc
    let data2 = pattern(1024 * 1024, 42);
    pool.import_raw_reader("bbbb0001", 0, &mut data2.as_slice()).unwrap();
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data2[..100].to_vec());
    let g = pool.gc().unwrap();
    assert!(g.kept_objects > 0);
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data2[..100].to_vec());

    // rollback restores original
    pool.snapshot_rollback("bbbb0001", "clean").unwrap();
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data[..100].to_vec());

    // clone into a new VM (new pool disk from the snapshot map; objects shared)
    let clone = pool.snapshot_clone("bbbb0001", "clean", "bbbb0002", "clone-vm").unwrap();
    assert_eq!(clone.id, "bbbb0002");
    assert_eq!(read_disk(&pool, "bbbb0002", 0, 0, 100), data[..100].to_vec());
    let clone_disk = clone.disks[0].disk.clone();

    // overwrite original again; delete clone VM+disk so only the snapshot pins old data
    pool.import_raw_reader("bbbb0001", 0, &mut data2.as_slice()).unwrap();
    pool.delete_vm("bbbb0002").unwrap();
    pool.delete_disk(&clone_disk).unwrap();
    let before = pool.stats().unwrap();
    pool.snapshot_delete("bbbb0001", "clean").unwrap();
    let after = pool.stats().unwrap();
    assert!(after.dead_bytes > before.dead_bytes, "snapshot deletion should unpin objects");
    pool.gc().unwrap();
    assert_eq!(pool.stats().unwrap().dead_bytes, 0);
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data2[..100].to_vec());
    assert!(pool.snapshot_list("bbbb0001").is_empty());
}

/// Grow/shrink are metadata+drop operations (no data rewrite); partial last block trims.
#[test]
fn grow_and_shrink_blocks() {
    let (_p, pool) = setup("resize");
    let m = mkvm(&pool, "cccc0001", 4);
    let did = m.disks[0].disk.clone();
    let data = pattern(3 << 20, 7);
    write_committed(&pool, "cccc0001", 0, &[(0, &data)]);

    // grow 4 -> 8 MiB: data intact, new tail reads zero
    let out = pool.resize_disk("cccc0001", 0, 8 << 20).unwrap();
    assert_eq!(out, ResizeOutcome::Grown { from: 4 << 20, to: 8 << 20 });
    assert_eq!(pool.read_disk(&did).unwrap().size_mb, 8);
    assert_eq!(read_disk(&pool, "cccc0001", 0, 0, 1024), data[..1024].to_vec());
    assert!(read_disk(&pool, "cccc0001", 0, 6 << 20, 4096).iter().all(|&b| b == 0));

    // shrink 8 -> 2 MiB + 1000 bytes: drops blocks beyond, trims the partial last block
    let new_size = (2 << 20) + 1000;
    let out = pool.resize_disk("cccc0001", 0, new_size).unwrap();
    match out {
        ResizeOutcome::Shrunk { from, to, blocks_dropped } => {
            assert_eq!((from, to), (8 << 20, new_size));
            assert!(blocks_dropped > 0, "blocks beyond the new end must be dropped");
        }
        other => panic!("expected shrunk, got {other:?}"),
    }
    // content below the new size is untouched (incl. the trimmed partial last block)
    assert_eq!(read_disk(&pool, "cccc0001", 0, 0, new_size as usize), data[..new_size as usize].to_vec());
    // grow back: the old tail is gone (zero), not resurrected; the padded partial block reads fine
    pool.resize_disk("cccc0001", 0, 4 << 20).unwrap();
    assert_eq!(read_disk(&pool, "cccc0001", 0, 0, new_size as usize), data[..new_size as usize].to_vec());
    let tail = read_disk(&pool, "cccc0001", 0, new_size, 4096);
    assert!(tail.iter().all(|&b| b == 0), "bytes after the trimmed point are zero: {tail:?}");
    // unchanged resize is a no-op
    assert_eq!(pool.resize_disk("cccc0001", 0, 4 << 20).unwrap(), ResizeOutcome::Unchanged { size: 4 << 20 });
    // dropped blocks are dead objects -> GC reclaims
    assert!(pool.stats().unwrap().dead_bytes > 0);
    pool.gc().unwrap();
    assert_eq!(pool.stats().unwrap().dead_bytes, 0);
}

#[test]
fn import_export_raw_and_qcow2() {
    let (p, pool) = setup("io");
    mkvm(&pool, "dddd0001", 4);
    let data = pattern(2 * 1024 * 1024, 5);

    let src = p.images().join("src.raw");
    fs::write(&src, &data).unwrap();
    let qimg = mymkvm::pool::img::resolve_qemu_img(&p.data);
    let rep = pool.import_disk("dddd0001", 0, &src, &qimg).unwrap();
    assert_eq!(rep.size, data.len() as u64);
    assert_eq!(read_disk(&pool, "dddd0001", 0, 0, 1024), data[..1024].to_vec());

    let out_raw = p.images().join("out.raw");
    pool.export_disk("dddd0001", 0, &out_raw, false, &qimg).unwrap();
    let back = fs::read(&out_raw).unwrap();
    assert_eq!(back.len(), 4 * 1024 * 1024);
    assert_eq!(&back[..data.len()], &data[..]);
    assert!(back[data.len()..].iter().all(|&b| b == 0));

    if Command::new(&qimg).arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        let out_q = p.images().join("out.qcow2");
        pool.export_disk("dddd0001", 0, &out_q, true, &qimg).unwrap();
        assert!(out_q.is_file());
        mkvm(&pool, "dddd0002", 4);
        let r2 = pool.import_disk("dddd0002", 0, &out_q, &qimg).unwrap();
        assert_eq!(r2.size, 4 * 1024 * 1024);
        assert_eq!(read_disk(&pool, "dddd0002", 0, 0, 1024), data[..1024].to_vec());
    }
}

#[test]
fn shared_disks_clone_attach_ro_and_locks() {
    let (_p, pool) = setup("share");
    // A: attach its own named pool disk 'base-root'
    let a_disk = pool.create_disk("base-root", 8).unwrap();
    let mut a = VmMeta::new_default("aaaa1001".into(), "vm-a".into(), "x86_64".into());
    a.disks = vec![DiskCfg::attach(a_disk.id.clone())];
    pool.create_vm(&a).unwrap();
    write_committed(&pool, &a.id, 0, &[(4096, &pattern(8192, 5))]);
    let a_before = read_disk(&pool, &a.id, 0, 4096, 8192);

    // --- pool-level clone: map copy, independent afterwards ---
    let b_disk = pool.clone_disk(&a_disk.id, "clone-of-root").unwrap();
    assert_eq!(b_disk.cloned_from, "base-root");
    let mut b = VmMeta::new_default("aaaa1002".into(), "vm-b".into(), "x86_64".into());
    b.disks = vec![DiskCfg::attach(b_disk.id.clone())];
    pool.create_vm(&b).unwrap();
    assert_eq!(read_disk(&pool, &b.id, 0, 4096, 8192), a_before, "clone starts with source content");
    write_committed(&pool, &b.id, 0, &[(65536, &pattern(4096, 9))]);
    assert_eq!(read_disk(&pool, &a.id, 0, 4096, 8192), a_before, "source unchanged by clone writes");
    assert_eq!(read_disk(&pool, &b.id, 0, 65536, 4096), pattern(4096, 9));
    assert!(read_disk(&pool, &a.id, 0, 65536, 4096).iter().all(|&x| x == 0));

    // --- same pool disk attached to two VMs: C rw (exclusive), D ro (shared) ---
    let mut c = VmMeta::new_default("aaaa1003".into(), "vm-c".into(), "x86_64".into());
    c.disks = vec![DiskCfg::attach(a_disk.id.clone())];
    pool.create_vm(&c).unwrap();
    let mut d = VmMeta::new_default("aaaa1004".into(), "vm-d".into(), "x86_64".into());
    d.disks = vec![DiskCfg::attach(a_disk.id.clone())];
    d.disks[0].readonly = true;
    pool.create_vm(&d).unwrap();
    assert_eq!(pool.disk_attached_by(&a_disk.id).len(), 3);
    let mut dup = c.clone();
    dup.disks.push(DiskCfg::attach(a_disk.id.clone()));
    assert!(pool.validate_attachments(&dup).is_err());
    assert!(pool.snapshot_create(&a.id, "s1").is_err(), "snapshot refused while disk is shared");
    assert!(pool.delete_disk(&a_disk.id).is_err(), "attached pool disk cannot be deleted");

    let live_c = pool.start_live(&c.id).unwrap();
    live_c.disks[0].write(131072, &pattern(4096, 7)).unwrap();
    assert!(pool.start_live(&a.id).is_err(), "second writer blocked");
    assert!(pool.start_live(&c.id).is_err(), "same VM twice blocked");
    assert!(pool.start_live(&d.id).is_err(), "ro attach blocked while a writer holds the disk");
    live_c.stop(); // commits
    assert_eq!(read_disk(&pool, &a.id, 0, 131072, 4096), pattern(4096, 7), "writes through C land on the shared pool disk");

    // --- read-only attach: several readers concurrently, writes rejected ---
    let live_d = pool.start_live(&d.id).unwrap();
    let mut d2 = VmMeta::new_default("aaaa1005".into(), "vm-d2".into(), "x86_64".into());
    d2.disks = vec![DiskCfg::attach(a_disk.id.clone())];
    d2.disks[0].readonly = true;
    pool.create_vm(&d2).unwrap();
    let live_d2 = pool.start_live(&d2.id).unwrap();
    let mut buf = vec![0u8; 16];
    live_d.disks[0].read(131072, &mut buf, &mymkvm::pool::cache::ChunkCache::new(1 << 20)).unwrap();
    assert_eq!(&buf, &pattern(4096, 7)[..16], "ro attach reads disk content");
    assert!(live_d.disks[0].write(131072, b"nope").is_err(), "ro attach rejects writes");
    assert!(pool.start_live(&a.id).is_err(), "writer blocked while ro readers attached");
    live_d.stop();
    live_d2.stop();

    // --- deleting the VM keeps its pool disk; GC keeps disk content ---
    pool.delete_vm(&a.id).unwrap();
    pool.gc().unwrap();
    assert_eq!(read_disk(&pool, &c.id, 0, 131072, 4096), pattern(4096, 7), "pool disk survives VM deletion + GC");
    assert_eq!(read_disk(&pool, &b.id, 0, 65536, 4096), pattern(4096, 9));
    pool.delete_vm(&c.id).unwrap();
    pool.delete_vm(&d.id).unwrap();
    pool.delete_vm(&d2.id).unwrap();
    pool.delete_disk(&a_disk.id).unwrap();
    pool.gc().unwrap();
    assert_eq!(read_disk(&pool, &b.id, 0, 4096, 8192), a_before, "clone keeps its base after original disk deleted + GC");
}

#[test]
fn second_start_live_is_refused() {
    let (_p, pool) = setup("runlock");
    let _m = mkvm(&pool, "aaaa0009", 8);
    let l1 = pool.start_live("aaaa0009").unwrap();
    let e = match pool.start_live("aaaa0009") {
        Ok(_) => panic!("second start_live must be refused"),
        Err(e) => e,
    };
    assert!(e.contains("already running"), "unexpected error: {e}");
    l1.stop();
    let l2 = pool.start_live("aaaa0009").unwrap();
    l2.stop();
}

#[test]
fn gc_refuses_while_pool_lock_held() {
    let (p, pool) = setup("lock");
    let _m = mkvm(&pool, "aaaa0030", 4);
    write_committed(&pool, "aaaa0030", 0, &[(0, &pattern(64 << 10, 1))]);
    let sh = mymkvm::fsutil::PoolLock::shared(&p.data).unwrap();
    assert!(pool.gc().is_err(), "GC must refuse while a shared pool lock is held");
    drop(sh);
    pool.gc().unwrap();
}

#[test]
fn qemu_io_speaks_our_nbd() {
    if Command::new("qemu-io").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        eprintln!("qemu-io not available, skipping");
        return;
    }
    let (_p, pool) = setup("qio");
    mkvm(&pool, "ffff0001", 4);
    let live = pool.start_live("ffff0001").unwrap();
    let sock = live.socket.clone();
    let url = format!("nbd+unix:///disk0?socket={}", sock.display());

    let info = Command::new("qemu-img").args(["info", "--output=json", &url]).output().unwrap();
    assert!(info.status.success(), "qemu-img info failed: {}", String::from_utf8_lossy(&info.stderr));
    let j: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(j["virtual-size"].as_u64().unwrap(), 4 * 1024 * 1024);

    let out = Command::new("qemu-io")
        .args([
            "-f", "raw", &url,
            "-c", "write -P 0xab 0 1M",
            "-c", "read -P 0xab 0 1M",
            "-c", "write -P 0xcd 512k 4k",
            "-c", "read -P 0xcd 512k 4k",
            "-c", "flush",
            "-c", "discard 0 64k",
            "-c", "read -P 0 0 64k",
            "-c", "read -P 0xab 64k 448k",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "qemu-io failed.\nstdout: {stdout}\nstderr: {stderr}");
    assert!(!stdout.contains("Pattern verification failed"), "pattern mismatch: {stdout}");
    assert!(stdout.contains("read 1048576/1048576 bytes"), "read 1M expected:\n{stdout}");

    live.stop(); // commits the dirty buffer
    let got = read_disk(&pool, "ffff0001", 0, 0, 1024 * 1024);
    assert!(got[..65536].iter().all(|&b| b == 0), "discard range must be zero");
    assert!(got[65536..512 * 1024].iter().all(|&b| b == 0xab));
    assert!(got[512 * 1024..512 * 1024 + 4096].iter().all(|&b| b == 0xcd));
    assert!(got[512 * 1024 + 4096..1024 * 1024].iter().all(|&b| b == 0xab));
    assert!(read_disk(&pool, "ffff0001", 0, 1024 * 1024, 4096).iter().all(|&b| b == 0));
    pool.gc().unwrap();
    assert_eq!(pool.stats().unwrap().dead_bytes, 0);
}

#[test]
fn multi_disk_vm() {
    let (_p, pool) = setup("multidisk");
    let mut m = VmMeta::new_default("1234abcd".into(), "multi".into(), "x86_64".into());
    let d1 = pool.create_disk("multi-d0", 2).unwrap();
    let d2 = pool.create_disk("multi-d1", 3).unwrap();
    m.disks = vec![DiskCfg::attach(d1.id), DiskCfg::attach(d2.id)];
    pool.create_vm(&m).unwrap();
    let live = pool.start_live("1234abcd").unwrap();
    assert_eq!(live.disks.len(), 2);
    assert_eq!(live.disks[0].export, "disk0");
    assert_eq!(live.disks[1].export, "disk1");
    assert_eq!(live.disks[0].size(), 2 * 1024 * 1024);
    assert_eq!(live.disks[1].size(), 3 * 1024 * 1024);
    live.disks[0].write(0, b"zero").unwrap();
    live.disks[1].write(0, b"one!").unwrap();
    live.stop();
    assert_eq!(read_disk(&pool, "1234abcd", 0, 0, 4), b"zero".to_vec());
    assert_eq!(read_disk(&pool, "1234abcd", 1, 0, 4), b"one!".to_vec());
}

/// Auto-GC: sweeps dead objects when above threshold and no VM holds the pool.
#[test]
fn auto_gc_respects_threshold_busy_and_disabled() {
    use mymkvm::pool::AutoGcConfig;
    let (p, pool) = setup("autogc");
    let vm = "aaaa0010";
    let _m = mkvm(&pool, vm, 32);
    write_committed(&pool, vm, 0, &[(0, &pattern(4 << 20, 1))]);
    write_committed(&pool, vm, 0, &[(0, &pattern(4 << 20, 2))]);
    let st = pool.stats().unwrap();
    assert!(st.dead_bytes > 1 << 20, "expected dead objects, got {}", st.dead_bytes);

    assert!(pool.auto_gc_if_needed(&AutoGcConfig { auto_gc: true, threshold_mb: 100_000 }).unwrap().is_none());
    assert!(pool.auto_gc_if_needed(&AutoGcConfig { auto_gc: false, threshold_mb: 1 }).unwrap().is_none());
    let sh = mymkvm::fsutil::PoolLock::shared(&p.data).unwrap();
    assert!(pool.auto_gc_if_needed(&AutoGcConfig { auto_gc: true, threshold_mb: 1 }).unwrap().is_none(), "must skip while a VM holds the shared lock");
    drop(sh);
    let g = pool
        .auto_gc_if_needed(&AutoGcConfig { auto_gc: true, threshold_mb: 1 })
        .unwrap()
        .expect("auto-GC should run");
    assert!(g.swept_objects > 0, "expected swept objects");
    assert!(pool.stats().unwrap().dead_bytes < 1 << 20, "dead bytes should be gone");
}

/// Stats breakdown: per-disk attribution adds up, dedup/shared/exclusive accounting is sane.
#[test]
fn stats_breakdown_and_dedup_accounting() {
    let (_p, pool) = setup("statsbd");
    let m1 = mkvm(&pool, "aaaa0020", 16);
    let m2 = mkvm(&pool, "aaaa0021", 16);
    let shared = pattern(2 << 20, 5);
    // highly compressible but every 64 KiB block distinct (so block dedup keeps them unique)
    let only1: Vec<u8> = (0..(1 << 20)).map(|i| if (i & 0xfff) < 16 { ((i >> 12) % 251) as u8 } else { 0xAB }).collect();
    write_committed(&pool, "aaaa0020", 0, &[(0, &shared), (4 << 20, &only1)]);
    write_committed(&pool, "aaaa0021", 0, &[(0, &shared)]);
    let st = pool.stats().unwrap();
    assert!(st.referenced_raw_bytes >= 2 * (2 << 20) + (1 << 20), "referenced {}", st.referenced_raw_bytes);
    assert!(st.unique_raw_bytes <= st.referenced_raw_bytes);
    assert!(st.shared_bytes > 0, "shared objects expected: {:?}", st.shared_bytes);
    assert!(st.exclusive_bytes > 0, "exclusive objects expected");
    assert!(st.dedup_ratio() > 1.0, "dedup ratio {}", st.dedup_ratio());
    assert!(st.compression_ratio() > 1.1, "compression {}", st.compression_ratio());
    let d1 = st.per_disk.iter().find(|d| d.disk_id == m1.disks[0].disk).unwrap();
    let d2 = st.per_disk.iter().find(|d| d.disk_id == m2.disks[0].disk).unwrap();
    assert_eq!(d1.logical, 16 << 20);
    assert_eq!(d1.blocks, 48, "2 MiB shared + 1 MiB extra = 48 blocks of 64 KiB");
    assert_eq!(d1.attached_by.len(), 1, "one VM attaches it: {:?}", d1.attached_by);
    assert!(d1.physical > d2.physical, "disk1 {} should exceed disk2 {}", d1.physical, d2.physical);
    let sum: u64 = st.per_disk.iter().map(|d| d.physical).sum();
    assert_eq!(sum, st.exclusive_bytes + st.shared_bytes, "attribution must add up");
    let _d_un = pool.create_disk("spare", 4).unwrap();
    let st2 = pool.stats().unwrap();
    let du = st2.per_disk.iter().find(|d| d.name == "spare").unwrap();
    assert!(du.attached_by.is_empty(), "unattached disk listed with no attachments");
    assert_eq!(du.logical, 4 << 20);
}

// ---------- offline host-side trim (NTFS / ext4 / FAT32 / exFAT / partitions) ----------

fn have(tool: &str) -> bool {
    Command::new(tool).arg("--help").output().is_ok()
}

fn tmp_path(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("mymkvm-{name}-{}", std::process::id()));
    let _ = fs::remove_file(&p);
    p
}

/// Write a full disk image into a pool VM disk (through the live path) and commit it.
fn pool_put_raw(pool: &Pool, vmid: &str, bytes: &[u8]) {
    let live = pool.start_live(vmid).unwrap();
    let ld = live.disks[0].clone();
    for (i, chunk) in bytes.chunks(1 << 20).enumerate() {
        ld.write((i << 20) as u64, chunk).unwrap();
    }
    drop(ld);
    live.stop();
}

/// Read the whole logical disk back out of the pool.
fn pool_get_raw(pool: &Pool, vmid: &str) -> Vec<u8> {
    let map = pool.load_map(vmid, 0).unwrap();
    let mut buf = vec![0u8; map.size as usize];
    map.read(&pool.backing(), 0, &mut buf).unwrap();
    buf
}

fn extent_bytes(pool: &Pool, vmid: &str) -> u64 {
    let m = pool.load_map(vmid, 0).unwrap();
    m.blocks.iter().map(|&(b, _)| m.block_len(b)).sum()
}

/// Overwrite every block that `debugfs testb` reports as free with garbage, so the image looks
/// like a disk that had old deleted data in its free space (independent of our own parser).
fn ext4_fill_free_with_garbage(img: &PathBuf, block_size: usize, seed: u8) {
    let size = fs::metadata(img).unwrap().len() as usize;
    let nblocks = size / block_size;
    let cmdfile = tmp_path("ext4-cmds.txt");
    let mut cmds = String::new();
    for b in 0..nblocks {
        cmds.push_str(&format!("testb {b}\n"));
    }
    fs::write(&cmdfile, cmds).unwrap();
    let out = Command::new("debugfs").arg("-f").arg(&cmdfile).arg(img).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let mut bytes = fs::read(img).unwrap();
    let mut nfree = 0usize;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Block ") {
            if rest.contains("not in use") {
                if let Some(num) = rest.split_whitespace().next().and_then(|x| x.parse::<usize>().ok()) {
                    if num < nblocks {
                        let mut g = pattern(block_size, seed.wrapping_add(num as u8));
                        // unique per block so the pool cannot dedup the garbage away
                        g[..8].copy_from_slice(&(num as u64).to_le_bytes());
                        bytes[num * block_size..(num + 1) * block_size].copy_from_slice(&g);
                        nfree += 1;
                    }
                }
            }
        }
    }
    assert!(nfree > nblocks / 2, "expected mostly-free ext4 image, got {nfree}/{nblocks}");
    fs::write(img, &bytes).unwrap();
    let _ = fs::remove_file(&cmdfile);
}

#[test]
fn ntfs_offline_trim_zeroes_free_clusters() {
    if !have("mkntfs") || !have("ntfscp") {
        eprintln!("ntfsprogs missing, skipping");
        return;
    }
    let (_p, pool) = setup("ntfstrim");
    let vmid = "ffff0002";
    let _m = mkvm(&pool, vmid, 64);
    let img = tmp_path("ntfs.img");
    let src = tmp_path("ntfs-src.bin");
    // "used before" disk: garbage everywhere, then format over it (free clusters keep old bytes)
    fs::write(&img, pattern(64 << 20, 11)).unwrap();
    assert!(Command::new("mkntfs").args(["-F", "-Q", "-L", "t"]).arg(&img).status().unwrap().success());
    let data = pattern(300 * 1024, 7);
    fs::write(&src, &data).unwrap();
    let out = Command::new("ntfscp").arg(&img).arg(&src).arg("hello.bin").output().unwrap();
    assert!(out.status.success(), "ntfscp: {}", String::from_utf8_lossy(&out.stderr));
    let img_bytes = fs::read(&img).unwrap();

    pool_put_raw(&pool, vmid, &img_bytes);
    let before = extent_bytes(&pool, vmid);
    assert!(before > 60 << 20, "image should be stored, got {before}");

    let rep = pool.trim_free_space(vmid, 0).unwrap();
    assert!(rep.parts.iter().any(|(off, fs, fb)| *off == 0 && fs == "ntfs" && *fb > 40 << 20), "parts: {:?}", rep.parts);
    assert!(rep.free_bytes > 40 << 20);
    let after = extent_bytes(&pool, vmid);
    assert!(after < 20 << 20, "trim should drop free-space extents: {after} bytes left");

    let disk = pool_get_raw(&pool, vmid);
    fs::write(&img, &disk).unwrap();
    let cat = Command::new("ntfscat").arg(&img).arg("hello.bin").output().unwrap();
    assert!(cat.status.success(), "ntfscat after trim: {}", String::from_utf8_lossy(&cat.stderr));
    assert_eq!(cat.stdout, data, "hello.bin content changed by trim");
    assert!(Command::new("ntfsls").arg(&img).output().unwrap().status.success());

    let g = pool.gc().unwrap();
    assert!(g.swept_objects > 0, "GC should sweep objects orphaned by the trim");
    let _ = fs::remove_file(&img);
    let _ = fs::remove_file(&src);
}

#[test]
fn ext4_offline_trim_zeroes_free_blocks() {
    if !have("mke2fs") || !have("debugfs") {
        eprintln!("e2fsprogs missing, skipping");
        return;
    }
    let (_p, pool) = setup("ext4trim");
    let vmid = "ffff0003";
    let _m = mkvm(&pool, vmid, 64);
    let img = tmp_path("ext4.img");
    let dir = tmp_path("ext4-dir");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let data = pattern(512 * 1024, 9);
    fs::write(dir.join("big.bin"), &data).unwrap();
    fs::write(&img, pattern(64 << 20, 23)).unwrap();
    let st = Command::new("mke2fs").args(["-q", "-t", "ext4", "-F", "-b", "4096", "-d"]).arg(&dir).arg(&img).status().unwrap();
    assert!(st.success(), "mke2fs failed");
    // old deleted data in the free blocks (simulates a used-then-deleted disk)
    ext4_fill_free_with_garbage(&img, 4096, 7);
    let img_bytes = fs::read(&img).unwrap();

    pool_put_raw(&pool, vmid, &img_bytes);
    let before = extent_bytes(&pool, vmid);
    assert!(before > 50 << 20, "garbage image should be stored, got {before}");
    let rep = pool.trim_free_space(vmid, 0).unwrap();
    assert!(rep.parts.iter().any(|(off, fs, fb)| *off == 0 && fs == "ext4" && *fb > 30 << 20), "parts: {:?}", rep.parts);
    let after = extent_bytes(&pool, vmid);
    assert!(after < before / 2, "ext4 trim should reclaim: {before} -> {after}");
    assert!(after < 16 << 20, "only metadata+file should remain, got {after}");

    let disk = pool_get_raw(&pool, vmid);
    fs::write(&img, &disk).unwrap();
    let out = Command::new("debugfs").args(["-R", "cat big.bin"]).arg(&img).output().unwrap();
    assert!(out.status.success(), "debugfs cat: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, data, "ext4 file content changed by trim");
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_file(&img);
}

#[test]
fn fat32_offline_trim_zeroes_free_clusters() {
    if !have("mkfs.vfat") || !have("mcopy") {
        eprintln!("dosfstools/mtools missing, skipping");
        return;
    }
    let (_p, pool) = setup("fat32trim");
    let vmid = "ffff0004";
    let _m = mkvm(&pool, vmid, 64);
    let img = tmp_path("fat32.img");
    let src = tmp_path("fat-src.bin");
    fs::write(&img, pattern(64 << 20, 29)).unwrap();
    assert!(Command::new("mkfs.vfat").args(["-F", "32", "-n", "TEST"]).arg(&img).output().unwrap().status.success());
    let data = pattern(128 * 1024, 5);
    fs::write(&src, &data).unwrap();
    let out = Command::new("mcopy").arg("-i").arg(&img).arg(&src).arg("::hello.bin").output().unwrap();
    assert!(out.status.success(), "mcopy: {}", String::from_utf8_lossy(&out.stderr));
    let img_bytes = fs::read(&img).unwrap();

    pool_put_raw(&pool, vmid, &img_bytes);
    let before = extent_bytes(&pool, vmid);
    let rep = pool.trim_free_space(vmid, 0).unwrap();
    assert!(rep.parts.iter().any(|(off, fs, fb)| *off == 0 && fs == "fat32" && *fb > 30 << 20), "parts: {:?}", rep.parts);
    let after = extent_bytes(&pool, vmid);
    assert!(after < before / 2, "fat32 trim should reclaim: {before} -> {after}");

    let disk = pool_get_raw(&pool, vmid);
    fs::write(&img, &disk).unwrap();
    let got = tmp_path("fat-got.bin");
    let out = Command::new("mcopy").arg("-i").arg(&img).arg("::hello.bin").arg(&got).output().unwrap();
    assert!(out.status.success(), "mcopy out: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(fs::read(&got).unwrap(), data, "fat32 file content changed by trim");
    assert!(Command::new("fsck.vfat").arg("-n").arg(&img).output().unwrap().status.success());
    let _ = fs::remove_file(&img);
    let _ = fs::remove_file(&src);
    let _ = fs::remove_file(&got);
}

#[test]
fn exfat_offline_trim_zeroes_free_clusters() {
    if !have("mkfs.exfat") {
        eprintln!("exfatprogs missing, skipping");
        return;
    }
    let (_p, pool) = setup("exfattrim");
    let vmid = "ffff0005";
    let _m = mkvm(&pool, vmid, 32);
    let img = tmp_path("exfat.img");
    fs::write(&img, pattern(32 << 20, 31)).unwrap();
    let out = Command::new("mkfs.exfat").arg(&img).output().unwrap();
    assert!(out.status.success(), "mkfs.exfat: {}", String::from_utf8_lossy(&out.stderr));
    let img_bytes = fs::read(&img).unwrap();

    pool_put_raw(&pool, vmid, &img_bytes);
    let before = extent_bytes(&pool, vmid);
    let rep = pool.trim_free_space(vmid, 0).unwrap();
    assert!(rep.parts.iter().any(|(off, fs, fb)| *off == 0 && fs == "exfat" && *fb > 16 << 20), "parts: {:?}", rep.parts);
    let after = extent_bytes(&pool, vmid);
    assert!(after < before / 2, "exfat trim should reclaim: {before} -> {after}");

    let disk = pool_get_raw(&pool, vmid);
    fs::write(&img, &disk).unwrap();
    if have("fsck.exfat") {
        let c = Command::new("fsck.exfat").arg(&img).output().unwrap();
        assert!(c.status.success(), "fsck.exfat after trim: {}", String::from_utf8_lossy(&c.stdout));
    }
    let _ = fs::remove_file(&img);
}

#[test]
fn trim_inside_mbr_partition() {
    if !have("mke2fs") || !have("debugfs") {
        eprintln!("e2fsprogs missing, skipping");
        return;
    }
    let (_p, pool) = setup("parttrim");
    let vmid = "ffff0006";
    let _m = mkvm(&pool, vmid, 48);
    // 32 MiB ext4 filesystem image with one file
    let fsimg = tmp_path("mbr-ext4.fs");
    let dir = tmp_path("mbr-dir");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let data = pattern(256 * 1024, 3);
    fs::write(dir.join("pf.bin"), &data).unwrap();
    fs::write(&fsimg, pattern(32 << 20, 41)).unwrap();
    assert!(Command::new("mke2fs")
        .args(["-q", "-t", "ext4", "-F", "-b", "4096", "-d"])
        .arg(&dir)
        .arg(&fsimg)
        .status()
        .unwrap()
        .success());
    ext4_fill_free_with_garbage(&fsimg, 4096, 13);
    let fs_bytes = fs::read(&fsimg).unwrap();
    // compose a 48 MiB disk: MBR at 0, partition 1 type 0x83 at LBA 2048 (= 1 MiB)
    let mut disk = vec![0u8; 48 << 20];
    let part_off: usize = 2048 * 512;
    disk[part_off..part_off + fs_bytes.len()].copy_from_slice(&fs_bytes);
    disk[446 + 4] = 0x83;
    disk[446 + 8..446 + 12].copy_from_slice(&(2048u32).to_le_bytes());
    disk[446 + 12..446 + 16].copy_from_slice(&((fs_bytes.len() as u32) / 512).to_le_bytes());
    disk[510] = 0x55;
    disk[511] = 0xAA;

    pool_put_raw(&pool, vmid, &disk);
    let before = extent_bytes(&pool, vmid);
    let rep = pool.trim_free_space(vmid, 0).unwrap();
    assert!(
        rep.parts.iter().any(|(off, fs, fb)| *off == (1 << 20) && fs == "ext4" && *fb > 16 << 20),
        "parts: {:?}",
        rep.parts
    );
    assert!(before > 24 << 20, "garbage fs image should be stored, got {before}");
    let after = extent_bytes(&pool, vmid);
    assert!(after < before / 2, "partition trim should reclaim: {before} -> {after}");
    assert!(after < 12 << 20, "only metadata+file should remain, got {after}");

    let got = pool_get_raw(&pool, vmid);
    fs::write(&fsimg, &got[part_off..part_off + fs_bytes.len()]).unwrap();
    let out = Command::new("debugfs").args(["-R", "cat pf.bin"]).arg(&fsimg).output().unwrap();
    assert!(out.status.success(), "debugfs cat: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.stdout, data, "partitioned ext4 file content changed by trim");
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_file(&fsimg);
}

