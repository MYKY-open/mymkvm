# mymkvm

Rootless QEMU VM manager for Linux (Wayland) with a content-addressed chunk pool.

One single binary (`mymkvm`, egui GUI) that fetches and compiles QEMU from source, manages
VM disks in a deduplicated, compressed chunk pool, and runs VMs in their own SDL windows.
No root, no libvirt, no daemons — everything lives in one data directory next to the binary.

## Features

**Pool & disks**
- Pool tab charts: per-VM pool usage bars (attributed compressed bytes, hover for logical/unique/referenced), object-store composition (exclusive / shared / dead), dedup and compression ratios
- Content-addressed chunk pool (FastCDC 8K/64K/256K, BLAKE3 ids, zstd) shared by all VMs — cross-VM dedup, compression, per-VM extent maps
- Live VM writes go to append-only delta logs; **fold** replays + re-chunks on VM stop (parallel object workers, single `syncfs` commit)
- **Snapshots** (create / rollback / clone / delete), grow (instant) and shrink (full repack), raw/qcow2 **import/export**
- Offline **GC** with dead-space indicator (chunked: mark & sweep objects; flat: compact segments), shared by manual button/CLI, auto-GC and trim: manual button/CLI, plus **auto-GC** after a VM stops & folds (default: when dead objects > 50 MiB, configurable in the Pool tab; skipped automatically while another VM runs)
- **Offline free-space trim** (host-side TRIM): works on stopped VMs without guest cooperation — reads the guest filesystem's own allocation bitmap (NTFS, ext2/3/4, FAT12/16/32, exFAT; whole-disk or inside MBR incl. logical / GPT partitions), zeroes the free ranges and folds; run GC to reclaim
- Our own pipelined **NBD server** over a unix socket exposes pool disks to QEMU

**VM management**
- Per-VM: machine dropdown (from `qemu-system-<arch> -machine help`), CPU model, RAM, vCPUs with **pin to physical cores** (sched_setaffinity on the vCPU threads), **firmware dropdown** (`auto` / `seabios` BIOS / `ovmf` UEFI / custom blob, per-VM UEFI vars), **GPU dropdown** (std VGA, virtio-gpu, virtio-gpu-gl virgl 3D, VMware SVGA, ramfb, none), **input dropdown** (auto: PS/2 on x86 / USB keyboard+tablet elsewhere; PS/2; USB), **serial console dropdown** (off / log to file / QEMU vc window), **display mode** (SDL window, SDL + OpenGL, headless), **window scaling** (fit / pixel-perfect 1:1 / integer 2x-3x — patched into QEMU's SDL 2D renderer, OpenGL console viewport and OpenGL scanout blit; `mymkvm build-qemu --rebuild` re-applies the patches to the pinned source), disks (pool or plain image), ISO + boot order
- **Disk bus**: `virtio` (fast, needs guest drivers) or `sata` (AHCI/IDE — works out-of-the-box in Windows 7/10)
- **Disk flush mode** dropdown: `safe` (fdatasync on every guest flush, default) · `lazy` (ignore guest flushes, sync at shutdown/fold — fastest on USB, power-loss risk shown inline) · `debounce` (sync at most every 5 s)
- **NIC model**: `virtio-net`, `e1000e`, `e1000`, `rtl8139` (+ slirp hostfwd rules, stable MAC)
- **USB passthrough** (`usb-host` on a USB3 controller) with a live host-device picker and one-click **udev rule** install (`uaccess`, via pkexec)
- Optional SDL audio, serial log file, virtio-serial guest-agent channel (off by default), raw extra QEMU args
- **Desktop shortcut generator**: writes `mymkvm-<id>.desktop` (runs `mymkvm --data-dir … start <id>`) to the applications menu and your desktop; one live instance per VM is enforced by a per-VM run lock
- QEMU child gets `PR_SET_PDEATHSIG` — no orphan VMs

**QEMU build from source**
- Fetches the pinned release/git-main tarball, verifies sha256, configures, `ninja` builds and installs into `data/qemu/inst`
- Build options (GUI + `build-qemu` CLI, persisted in `data/state/build.toml`): compiler `auto` (clang+lld if installed) / `gcc` / `clang`, **LTO**, **`-march=native`** (off = portable), delete source+build tree after install (`-O3` always on)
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
2. Pick the QEMU ref (latest release tag / git main) and the guest arches you want (x86_64, aarch64, ...), optionally tweak the build options (compiler / LTO / `-march=native`), and press **Build / Update QEMU**. The build takes a few minutes; the log is streamed and saved to `data/logs/build.log`. Source and build tree are deleted afterwards unless you unticked that option.
3. For UEFI arches (aarch64/riscv64/loongarch64, or x86 with OVMF) press **Fetch edk2 blobs**.
4. **VMs** tab → `+ New VM` → set machine/RAM/vCPUs/disks → paste an ISO path, press **Start** (pending edits are saved automatically).

### Tips for Windows guests

- **Disk bus → SATA/AHCI** (Windows has no in-box virtio-blk driver → installer shows no disks otherwise)
- **NIC model → e1000e** (no in-box virtio-net driver → no network otherwise)
- **vCPUs** = host physical cores (the editor shows host cores/threads and warns on overcommit); pinning to physical cores is on by default
- To reclaim pool space after deleting files: shut the VM down, **Pool tab → Trim free space** on the disk (offline NTFS trim), then **Run GC**

### Tips for Linux guests

- `virtio` disk bus + `virtio-net` are fine (drivers are in the kernel)
- To reclaim pool space: `fstrim -av` in the guest before shutting down (guest TRIM goes through to the pool deltas), or use **Pool → Trim free space** (ext2/3/4, FAT, exFAT, NTFS; MBR/GPT partitions supported), then **Run GC**

## CLI

```
mymkvm [--data-dir DIR]                                  launch GUI
mymkvm --data-dir DIR build-qemu [--ref latest|main] [--arches aarch64,x86_64]
                                 [--compiler auto|gcc|clang] [--no-lto] [--no-native] [--keep-source]
mymkvm --data-dir DIR fetch-firmware                     fetch pinned edk2 blobs
mymkvm --data-dir DIR gc                                 offline GC (all VMs stopped)
mymkvm --data-dir DIR list                               list VMs
mymkvm --data-dir DIR start <vmid>                       boot a VM without the GUI (QEMU window only;
                                                         blocks until exit, folds; SIGINT/SIGTERM = graceful stop)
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
    manifest             pool id, CDC params, generation
    objects/<aa>/<hash>  zstd-compressed chunks, [MKV1] header
    vms/<vmid>/meta      VM config (TOML)
    vms/<vmid>/disk<N>.map          extent map (MKMP)
    vms/<vmid>/disk<N>.delta-<seq>.log   append-only live writes
    vms/<vmid>/snapshots/<name>/    meta + per-disk maps
    vms/<vmid>/efivars.fd           per-VM UEFI vars
  images/                plain raw/qcow2 images + import/export scratch
  run/                   <vmid>.nbd, <vmid>.qmp, <vmid>.qga.sock, pool.lock
  logs/                  build.log, <vmid>-serial.log
  state/                 ui.toml, build.toml, 60-mymkvm-usb.rules (staged)
```

## Tests

```sh
cargo test                                        # 43 unit + 14 pool integration tests
MYKKVM_SMOKE_DATA=$PWD/data cargo test --test qemu_smoke -- --nocapture   # real-QEMU smoke (needs a built QEMU)
```

The integration tests need `ntfsprogs` (mkntfs/ntfscp/ntfscat), `e2fsprogs`, `dosfstools`+`mtools`
and `exfatprogs` for the filesystem-trim tests; missing tools are skipped with a note.

## Notes

- Rootless by design: no setuid, no daemons, no mounts. Pool lock is `flock`-based; GC is offline-only.
- The QEMU that mymkvm downloads/builds is GPLv2 and is not distributed with this repo.
- mymkvm itself is MIT licensed — see [LICENSE](LICENSE).

## Disks are pool objects

Disks are **named, pool-level objects** (`pool/disks/<id>/{disk.toml, disk.map, delta logs}`), created and managed in the **Pool tab** — VMs only reference them by id, and new VMs start with **no disks**.

- **Flat mode never auto-compacts** (GC = copying live records into fresh segments); run GC manually when you want space back — stopping a VM only commits the map (delta logs are hard-linked, no data rewrite).

**Pool tab → Pool disks**: create (name + size), clone (instant copy-on-write map copy, `cloned_from` label), rename, resize (grow = extend map; shrink = full repack), import raw/qcow2, export, offline trim free space, delete (refused while attached). Shows attachments, map size, extents and unfolded deltas per disk.
- **VM editor → Disks**: attach existing pool disks from a dropdown (one row per attachment), toggle per-attachment **ro**, detach (last disk only; the pool disk itself stays). Image files (`raw`/`qcow2` paths) remain attachable as `[image file]` entries.
- **Sharing**: the same pool disk may be attached to several VMs.
  - read-write attachments take an **exclusive** per-disk flock (`data/run/disk-<id>.lock`) while a VM runs — a second writer gets `disk d0 ('name') is in use by another running VM`.
  - `ro` attachments take a shared flock and reach QEMU as `readonly=on`; the NBD export advertises `NBD_FLAG_READ_ONLY` and rejects WRITE/TRIM/WRITE_ZEROES with `EROFS`; several VMs may read it concurrently, no writer can run meanwhile.
- **Deleting a VM keeps its pool disks** (delete them explicitly in the Pool tab; GC reclaims chunks then). Snapshots are refused while a disk is shared/read-only attached; snapshot clone creates fresh pool disks from the snapshot maps.
- **Migration**: on first open, the old per-VM layout (`vms/<vmid>/disk<N>.map` + deltas, including legacy `source = vmid:disk` refs) is moved into named pool disks (`<vmname>-disk<N>`) and metas/snapshot metas are rewritten automatically.
