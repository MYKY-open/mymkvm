# mymkvm

Rootless QEMU VM manager for Linux (Wayland) with a compressed, deduplicated block pool.

One single binary (`mymkvm`, egui GUI) that fetches and compiles QEMU from source, manages
VM disks in a write-back, content-addressed compressed block pool, and runs VMs in their own SDL windows.
No root, no libvirt, no daemons — everything lives in one data directory next to the binary.

## Features

**Pool & disks**
- Pool tab charts: per-disk pool usage bars (attributed compressed bytes, hover for logical/unique/referenced/blocks), object-store composition (exclusive / shared / dead), dedup and compression ratios
- **Write-back compressed block pool** (one mode, 64 KiB plaintext blocks): guest writes are absorbed in a bounded in-RAM dirty buffer (256 MiB/disk); commits zstd-compress each touched block into a content-addressed object (BLAKE3 of the plaintext block -> identical blocks across disks, clones and snapshots are stored once) and atomically rewrite the block map. No delta logs, no fold pass, no re-chunking: data hits the disk once, compressed, as many bytes as actually touched.
- **Snapshots** (create / rollback / clone / delete), resize (grow = extend map, shrink = drop blocks; no data rewrite), raw/qcow2 **import/export**
- **GC** is mark & sweep of objects no map references — it never rewrites data: dead objects are simply deleted. Manual button/CLI, **auto-GC** after a VM stops & commits (default: when dead objects > 50 MiB, configurable in the Pool tab; skipped automatically while another VM runs)
- **Offline free-space trim** (host-side TRIM): works on stopped VMs without guest cooperation — reads the guest filesystem's own allocation bitmap (NTFS, ext2/3/4, FAT12/16/32, exFAT; whole-disk or inside MBR incl. logical / GPT partitions) and clears those blocks in the map; run GC to reclaim
- Our own pipelined **NBD server** over a unix socket exposes pool disks to QEMU

**VM management**
- Per-VM: machine dropdown (from `qemu-system-<arch> -machine help`), CPU model, RAM, vCPUs with **pin to physical cores** (sched_setaffinity on the vCPU threads), **firmware dropdown** (`auto` / `seabios` BIOS / `ovmf` UEFI / custom blob, per-VM UEFI vars), **GPU dropdown** (std VGA, virtio-gpu, virtio-gpu-gl virgl 3D, VMware SVGA, ramfb, none), **input dropdown** (auto: PS/2 on x86 / USB keyboard+tablet elsewhere; PS/2; USB), **serial console dropdown** (off / log to file / QEMU vc window), **display mode** (SDL window, SDL + OpenGL, headless), **window scaling** (fit / pixel-perfect 1:1 / integer 2x-3x — patched into QEMU's SDL 2D renderer, OpenGL console viewport and OpenGL scanout blit; `mymkvm build-qemu --rebuild` re-applies the patches to the pinned source), disks (pool or plain image), ISO + boot order
- **Emulated (TCG) guests**: MTTCG + `-cpu max`, user-adjustable **translation-block cache** (`tcg_tb_size_mb`, default 1024 = 1 GiB, 0 = QEMU auto), vCPU threads pinned to physical cores, virtio-blk data path on an **iothread**
- **Disk bus**: `sata` (AHCI/IDE, default on x86 — works out-of-the-box in every guest) or `virtio` (fast, needs guest drivers; default on non-x86)
- **NIC model**: `e1000e` (default — inbox drivers everywhere), `e1000`, `rtl8139`, `virtio-net` (needs guest drivers)
- **Disk flush mode** dropdown: `safe` (commit + fsync on every guest flush, default) · `lazy` (commit only at stop / buffer full — fastest on USB, power-loss risk shown inline) · `debounce` (commit at most every 5 s)
- slirp networking with hostfwd rules and a stable per-VM MAC
- **USB passthrough** (`usb-host` on a USB3 controller) with a live host-device picker and one-click **udev rule** install (`uaccess`, via pkexec)
- Optional SDL audio, serial log file, virtio-serial guest-agent channel (off by default), raw extra QEMU args
- **Desktop shortcut generator**: writes `mymkvm-<id>.desktop` (runs `mymkvm --data-dir … start <id>`) to the applications menu and your desktop; one live instance per VM is enforced by a per-VM run lock
- QEMU child gets `PR_SET_PDEATHSIG` — no orphan VMs

**QEMU build from source**
- Fetches the pinned release/git-main tarball, verifies sha256, configures, `ninja` builds and installs into `data/qemu/inst`
- Build options (GUI + `build-qemu` CLI, persisted in `data/state/build.toml`): compiler `auto` (clang+lld if installed) / `gcc` / `clang`, **LTO**, **`-march=native`** (off = portable), delete source+build tree after install (`-O3` always on; `--enable-membarrier` always on)
- Firmware: pinned prebuilt edk2 blobs for aarch64/riscv64/loongarch64/x86_64 (button in the QEMU Build tab)

## Requirements

- Linux x86_64 with a Wayland session
- `/dev/kvm` optional (x86 guests get KVM acceleration; otherwise TCG)
- **To build mymkvm**: Rust (stable, 1.80+) and a C toolchain for the Rust deps
- **To build QEMU** (via the app, you don't build it by hand): `gcc` or `clang`, `g++`/`clang++`, `ninja`, `python3` (with venv+ensurepip), `pkg-config`, `glib2` dev, `pixman` dev, **SDL2** dev (`--enable-sdl`), `git`, `curl`, `tar`, `bzip2`/`xz`. `meson` is **not** required on PATH — QEMU's configure bootstraps it into its own venv (first build needs network)
- Optional: `qemu-img`/`qemu-io` system tools (import/export/tests use the built ones), `pkexec` + `udevadm` for one-click USB udev rules

### Arch Linux

```sh
sudo pacman -S --needed base-devel git rust clang lld meson ninja python \
    sdl2 pkgconf glib2 pixman curl tar xz bzip2
```

### Debian / Ubuntu

```sh
sudo apt install build-essential git curl tar xz-utils bzip2 pkg-config \
    libsdl2-dev libglib2.0-dev libpixman-1-dev python3 python3-venv \
    meson ninja-build clang lld
# + Rust: https://rustup.rs
```

## Build & install

```sh
git clone https://github.com/MYKY-open/mymkvm.git
cd mymkvm
cargo build --release
```

The binary is `target/release/mymkvm`. Put it in its own directory if you like — the data
directory defaults to `./data` next to the binary:

```sh
mkdir -p ~/mymkvm && cp target/release/mymkvm ~/mymkvm/
~/mymkvm/mymkvm                     # GUI, data dir = ~/mymkvm/data
~/mymkvm/mymkvm --data-dir DIR      # override data dir
```

`cargo install --path .` also works (data dir is then next to the installed binary).

## First run

1. Launch `mymkvm`. The **QEMU Build** tab shows preflight checks (KVM, Wayland, toolchain, SDL2, disk space).
2. Pick the QEMU ref (latest release tag / git main) and tick the guest arches you want (none is preselected; x86_64, aarch64, ...), optionally tweak the build options (compiler / LTO / `-march=native`), and press **Build / Update QEMU**. `mymkvm build-qemu --rebuild` rebuilds the pinned recipe as-is (re-applies the source patches). The build takes a few minutes; the log is streamed and saved to `data/logs/build.log`. Source and build tree are deleted afterwards unless you unticked that option.
3. For UEFI arches (aarch64/riscv64/loongarch64, or x86 with OVMF) press **Fetch edk2 blobs**.
4. **Pool** tab → **Pool disks**: create a named disk (name + size). Optionally clone an existing one.
5. **VMs** tab → `+ New VM` → set machine/RAM/vCPUs (new VMs start with no disks) → in the editor attach the pool disk, paste an ISO path, press **Start** (pending edits are saved automatically).

### Tips for Windows guests

- **Disk bus → SATA/AHCI** (Windows has no in-box virtio-blk driver → installer shows no disks otherwise)
- **NIC model → e1000e** (no in-box virtio-net driver → no network otherwise)
- **vCPUs** = host physical cores (the editor shows host cores/threads and warns on overcommit); pinning to physical cores is on by default
- To reclaim pool space after deleting files: shut the VM down, **Pool tab → Trim free space** on the disk (offline NTFS trim), then **Run GC**

### Tips for Linux guests

- `virtio` disk bus + `virtio-net` are fine (drivers are in the kernel)
- To reclaim pool space: `fstrim -av` in the guest before shutting down (guest TRIM zeroes those blocks in the map; the old block objects are swept by GC), or use **Pool → Trim free space** (ext2/3/4, FAT, exFAT, NTFS; MBR/GPT partitions supported), then **Run GC**

## CLI

```
mymkvm [--data-dir DIR]                                  launch GUI
mymkvm --data-dir DIR build-qemu --arches aarch64,x86_64 [--ref latest|main]
                                 [--compiler auto|gcc|clang] [--no-lto] [--no-native] [--keep-source]
                                 [--rebuild]
mymkvm --data-dir DIR fetch-firmware                     fetch pinned edk2 blobs
mymkvm --data-dir DIR gc                                 offline GC (all VMs stopped)
mymkvm --data-dir DIR list                               list VMs
mymkvm --data-dir DIR start <vmid>                       boot a VM without the GUI (QEMU window only;
                                                         blocks until exit, commits; SIGINT/SIGTERM = graceful stop)
mymkvm --version | --help
```

## Data directory layout

```
data/
  recipe.toml            pinned QEMU ref + sha256 + arches + configure flags
  cache/                 downloaded tarballs (sha256 verified)
  qemu/src|build|inst/   QEMU source (transient), build tree (transient), installed QEMU
  firmware/<arch>/       edk2 code.fd / vars.fd
  pool/
    manifest             pool id, algo, generation
    objects/<aa>/<hash>  zstd-compressed 64 KiB blocks, [MKV1] header
    disks/<id>/disk.toml            pool disk meta (name, size, cloned_from)
    disks/<id>/disk.map             block map (MKMB): block index -> object hash
    vms/<vmid>/meta                 VM config (TOML)
    vms/<vmid>/snapshots/<name>/    meta + per-disk block maps
    vms/<vmid>/efivars.fd           per-VM UEFI vars
  images/                plain raw/qcow2 images + import/export scratch
  run/                   <vmid>.nbd, <vmid>.qmp, <vmid>.qga.sock, pool.lock
  logs/                  build.log, <vmid>-serial.log
  state/                 ui.toml, build.toml, 60-mymkvm-usb.rules (staged)
```

## Tests

```sh
cargo test                                        # 43 unit + 17 pool integration tests
MYKKVM_SMOKE_DATA=$PWD/data cargo test --test qemu_smoke -- --nocapture   # real-QEMU smoke (needs a built QEMU)
```

The integration tests need `ntfsprogs` (mkntfs/ntfscp/ntfscat), `e2fsprogs`, `dosfstools`+`mtools`
and `exfatprogs` for the filesystem-trim tests; missing tools are skipped with a note.

## Notes

- Rootless by design: no setuid, no daemons, no mounts. Pool lock is `flock`-based; GC is offline-only.
- The QEMU that mymkvm downloads/builds is GPLv2 and is not distributed with this repo.
- mymkvm itself is MIT licensed — see [LICENSE](LICENSE).

## Disks are pool objects

Disks are **named, pool-level objects** (`pool/disks/<id>/{disk.toml, disk.map}`), created and managed in the **Pool tab** — VMs only reference them by id, and new VMs start with **no disks**.

**Storage model**: a disk is a map of 64 KiB plaintext blocks -> content-addressed objects (`objects/<aa>/<blake3>`), each zstd-compressed. Guest writes go into an in-RAM write-back buffer (256 MiB/disk cap). Commits — on guest FLUSH in `safe` mode, every 5 s in `debounce`, at stop, or when the buffer fills — compress each touched block once (identical blocks already present are not rewritten: dedup by plaintext hash), fsync the new objects and atomically rewrite the map. Crash before a commit loses only the unflushed buffer (normal block-cache write-back semantics; a guest that flushed is durable). Reads serve the buffer first, then committed blocks through a 128 MiB decompressed-block LRU cache.

**Pool tab → Pool disks**: create (name + size), clone (map copy, `cloned_from` label; objects shared), rename, resize (grow = extend map / pad last block; shrink = drop blocks past the new end — no data rewrite), import raw/qcow2, export, offline trim free space, delete (refused while attached). Shows attachments, map size and non-zero block count per disk.
- **VM editor → Disks**: attach existing pool disks from a dropdown (one row per attachment), toggle per-attachment **ro**, detach (last disk only; the pool disk itself stays). Image files (`raw`/`qcow2` paths) remain attachable as `[image file]` entries.
- **Sharing**: the same pool disk may be attached to several VMs.
  - read-write attachments take an **exclusive** per-disk flock (`data/run/disk-<id>.lock`) while a VM runs — a second writer gets `disk d0 ('name') is in use by another running VM`.
  - `ro` attachments take a shared flock and reach QEMU as `readonly=on`; the NBD export advertises `NBD_FLAG_READ_ONLY` and rejects WRITE/TRIM/WRITE_ZEROES with `EROFS`; several VMs may read it concurrently, no writer can run meanwhile.
- **GC**: mark every object referenced by a pool disk map or snapshot map, delete the rest. No compaction, no rewriting. `auto-GC` runs after a VM stops & commits (threshold configurable) when no other VM is running.
- **Deleting a VM keeps its pool disks** (delete them explicitly in the Pool tab; GC reclaims the objects then). Snapshots are refused while a disk is shared/read-only attached; snapshot clone creates fresh pool disks from the snapshot maps.
- No migration from older pool formats: delete `data/pool` to start a fresh pool (manifest version and map format changed).
