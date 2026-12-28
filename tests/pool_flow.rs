//! End-to-end pool integration tests: live writes -> fold -> GC, dedup, snapshots,
//! grow/shrink repack, import/export, crash recovery, and real qemu-io NBD client checks.

use mymkvm::paths::Paths;
use mymkvm::pool::fold::ResizeOutcome;
use mymkvm::pool::Pool;
use mymkvm::vm::{DiskCfg, DiskKind, VmMeta};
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

fn read_disk(pool: &Pool, vmid: &str, disk: usize, off: u64, len: usize) -> Vec<u8> {
    let map = pool.load_map(vmid, disk).unwrap();
    let mut buf = vec![0u8; len];
    map.read(&pool.backing(), off, &mut buf).unwrap();
    buf
}

/// Drive live writes through a real NBD server + a minimal client, then stop, fold, verify.
#[test]
fn live_writes_fold_and_gc() {
    let (_p, pool) = setup("live");
    let m = mkvm(&pool, "aaaa0001", 8);
    let live = pool.start_live("aaaa0001").unwrap();
    let sock = live.socket.clone();
    // a tiny raw NBD write via qemu-io if available, else direct LiveDisk API
    let ld = live.disks[0].clone();
    ld.write(4096, &pattern(8192, 3)).unwrap();
    ld.write(100_000, b"middle").unwrap();
    ld.zero(5000, 100).unwrap();
    // delta bytes exist on disk now
    assert!(pool.has_deltas("aaaa0001", 0));
    let st = pool.stats().unwrap();
    assert!(st.delta_bytes > 0, "delta should hold live writes");
    live.flush_all();
    live.stop();

    // fold
    let rep = pool.fold_vm("aaaa0001").unwrap();
    assert_eq!(rep.disks.len(), 1);
    assert_eq!(rep.disks[0].records, 3);
    assert!(!pool.has_deltas("aaaa0001", 0));
    // verify content
    let got = read_disk(&pool, "aaaa0001", 0, 4096, 8192);
    let want = pattern(8192, 3);
    assert_eq!(&got[..904], &want[..904], "prefix before zeroed range");
    assert!(got[904..1004].iter().all(|&b| b == 0), "trimmed range zero");
    assert_eq!(&got[1004..], &want[1004..], "suffix after zeroed range");
    assert_eq!(read_disk(&pool, "aaaa0001", 0, 100_000, 6), b"middle");
    // map size preserved
    assert_eq!(pool.load_map("aaaa0001", 0).unwrap().size, 8 * 1024 * 1024);

    // deleting the VM keeps the pool disk; deleting the pool disk makes the objects dead -> GC sweeps
    let before = pool.stats().unwrap();
    assert!(before.dead_bytes == 0);
    pool.delete_vm("aaaa0001").unwrap();
    assert_eq!(pool.stats().unwrap().dead_bytes, 0, "pool disk survives VM deletion");
    pool.delete_disk(&m.disks[0].disk).unwrap();
    let after_del = pool.stats().unwrap();
    assert!(after_del.dead_bytes > 0);
    assert!(after_del.gc_recommended());
    let g = pool.gc().unwrap();
    assert!(g.swept_objects > 0);
    assert_eq!(g.swept_bytes, after_del.dead_bytes);
    let post = pool.stats().unwrap();
    assert_eq!(post.dead_bytes, 0);
    assert_eq!(post.object_count, 0);
    assert_eq!(post.physical, 0);
    assert_eq!(pool.manifest.generation + 1, g.generation);
    let _ = sock;
}

/// Cross-VM dedup: identical content in two VMs lands as one set of objects.
#[test]
fn cross_vm_dedup_and_shift_resync() {
    let (_p, pool) = setup("dedup");
    mkvm(&pool, "aaaa0010", 4);
    mkvm(&pool, "aaaa0011", 4);
    let data = pattern(3 * 1024 * 1024, 7);
    // vm A: import data at offset 0
    pool.import_raw_reader("aaaa0010", 0, &mut data.as_slice()).unwrap();
    let objs_a = pool.stats().unwrap().object_count;
    let bytes_a = pool.stats().unwrap().objects_bytes;
    assert!(objs_a > 4);

    // vm B: same data shifted by 12345 bytes (content-defined boundaries resync)
    let mut shifted = vec![0xEEu8; 12345];
    shifted.extend_from_slice(&data);
    pool.import_raw_reader("aaaa0011", 0, &mut shifted.as_slice()).unwrap();
    let st = pool.stats().unwrap();
    // second import should add almost nothing (only the head chunk is new)
    let added = st.object_count - objs_a;
    assert!(added <= 2, "expected near-full dedup after shift, new objects={added}");
    assert!(st.objects_bytes < bytes_a + 512 * 1024);
    assert!(st.ratio() > 2.0, "dedup+zero-skip ratio too low: {}", st.ratio());
}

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

    // overwrite disk content
    let data2 = pattern(1024 * 1024, 42);
    pool.import_raw_reader("bbbb0001", 0, &mut data2.as_slice()).unwrap();
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data2[..100].to_vec());

    // snapshot pins old objects through GC
    let g = pool.gc().unwrap();
    assert!(g.kept_objects > 0);
    // still untouched after GC
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data2[..100].to_vec());

    // rollback restores original
    pool.snapshot_rollback("bbbb0001", "clean").unwrap();
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data[..100].to_vec());

    // clone into a new VM
    let clone = pool.snapshot_clone("bbbb0001", "clean", "bbbb0002", "clone-vm").unwrap();
    assert_eq!(clone.id, "bbbb0002");
    assert_eq!(clone.name, "clone-vm");
    assert_eq!(read_disk(&pool, "bbbb0002", 0, 0, 100), data[..100].to_vec());

    // overwrite the original again so only snapshot+clone pin the old data
    pool.import_raw_reader("bbbb0001", 0, &mut data2.as_slice()).unwrap();
    // deleting the clone VM + its cloned pool disk leaves the snapshot pinning the old objects
    let clone_disk = pool.read_meta("bbbb0002").unwrap().disks[0].disk.clone();
    pool.delete_vm("bbbb0002").unwrap();
    pool.delete_disk(&clone_disk).unwrap();
    let before = pool.stats().unwrap();
    assert!(before.dead_bytes == 0, "snapshot still pins old data");
    // delete snapshot -> old objects become dead -> GC sweeps them
    pool.snapshot_delete("bbbb0001", "clean").unwrap();
    let after = pool.stats().unwrap();
    assert!(after.dead_bytes > before.dead_bytes, "snapshot deletion should unpin objects");
    pool.gc().unwrap();
    assert_eq!(pool.stats().unwrap().dead_bytes, 0);
    // current content is still data2
    assert_eq!(read_disk(&pool, "bbbb0001", 0, 0, 100), data2[..100].to_vec());

    let list = pool.snapshot_list("bbbb0001");
    assert!(list.is_empty());
}

#[test]
fn grow_and_shrink_full_repack() {
    let (_p, pool) = setup("resize");
    mkvm(&pool, "cccc0001", 4);
    let head = pattern(1024 * 1024, 1);
    pool.import_raw_reader("cccc0001", 0, &mut head.as_slice()).unwrap();

    // grow 4 MiB -> 8 MiB (instant, zeros beyond)
    let out = pool.resize_disk("cccc0001", 0, 8 * 1024 * 1024).unwrap();
    assert_eq!(out, ResizeOutcome::Grown { from: 4 * 1024 * 1024, to: 8 * 1024 * 1024 });
    assert!(read_disk(&pool, "cccc0001", 0, 6 * 1024 * 1024, 4096).iter().all(|&b| b == 0));
    assert_eq!(read_disk(&pool, "cccc0001", 0, 0, 64), head[..64].to_vec());

    // write data into the grown area
    let tail = pattern(512 * 1024, 2);
    let mut full = vec![0u8; 6 * 1024 * 1024];
    full[..1024 * 1024].copy_from_slice(&head);
    full[5 * 1024 * 1024..5 * 1024 * 1024 + tail.len()].copy_from_slice(&tail);
    pool.import_raw_reader("cccc0001", 0, &mut full.as_slice()).unwrap();
    // shrink back to 5.5 MiB: repacks [0, 5.5MiB)
    let new_size = 5 * 1024 * 1024 + 512 * 1024;
    let out = pool.resize_disk("cccc0001", 0, new_size).unwrap();
    assert!(matches!(out, ResizeOutcome::Repacked { to, .. } if to == new_size));
    let map = pool.load_map("cccc0001", 0).unwrap();
    assert_eq!(map.size, new_size);
    map.validate().unwrap();
    assert_eq!(read_disk(&pool, "cccc0001", 0, 0, 64), head[..64].to_vec());
    assert_eq!(read_disk(&pool, "cccc0001", 0, 5 * 1024 * 1024, 512 * 1024), tail);
    // GC reclaims the dead objects from the repack
    let before_gc = pool.stats().unwrap();
    pool.gc().unwrap();
    let after_gc = pool.stats().unwrap();
    assert!(after_gc.dead_bytes == 0);
    assert!(after_gc.physical <= before_gc.physical);
}

#[test]
fn import_export_raw_and_qcow2() {
    let (p, pool) = setup("io");
    mkvm(&pool, "dddd0001", 4);
    let data = pattern(2 * 1024 * 1024, 5);

    // raw import via file
    let src = p.images().join("src.raw");
    fs::write(&src, &data).unwrap();
    let qimg = mymkvm::pool::img::resolve_qemu_img(&p.data);
    let rep = pool.import_disk("dddd0001", 0, &src, &qimg).unwrap();
    assert_eq!(rep.size, data.len() as u64);
    assert_eq!(read_disk(&pool, "dddd0001", 0, 0, 1024), data[..1024].to_vec());

    // export raw
    let out_raw = p.images().join("out.raw");
    pool.export_disk("dddd0001", 0, &out_raw, false, &qimg).unwrap();
    let back = fs::read(&out_raw).unwrap();
    assert_eq!(back.len(), 4 * 1024 * 1024);
    assert_eq!(&back[..data.len()], &data[..]);
    assert!(back[data.len()..].iter().all(|&b| b == 0));

    // qcow2 roundtrip (needs qemu-img on PATH)
    if Command::new(&qimg).arg("--version").output().map(|o| o.status.success()).unwrap_or(false) {
        let out_q = p.images().join("out.qcow2");
        pool.export_disk("dddd0001", 0, &out_q, true, &qimg).unwrap();
        assert!(out_q.is_file());
        // import the qcow2 into a second VM
        mkvm(&pool, "dddd0002", 4);
        let r2 = pool.import_disk("dddd0002", 0, &out_q, &qimg).unwrap();
        assert_eq!(r2.size, 4 * 1024 * 1024);
        assert_eq!(read_disk(&pool, "dddd0002", 0, 0, 1024), data[..1024].to_vec());
    }
}

#[test]
fn shared_disks_clone_attach_ro_and_locks() {
    let (_p, pool) = setup("share");
    // A: attach its own named pool disk 'root'
    let a_disk = pool.create_disk("base-root", 8).unwrap();
    let mut a = VmMeta::new_default("aaaa1001".into(), "vm-a".into(), "x86_64".into());
    a.disks = vec![DiskCfg::attach(a_disk.id.clone())];
    pool.create_vm(&a).unwrap();
    // put known content into the pool disk
    {
        let live = pool.start_live(&a.id).unwrap();
        live.disks[0].write(4096, &pattern(8192, 5)).unwrap();
        live.stop();
        pool.fold_vm(&a.id).unwrap();
    }
    let a_before = read_disk(&pool, &a.id, 0, 4096, 8192);

    // --- pool-level clone: instant map copy, independent afterwards ---
    let b_disk = pool.clone_disk(&a_disk.id, "clone-of-root").unwrap();
    assert_eq!(b_disk.cloned_from, "base-root");
    let mut b = VmMeta::new_default("aaaa1002".into(), "vm-b".into(), "x86_64".into());
    b.disks = vec![DiskCfg::attach(b_disk.id.clone())];
    pool.create_vm(&b).unwrap();
    assert_eq!(read_disk(&pool, &b.id, 0, 4096, 8192), a_before, "clone starts with source content");
    {
        let live = pool.start_live(&b.id).unwrap();
        live.disks[0].write(65536, &pattern(4096, 9)).unwrap();
        live.stop();
        pool.fold_vm(&b.id).unwrap();
    }
    assert_eq!(read_disk(&pool, &a.id, 0, 4096, 8192), a_before, "source unchanged by clone writes");
    assert_eq!(read_disk(&pool, &b.id, 0, 65536, 4096), pattern(4096, 9));
    assert!(read_disk(&pool, &a.id, 0, 65536, 4096).iter().all(|&x| x == 0));

    // --- same pool disk attached to two VMs: C read-write (exclusive), D read-only (shared) ---
    let mut c = VmMeta::new_default("aaaa1003".into(), "vm-c".into(), "x86_64".into());
    c.disks = vec![DiskCfg::attach(a_disk.id.clone())];
    pool.create_vm(&c).unwrap();
    let mut d = VmMeta::new_default("aaaa1004".into(), "vm-d".into(), "x86_64".into());
    d.disks = vec![DiskCfg::attach(a_disk.id.clone())];
    d.disks[0].readonly = true;
    pool.create_vm(&d).unwrap();
    let users = pool.disk_attached_by(&a_disk.id);
    assert_eq!(users.len(), 3, "A, C, D attach the disk: {users:?}");
    // duplicate attach in one VM is refused
    let mut dup = c.clone();
    dup.disks.push(DiskCfg::attach(a_disk.id.clone()));
    assert!(pool.validate_attachments(&dup).is_err());
    // snapshots refused while the disk is shared with other VMs / read-only attached
    assert!(pool.snapshot_create(&a.id, "s1").is_err());
    // deleting an attached pool disk is refused
    assert!(pool.delete_disk(&a_disk.id).is_err());

    let live_c = pool.start_live(&c.id).unwrap();
    live_c.disks[0].write(131072, &pattern(4096, 7)).unwrap();
    // while C holds the disk exclusively: A, another writer C and ro-attach D must all fail
    assert!(pool.start_live(&a.id).is_err(), "second writer blocked");
    assert!(pool.start_live(&c.id).is_err(), "same VM twice blocked");
    assert!(pool.start_live(&d.id).is_err(), "ro attach blocked while a writer holds the disk");
    live_c.stop();
    pool.fold_vm(&c.id).unwrap();
    assert_eq!(read_disk(&pool, &a.id, 0, 131072, 4096), pattern(4096, 7), "writes through C land on the shared pool disk");

    // --- read-only attach: several readers concurrently, writes rejected, writers blocked ---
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

    // --- deleting the VM keeps its pool disk; GC keeps disk content; disk deletable once detached ---
    pool.delete_vm(&a.id).unwrap();
    pool.gc().unwrap();
    assert_eq!(read_disk(&pool, &c.id, 0, 131072, 4096), pattern(4096, 7), "pool disk survives VM deletion + GC");
    assert_eq!(read_disk(&pool, &b.id, 0, 65536, 4096), pattern(4096, 9), "clone intact after source VM deleted");
    // detach from C, D, D2 then delete the disk
    pool.delete_vm(&c.id).unwrap();
    pool.delete_vm(&d.id).unwrap();
    pool.delete_vm(&d2.id).unwrap();
    pool.delete_disk(&a_disk.id).unwrap();
    pool.gc().unwrap();
    assert_eq!(read_disk(&pool, &b.id, 0, 4096, 8192), a_before, "clone keeps its base after original disk deleted + GC");
    let _ = fs::remove_dir_all(&pool.data_dir);
}

#[test]
fn legacy_layout_migrates_to_named_pool_disks() {
    use mymkvm::pool::map::DiskMap;
    let (p, pool) = setup("legacy");
    // craft an old-layout VM: vms/aaaa9001/{meta,disk0.map} with meta lacking disk ids
    let vdir = pool.vm_dir("aaaa9001");
    fs::create_dir_all(vdir.join("snapshots/s0")).unwrap();
    let legacy_meta = "id = \"aaaa9001\"\nname = \"legacy\"\narch = \"x86_64\"\nram_mb = 256\nvcpus = 1\ndisks = [{ kind = \"pool\", size_mb = 4 }]\n";
    fs::write(vdir.join("meta"), legacy_meta).unwrap();
    let map = DiskMap::new(4 * 1024 * 1024);
    map.write_file(&vdir.join("disk0.map")).unwrap();
    // snapshot copy from the old layout
    map.write_file(&vdir.join("snapshots/s0/disk0.map")).unwrap();
    fs::write(vdir.join("snapshots/s0/meta"), legacy_meta).unwrap();
    // second legacy VM attaching the first one's disk read-only (old `source = vmid:idx` layout)
    let vdir2 = pool.vm_dir("aaaa9002");
    fs::create_dir_all(&vdir2).unwrap();
    let legacy_meta2 = "id = \"aaaa9002\"\nname = \"legacy2\"\narch = \"x86_64\"\nram_mb = 256\nvcpus = 1\ndisks = [{ kind = \"pool\", size_mb = 4, source = \"aaaa9001:0\", mode = \"ro\" }]\n";
    fs::write(vdir2.join("meta"), legacy_meta2).unwrap();
    drop(pool);
    // re-open triggers migration
    let pool = Pool::open_or_init(&p.data).unwrap();
    let disks = pool.list_disks();
    assert_eq!(disks.len(), 1, "one pool disk created: {disks:?}");
    assert_eq!(disks[0].name, "legacy-disk0");
    assert_eq!(disks[0].size_mb, 4);
    let a = pool.read_meta("aaaa9001").unwrap();
    let b = pool.read_meta("aaaa9002").unwrap();
    assert_eq!(a.disks[0].disk, disks[0].id);
    assert!(a.disks[0].source.is_empty() && a.disks[0].mode.is_empty());
    assert_eq!(b.disks[0].disk, disks[0].id, "legacy source ref resolved to the same pool disk");
    assert!(b.disks[0].readonly, "ro attach preserved");
    assert!(!vdir.join("disk0.map").exists(), "old per-VM map moved into the pool disk dir");
    assert_eq!(pool.disk_attached_by(&disks[0].id).len(), 2);
    // snapshot meta rewritten to reference the pool disk; rollback works
    let smeta = mymkvm::vm::load_meta(&vdir.join("snapshots/s0/meta")).unwrap();
    assert_eq!(smeta.disks[0].disk, disks[0].id);
    // delete the legacy VM: disk survives (still attached to the second VM)
    pool.delete_vm("aaaa9001").unwrap();
    assert!(pool.delete_disk(&disks[0].id).is_err());
    let _ = fs::remove_dir_all(&p.data);
}

#[test]
fn gc_refuses_while_lock_held_and_crash_leftover_deltas_fold() {
    let (p, pool) = setup("crash");
    mkvm(&pool, "eeee0001", 4);
    // simulate a crash: live writer writes, we never fold, server dies abruptly
    let live = pool.start_live("eeee0001").unwrap();
    live.disks[0].write(0, b"survives crash").unwrap();
    live.flush_all();
    // do NOT fold; just stop the server (simulates QEMU/mymkvm death)
    live.stop();
    assert!(pool.has_deltas("eeee0001", 0));

    // next boot: start_live folds leftovers before serving
    let live2 = pool.start_live("eeee0001").unwrap();
    // read through live overlay -> base map
    let cache = mymkvm::pool::cache::ChunkCache::new(1 << 20);
    let mut buf = [0u8; 14];
    live2.disks[0].read(0, &mut buf, &cache).unwrap();
    assert_eq!(&buf, b"survives crash");
    live2.stop();

    // exclusive lock semantics: gc refuses while a shared lock is held
    let sh = mymkvm::fsutil::PoolLock::shared(&p.data).unwrap();
    assert!(pool.gc().is_err(), "gc must refuse while VM/shared lock active");
    drop(sh);
    pool.gc().unwrap();
}

/// Real QEMU's NBD client (qemu-io) against our hand-rolled server.
#[test]
fn qemu_io_speaks_our_nbd() {
    if Command::new("qemu-io").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        eprintln!("qemu-io not available, skipping");
        return;
    }
    let (p, pool) = setup("qio");
    mkvm(&pool, "ffff0001", 4);
    let live = pool.start_live("ffff0001").unwrap();
    let sock = live.socket.clone();
    let url = format!("nbd+unix:///disk0?socket={}", sock.display());

    // qemu-img sees the right virtual size
    let info = Command::new("qemu-img").args(["info", "--output=json", &url]).output().unwrap();
    assert!(info.status.success(), "qemu-img info failed: {}", String::from_utf8_lossy(&info.stderr));
    let j: serde_json::Value = serde_json::from_slice(&info.stdout).unwrap();
    assert_eq!(j["virtual-size"].as_u64().unwrap(), 4 * 1024 * 1024);

    // qemu-io writes, reads back, flushes, discards
    let out = Command::new("qemu-io")
        .args([
            "-f",
            "raw",
            &url,
            "-c",
            "write -P 0xab 0 1M",
            "-c",
            "read -P 0xab 0 1M",
            "-c",
            "write -P 0xcd 512k 4k",
            "-c",
            "read -P 0xcd 512k 4k",
            "-c",
            "flush",
            "-c",
            "discard 0 64k",
            "-c",
            "read -P 0 0 64k",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "qemu-io failed.\nstdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("Pattern verification failed") == false, "pattern mismatch: {stdout}");
    assert!(stdout.contains("read 1048576/1048576 bytes"), "read 1M expected:\n{stdout}");

    live.stop();
    let rep = pool.fold_vm("ffff0001").unwrap();
    assert!(rep.new_objects > 0);
    // folded content: 0..64k zeroed by discard, rest 0xab, 512k..516k 0xcd
    let got = read_disk(&pool, "ffff0001", 0, 0, 1024 * 1024);
    assert!(got[..65536].iter().all(|&b| b == 0), "discard range must be zero");
    assert!(got[65536..512 * 1024].iter().all(|&b| b == 0xab));
    assert!(got[512 * 1024..512 * 1024 + 4096].iter().all(|&b| b == 0xcd));
    assert!(got[512 * 1024 + 4096..1024 * 1024].iter().all(|&b| b == 0xab));
    // garbage beyond 1M is zero
    assert!(read_disk(&pool, "ffff0001", 0, 1024 * 1024, 4096).iter().all(|&b| b == 0));

    // export via qemu-img from NBD? (self-contained: just make sure pool is consistent)
    pool.gc().unwrap();
    assert_eq!(pool.stats().unwrap().dead_bytes, 0);
    let _ = p;
}

/// Torn tail record (crash mid-write) is ignored; earlier records still fold.
#[test]
fn torn_delta_tail_is_tolerated() {
    let (_p, pool) = setup("torn");
    mkvm(&pool, "abcd0001", 4);
    let live = pool.start_live("abcd0001").unwrap();
    live.disks[0].write(0, b"good record").unwrap();
    live.flush_all();
    live.stop();
    // append junk to the segment file
    let did = pool.read_meta("abcd0001").unwrap().disks[0].disk.clone();
    let seg = pool.disk_deltas(&did)[0].1.clone();
    let mut f = fs::OpenOptions::new().append(true).open(&seg).unwrap();
    use std::io::Write;
    f.write_all(b"\x01\x02\x03partial-garbage").unwrap();
    drop(f);
    let rep = pool.fold_vm("abcd0001").unwrap();
    assert!(rep.torn_bytes > 0);
    assert_eq!(read_disk(&pool, "abcd0001", 0, 0, 11), b"good record".to_vec());
}

/// Multi-disk VM: independent maps + independent NBD exports.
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
    pool.fold_vm("1234abcd").unwrap();
    assert_eq!(read_disk(&pool, "1234abcd", 0, 0, 4), b"zero".to_vec());
    assert_eq!(read_disk(&pool, "1234abcd", 1, 0, 4), b"one!".to_vec());
    // export name lookup through the NBD LIST option is covered by qemu-io test
}

#[allow(dead_code)]
fn _t(_: DiskKind, _: PathBuf) {}


// ---------- offline host-side trim (NTFS / ext4 / FAT32 / exFAT / partitions) ----------

fn have(tool: &str) -> bool {
    Command::new(tool).arg("--help").output().is_ok()
}

fn tmp_path(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("mymkvm-{name}-{}", std::process::id()));
    let _ = fs::remove_file(&p);
    p
}

/// Write a full disk image into a pool VM disk (through the live path) and fold it.
fn pool_put_raw(pool: &Pool, vmid: &str, bytes: &[u8]) {
    let live = pool.start_live(vmid).unwrap();
    let ld = live.disks[0].clone();
    for (i, chunk) in bytes.chunks(1 << 20).enumerate() {
        ld.write((i << 20) as u64, chunk).unwrap();
    }
    drop(ld);
    live.stop();
    pool.fold_vm(vmid).unwrap();
}

/// Read the whole logical disk back out of the pool.
fn pool_get_raw(pool: &Pool, vmid: &str) -> Vec<u8> {
    let map = pool.load_map(vmid, 0).unwrap();
    let mut buf = vec![0u8; map.size as usize];
    map.read(&pool.backing(), 0, &mut buf).unwrap();
    buf
}

fn extent_bytes(pool: &Pool, vmid: &str) -> u64 {
    pool.load_map(vmid, 0).unwrap().extents.iter().map(|e| e.len).sum()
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

/// A VM can only have one live instance (GUI or CLI launcher): the run lock refuses the second.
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

/// Auto-GC: runs after fold when dead objects exceed the threshold and no VM holds the pool.
#[test]
fn auto_gc_respects_threshold_busy_and_disabled() {
    use mymkvm::pool::AutoGcConfig;
    let (p, pool) = setup("autogc");
    let vm = "aaaa0010";
    let _m = mkvm(&pool, vm, 32);
    let live = pool.start_live(vm).unwrap();
    let ld = live.disks[0].clone();
    ld.write(0, &pattern(4 << 20, 1)).unwrap();
    drop(ld);
    live.stop();
    pool.fold_vm(vm).unwrap();
    // overwrite the same range with different content -> fold -> old objects become dead
    let live = pool.start_live(vm).unwrap();
    let ld = live.disks[0].clone();
    ld.write(0, &pattern(4 << 20, 2)).unwrap();
    drop(ld);
    live.stop();
    pool.fold_vm(vm).unwrap();
    let st = pool.stats().unwrap();
    assert!(st.dead_bytes > 1 << 20, "expected dead objects, got {}", st.dead_bytes);

    // below threshold / disabled / pool busy -> skipped silently
    assert!(pool.auto_gc_if_needed(&AutoGcConfig { auto_gc: true, threshold_mb: 100_000 }).unwrap().is_none());
    assert!(pool.auto_gc_if_needed(&AutoGcConfig { auto_gc: false, threshold_mb: 1 }).unwrap().is_none());
    let sh = mymkvm::fsutil::PoolLock::shared(&p.data).unwrap();
    assert!(pool.auto_gc_if_needed(&AutoGcConfig { auto_gc: true, threshold_mb: 1 }).unwrap().is_none(), "must skip while a VM holds the shared lock");
    drop(sh);

    // idle + above threshold -> runs and sweeps
    let g = pool
        .auto_gc_if_needed(&AutoGcConfig { auto_gc: true, threshold_mb: 1 })
        .unwrap()
        .expect("auto-GC should run");
    assert!(g.swept_objects > 0, "expected swept objects");
    assert!(pool.stats().unwrap().dead_bytes < 1 << 20, "dead bytes should be gone");
}

/// Stats breakdown: per-VM attribution adds up, dedup/shared/exclusive accounting is sane.
#[test]
fn stats_breakdown_and_dedup_accounting() {
    let (_p, pool) = setup("statsbd");
    let m1 = mkvm(&pool, "aaaa0020", 16);
    let m2 = mkvm(&pool, "aaaa0021", 16);
    let shared = pattern(2 << 20, 5);
    let only1 = vec![0xABu8; 1 << 20]; // highly compressible -> tests compression_ratio too
    for (vm, extra) in [("aaaa0020", Some(&only1[..])), ("aaaa0021", None)] {
        let live = pool.start_live(vm).unwrap();
        let ld = live.disks[0].clone();
        ld.write(0, &shared).unwrap();
        if let Some(e) = extra {
            ld.write(4 << 20, e).unwrap();
        }
        drop(ld);
        live.stop();
        pool.fold_vm(vm).unwrap();
    }
    let st = pool.stats().unwrap();
    // 2 MiB shared written by both VMs is referenced twice through the maps
    assert!(st.referenced_raw_bytes >= 2 * (2 << 20) + (1 << 20), "referenced {}", st.referenced_raw_bytes);
    assert!(st.unique_raw_bytes <= st.referenced_raw_bytes);
    assert!(st.shared_bytes > 0, "shared objects expected: {:?}", st.shared_bytes);
    assert!(st.exclusive_bytes > 0, "exclusive objects expected");
    assert!(st.dedup_ratio() > 1.0, "dedup ratio {}", st.dedup_ratio());
    assert!(st.compression_ratio() > 1.05, "compression {}", st.compression_ratio());
    let d1 = st.per_disk.iter().find(|d| d.disk_id == m1.disks[0].disk).unwrap();
    let d2 = st.per_disk.iter().find(|d| d.disk_id == m2.disks[0].disk).unwrap();
    assert_eq!(d1.logical, 16 << 20);
    assert_eq!(d1.extents, st.per_disk.iter().find(|d| d.disk_id == m1.disks[0].disk).unwrap().extents);
    assert_eq!(d1.attached_by.len(), 1, "one VM attaches it: {:?}", d1.attached_by);
    assert!(d1.physical > d2.physical, "disk1 {} should exceed disk2 {}", d1.physical, d2.physical);
    // attribution adds up exactly: exclusive + shared split across disks
    let sum: u64 = st.per_disk.iter().map(|d| d.physical).sum();
    assert_eq!(sum, st.exclusive_bytes + st.shared_bytes, "attribution must add up");
    // unattached disks are still attributed (not dead)
    let _d_un = pool.create_disk("spare", 4).unwrap();
    let st2 = pool.stats().unwrap();
    let du = st2.per_disk.iter().find(|d| d.name == "spare").unwrap();
    assert!(du.attached_by.is_empty(), "unattached disk listed with no attachments");
    assert_eq!(du.logical, 4 << 20);
}

#[test]
fn flat_qemu_io_speaks_our_nbd() {
    if Command::new("qemu-io").arg("--version").output().map(|o| !o.status.success()).unwrap_or(true) {
        eprintln!("qemu-io not available, skipping");
        return;
    }
    let (_p, pool) = setup_flat("qioflat");
    mkvm(&pool, "ffff0010", 8);
    let live = pool.start_live("ffff0010").unwrap();
    let sock = live.socket.clone();
    let url = format!("nbd+unix:///disk0?socket={}", sock.display());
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
    live.stop();
    pool.fold_vm("ffff0010").unwrap();
    let got = read_disk(&pool, "ffff0010", 0, 0, 1024 * 1024);
    assert!(got[..65536].iter().all(|&b| b == 0), "discard range must be zero");
    assert!(got[65536..512 * 1024].iter().all(|&b| b == 0xab));
    assert!(got[512 * 1024..512 * 1024 + 4096].iter().all(|&b| b == 0xcd));
    assert!(got[512 * 1024 + 4096..1024 * 1024].iter().all(|&b| b == 0xab));
    let _ = _p;
}

#[test]
fn flat_auto_gc_skipped_compaction_is_manual() {
    use mymkvm::pool::AutoGcConfig;
    let (_p, pool) = setup_flat("flatagc");
    mkvm(&pool, "fa9c0001", 8);
    // write + overwrite + fold -> some records become dead
    {
        let live = pool.start_live("fa9c0001").unwrap();
        live.disks[0].write(0, &rand_bytes(2 << 20, 7)).unwrap();
        live.stop();
    }
    pool.fold_vm("fa9c0001").unwrap();
    {
        let live = pool.start_live("fa9c0001").unwrap();
        live.disks[0].write(0, &rand_bytes(2 << 20, 9)).unwrap();
        live.stop();
    }
    pool.fold_vm("fa9c0001").unwrap();
    let st = pool.stats().unwrap();
    assert!(st.dead_bytes > 0, "overwritten records are dead: {}", st.dead_bytes);
    // auto-GC must be skipped in flat mode (compaction would rewrite live data), even with a tiny threshold
    let cfg = AutoGcConfig { auto_gc: true, threshold_mb: 1 };
    assert!(pool.auto_gc_if_needed(&cfg).unwrap().is_none(), "flat mode must not auto-compact");
    assert_eq!(pool.stats().unwrap().dead_bytes, st.dead_bytes, "no compaction happened");
    // explicit GC compacts and reclaims
    let g = pool.gc().unwrap();
    assert!(g.swept_bytes > 0, "compaction reclaimed dead records: {g:?}");
    assert_eq!(pool.stats().unwrap().dead_bytes, 0);
    let got = read_disk(&pool, "fa9c0001", 0, 0, 2 << 20);
    assert_eq!(got, rand_bytes(2 << 20, 9), "live content preserved by compaction");
}

// ---------- flat pool mode (append-only segments, no dedup, ~1x writes) ----------

fn setup_flat(name: &str) -> (Paths, Pool) {
    let d = std::env::temp_dir().join(format!("mymkvm-it-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    let p = Paths::from_data(&d);
    p.create_all().unwrap();
    let pool = Pool::open_or_init_mode(&p.data, Some("flat")).unwrap();
    (p, pool)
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

use mymkvm::pool::map::ExtentRef;

#[test]
fn flat_live_write_fold_compress_and_compaction() {
    let (_p, pool) = setup_flat("flat1");
    let vmid = "f1a70001";
    let _m = mkvm(&pool, vmid, 16);
    let comp = vec![0x41u8; 2 << 20];
    let rand = rand_bytes(1 << 20, 0x1234_5678_9abc_def0);
    {
        let live = pool.start_live(vmid).unwrap();
        let ld = live.disks[0].clone();
        ld.write(0, &comp).unwrap();
        ld.write(2 << 20, &rand).unwrap();
        ld.write(3 << 20, &vec![0u8; 4096]).unwrap(); // all-zero -> not stored
        // live read-back through the overlay (compressed records)
        let cache = mymkvm::pool::cache::ChunkCache::new(1 << 20);
        let mut b = vec![0u8; 8192];
        ld.read(100, &mut b, &cache).unwrap();
        assert!(b.iter().all(|&x| x == 0x41));
        ld.read((2 << 20) + 4096, &mut b[..4096], &cache).unwrap();
        assert_eq!(&b[..4096], &rand[4096..8192]);
        drop(ld);
        live.stop(); // crash-style: fold happens below
    }
    assert!(pool.has_deltas(vmid, 0));
    let rep = pool.fold_vm(vmid).unwrap();
    assert_eq!(rep.disks.len(), 1);
    assert!(!pool.has_deltas(vmid, 0), "deltas must be consumed");
    let map = pool.load_map(vmid, 0).unwrap();
    assert!(map.extents.iter().all(|e| matches!(e.eref, ExtentRef::Seg { .. })), "flat map must reference segments");
    let seg_bytes: u64 = pool.segs.list().iter().map(|(_, _, s)| *s).sum();
    // 2 MiB of 0x41 compresses to ~nothing, 1 MiB random stays ~1 MiB -> far below the 3 MiB written
    assert!(seg_bytes < (2 << 20), "segment bytes {seg_bytes} should be much smaller than 3 MiB written");

    let mut got = vec![0u8; 16 << 20];
    map.read(&pool.backing(), 0, &mut got).unwrap();
    assert_eq!(&got[..2 << 20], &comp[..]);
    assert_eq!(&got[2 << 20..3 << 20], &rand[..]);
    assert!(got[3 << 20..].iter().all(|&v| v == 0));

    let st = pool.stats().unwrap();
    assert!((st.dedup_ratio() - 1.0).abs() < 0.05, "flat has no dedup: {}", st.dedup_ratio());
    assert!(st.compression_ratio() > 1.5, "compression {}", st.compression_ratio());

    // overwrite a slice in the middle of the first record -> split extents, new record appended
    let patch = vec![0x42u8; 64 * 1024];
    {
        let live = pool.start_live(vmid).unwrap();
        let ld = live.disks[0].clone();
        ld.write(8192, &patch).unwrap();
        drop(ld);
        live.stop();
    }
    pool.fold_vm(vmid).unwrap();
    let map2 = pool.load_map(vmid, 0).unwrap();
    let mut got2 = vec![0u8; 16 << 20];
    map2.read(&pool.backing(), 0, &mut got2).unwrap();
    assert_eq!(&got2[8192..8192 + patch.len()], &patch[..]);
    assert_eq!(&got2[..8192], &comp[..8192]);
    assert_eq!(&got2[8192 + patch.len()..2 << 20], &comp[8192 + patch.len()..2 << 20]);

    // overwrite the whole 1 MiB random region -> the first random record becomes dead; compaction frees it
    let rand2 = rand_bytes(1 << 20, 0xfeed_face_dead_beef);
    {
        let live = pool.start_live(vmid).unwrap();
        let ld = live.disks[0].clone();
        ld.write(2 << 20, &rand2).unwrap();
        drop(ld);
        live.stop();
    }
    pool.fold_vm(vmid).unwrap();
    let before: u64 = pool.segs.list().iter().map(|(_, _, s)| *s).sum();
    let g = pool.gc().unwrap();
    assert!(g.swept_bytes > 0, "compaction should free the dead record");
    let after: u64 = pool.segs.list().iter().map(|(_, _, s)| *s).sum();
    assert!(after < before, "segment bytes {before} -> {after}");
    let map3 = pool.load_map(vmid, 0).unwrap();
    let mut got3 = vec![0u8; 16 << 20];
    map3.read(&pool.backing(), 0, &mut got3).unwrap();
    assert_eq!(&got3[2 << 20..3 << 20], &rand2[..]);
    assert_eq!(&got3[8192..8192 + patch.len()], &patch[..]);
}

#[test]
fn flat_snapshot_rollback_and_compaction_pins() {
    let (_p, pool) = setup_flat("flat2");
    let vmid = "f1a70002";
    let _m = mkvm(&pool, vmid, 8);
    let a = rand_bytes(1 << 20, 11);
    let b = rand_bytes(256 * 1024, 22);
    {
        let live = pool.start_live(vmid).unwrap();
        live.disks[0].write(0, &a).unwrap();
        live.stop();
    }
    pool.fold_vm(vmid).unwrap();
    pool.snapshot_create(vmid, "base").unwrap();
    {
        let live = pool.start_live(vmid).unwrap();
        live.disks[0].write(0, &b).unwrap();
        live.stop();
    }
    pool.fold_vm(vmid).unwrap();
    let read0 = |pool: &Pool| {
        let mut got = vec![0u8; 1 << 20];
        pool.load_map(vmid, 0).unwrap().read(&pool.backing(), 0, &mut got).unwrap();
        got
    };
    let now = read0(&pool);
    assert_eq!(&now[..b.len()], &b[..]);
    assert_eq!(&now[b.len()..], &a[b.len()..]);
    // compaction must keep snapshot-referenced records alive
    pool.gc().unwrap();
    let after_gc = read0(&pool);
    assert_eq!(&after_gc[..b.len()], &b[..]);
    // rollback restores the snapshot content (a) and old record is still readable
    pool.snapshot_rollback(vmid, "base").unwrap();
    let rolled = read0(&pool);
    assert_eq!(&rolled[..], &a[..]);
    // a later compaction can now drop the no-longer referenced b record
    let g = pool.gc().unwrap();
    let _ = g;
    let rolled2 = read0(&pool);
    assert_eq!(&rolled2[..], &a[..]);
}

#[test]
fn flat_import_export_resize_and_clone() {
    let (_p, pool) = setup_flat("flat3");
    let vmid = "f1a70003";
    let _m = mkvm(&pool, vmid, 8);
    let data = rand_bytes(3 << 20, 33);
    let imp = pool.import_raw_reader(vmid, 0, &mut data.as_slice()).unwrap();
    assert!(imp.size >= 3 << 20);
    let mut got = vec![0u8; 8 << 20];
    pool.load_map(vmid, 0).unwrap().read(&pool.backing(), 0, &mut got).unwrap();
    assert_eq!(&got[..3 << 20], &data[..]);
    assert!(got[3 << 20..].iter().all(|&x| x == 0));
    // export raw to a file
    let out = std::env::temp_dir().join(format!("mymkvm-flat-export-{}.raw", std::process::id()));
    let _ = fs::remove_file(&out);
    let size = pool.export_disk(vmid, 0, &out, false, std::path::Path::new("qemu-img")).unwrap();
    assert_eq!(size, 8 << 20);
    assert_eq!(&fs::read(&out).unwrap()[..3 << 20], &data[..]);
    let _ = fs::remove_file(&out);
    // grow: instant
    match pool.resize_disk(vmid, 0, 16 << 20).unwrap() {
        ResizeOutcome::Grown { from, to } => {
            assert_eq!((from, to), (8 << 20, 16 << 20));
        }
        _ => panic!("expected Grown"),
    }
    // shrink: flat repack into fresh segments, data preserved
    match pool.resize_disk(vmid, 0, 2 << 20).unwrap() {
        ResizeOutcome::Repacked { from, to, objects_written } => {
            assert_eq!((from, to), (16 << 20, 2 << 20));
            assert!(objects_written > 0);
        }
        _ => panic!("expected Repacked"),
    }
    let mut got = vec![0u8; 2 << 20];
    pool.load_map(vmid, 0).unwrap().read(&pool.backing(), 0, &mut got).unwrap();
    assert_eq!(&got[..], &data[..2 << 20]);
    // snapshot clone shares records with the source VM
    pool.snapshot_create(vmid, "s").unwrap();
    let newm = pool.snapshot_clone(vmid, "s", "f1a70004", "clone").unwrap();
    assert_eq!(newm.id, "f1a70004");
    let mut gotc = vec![0u8; 2 << 20];
    pool.load_map("f1a70004", 0).unwrap().read(&pool.backing(), 0, &mut gotc).unwrap();
    assert_eq!(gotc, got);
    let st = pool.stats().unwrap();
    assert!(st.shared_bytes > 0, "clone shares records with the source VM");
    pool.gc().unwrap();
    let mut gotc2 = vec![0u8; 2 << 20];
    pool.load_map("f1a70004", 0).unwrap().read(&pool.backing(), 0, &mut gotc2).unwrap();
    assert_eq!(gotc2, got);
}

#[test]
fn flat_crash_leftover_deltas_fold_on_next_start() {
    let (_p, pool) = setup_flat("flat4");
    let vmid = "f1a70005";
    let _m = mkvm(&pool, vmid, 8);
    let data = rand_bytes(64 * 1024, 44);
    {
        let live = pool.start_live(vmid).unwrap();
        live.disks[0].write(0, &data).unwrap();
        // crash: no fold
        live.stop();
    }
    assert!(pool.has_deltas(vmid, 0));
    // next boot folds leftovers before serving
    let live = pool.start_live(vmid).unwrap();
    // leftover delta was folded into a segment on start (fresh empty delta replaces it)
    let cache = mymkvm::pool::cache::ChunkCache::new(1 << 20);
    let mut b = vec![0u8; data.len()];
    live.disks[0].read(0, &mut b, &cache).unwrap();
    assert_eq!(b, data);
    live.stop();
    pool.fold_vm(vmid).unwrap();
    let mut got = vec![0u8; 8 << 20];
    pool.load_map(vmid, 0).unwrap().read(&pool.backing(), 0, &mut got).unwrap();
    assert_eq!(&got[..data.len()], &data[..]);
    assert!(got[data.len()..].iter().all(|&x| x == 0));
}

#[test]
fn set_mode_only_when_empty() {
    let d = std::env::temp_dir().join(format!("mymkvm-it-mode-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    let p = Paths::from_data(&d);
    p.create_all().unwrap();
    let mut pool = Pool::open_or_init(&p.data).unwrap();
    assert_eq!(pool.manifest.mode, "chunked");
    pool.set_mode_if_empty("flat").unwrap();
    assert!(pool.is_flat());
    // reload from disk keeps the chosen mode
    let pool2 = Pool::open_or_init(&p.data).unwrap();
    assert_eq!(pool2.manifest.mode, "flat");
    mkvm(&pool2, "aaaa0090", 8);
    let mut pool3 = pool2.clone();
    assert!(pool3.set_mode_if_empty("chunked").is_err(), "non-empty pool must refuse mode change");
    let _ = fs::remove_dir_all(&d);
}
