//! Offline filesystem-aware free-space trimming ("host-side TRIM").
//!
//! Reads the guest filesystem's own allocation metadata straight from the pool disk — no guest
//! cooperation needed, the VM must be stopped — clears the map entries (or zeroes the plaintext
//! of partial blocks) covering every free cluster/block. The old block objects become
//! unreferenced and the next GC sweeps them (same effect as guest TRIM, without drivers).
//!
//! Supported: NTFS, ext2/ext3/ext4, FAT12/16/32, exFAT — on a whole-disk filesystem or inside
//! MBR (incl. extended/logical) / GPT partitions.

use super::map::{Backing, BlockMap as DiskMap, BLOCK_BYTES};
use super::Pool;

#[derive(Clone, Debug, Default)]
pub struct TrimReport {
    pub free_bytes: u64,
    pub ranges: usize,
    /// (byte offset of the filesystem, name, free bytes) for each trimmed volume
    pub parts: Vec<(u64, String, u64)>,
    pub warnings: Vec<String>,
    pub blocks_changed: u64,
    pub blocks_after: usize,
}

type FsOut = Option<(String, Vec<(u64, u64)>, Vec<String>)>;

fn read_disk(map: &DiskMap, bk: &Backing, off: u64, len: u64) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len as usize];
    map.read(bk, off, &mut buf).map_err(|e| format!("disk read [{off} +{len}): {e}"))?;
    Ok(buf)
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

// ---------- partition tables ----------

fn parse_partitions(map: &DiskMap, bk: &Backing) -> Result<Vec<(u64, u64)>, String> {
    let sec = read_disk(map, bk, 0, 512)?;
    // GPT: header at LBA 1
    if let Ok(h) = read_disk(map, bk, 512, 512) {
        if &h[0..8] == b"EFI PART" {
            return parse_gpt(map, bk, &h);
        }
    }
    if u16le(&sec, 510) != 0xAA55 {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for i in 0..4usize {
        let e = &sec[446 + i * 16..446 + (i + 1) * 16];
        let ptype = e[4];
        if ptype == 0 {
            continue;
        }
        let start = u32le(e, 8) as u64;
        let count = u32le(e, 12) as u64;
        if count == 0 || ptype == 0xEE {
            continue;
        }
        if ptype == 0x05 || ptype == 0x0F || ptype == 0x85 {
            // extended: walk the EBR chain
            let mut ebr_lba = start;
            for _ in 0..64 {
                let Ok(ebr) = read_disk(map, bk, ebr_lba * 512, 512) else { break };
                if u16le(&ebr, 510) != 0xAA55 {
                    break;
                }
                let e1 = &ebr[446..462];
                let t1 = e1[4];
                let s1 = u32le(e1, 8) as u64;
                let c1 = u32le(e1, 12) as u64;
                if t1 != 0 && c1 > 0 {
                    out.push(((ebr_lba + s1) * 512, c1 * 512));
                }
                let e2 = &ebr[462..478];
                let s2 = u32le(e2, 8) as u64;
                if s2 == 0 {
                    break;
                }
                ebr_lba = start + s2;
            }
        } else {
            out.push((start * 512, count * 512));
        }
    }
    Ok(out)
}

fn parse_gpt(map: &DiskMap, bk: &Backing, h: &[u8]) -> Result<Vec<(u64, u64)>, String> {
    let entries_lba = u64le(h, 0x48);
    let n = u32le(h, 0x50) as usize;
    let esz = u32le(h, 0x54) as usize;
    if n == 0 || n > 1024 || esz < 128 || esz > 4096 {
        return Err("bad GPT header".into());
    }
    let entries = read_disk(map, bk, entries_lba * 512, (n * esz) as u64)?;
    let mut out = Vec::new();
    for i in 0..n {
        let e = &entries[i * esz..(i + 1) * esz];
        if e[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        let first = u64le(e, 0x20);
        let last = u64le(e, 0x28);
        if last > first {
            out.push((first * 512, (last - first + 1) * 512));
        }
    }
    Ok(out)
}

// ---------- NTFS ----------

fn ntfs_free(map: &DiskMap, bk: &Backing, base: u64) -> Result<FsOut, String> {
    let b = read_disk(map, bk, base, 512)?;
    if &b[3..11] != b"NTFS    " {
        return Ok(None);
    }
    let sector = u16le(&b, 0x0B) as u64;
    let spc = b[0x0D] as u64;
    let total_sectors = u64le(&b, 0x28);
    let mft_lcn = u64le(&b, 0x30);
    let rec_raw = b[0x40] as i8;
    if sector < 512 || spc == 0 || total_sectors == 0 || !sector.is_power_of_two() || !spc.is_power_of_two() {
        return Err("bad NTFS boot sector".into());
    }
    let cluster = sector * spc;
    let rec_size = if rec_raw > 0 { cluster * rec_raw as u64 } else { 1u64 << (rec_raw.unsigned_abs() as u32) };
    if rec_size < 512 || rec_size > 64 * 1024 {
        return Err(format!("unsupported NTFS MFT record size {rec_size}"));
    }
    let clusters = total_sectors / spc;
    if clusters == 0 {
        return Err("empty NTFS volume".into());
    }

    let read_record = |idx: u64| -> Result<Vec<u8>, String> {
        let off = base + mft_lcn * cluster + idx * rec_size;
        let mut rec = read_disk(map, bk, off, rec_size)?;
        if &rec[0..4] != b"FILE" {
            return Err(format!("MFT record {idx} has bad magic"));
        }
        let usa_off = u16le(&rec, 4) as usize;
        let usa_cnt = u16le(&rec, 6) as usize;
        let sec = sector as usize;
        if usa_cnt < 1 || usa_cnt > 64 || usa_off + usa_cnt * 2 > rec.len() {
            return Err("bad update sequence array in MFT record".into());
        }
        for i in 1..usa_cnt {
            let end = i * sec;
            if end > rec.len() || end < 2 {
                break;
            }
            rec[end - 2] = rec[usa_off + i * 2];
            rec[end - 1] = rec[usa_off + i * 2 + 1];
        }
        Ok(rec)
    };

    // $Volume (record 3) -> $VOLUME_INFORMATION (0x70): refuse dirty volumes
    if let Ok(vol) = read_record(3) {
        if let Some(a) = find_attr(&vol, 0x70)? {
            if a[8] == 0 {
                if let Ok(v) = attr_resident_value(a) {
                    if v.len() >= 12 && u16le(v, 10) & 0x0001 != 0 {
                        return Err(
                            "NTFS volume is dirty (unclean shutdown / fast startup / hibernation) — boot the guest once and shut it down cleanly"
                                .into(),
                        );
                    }
                }
            }
        }
    }

    // $Bitmap (record 6, $DATA 0x80): one bit per cluster, 1 = allocated
    let rec = read_record(6)?;
    let attr = find_attr(&rec, 0x80)?.ok_or("NTFS $Bitmap has no $DATA attribute")?;
    let nbytes = ((clusters + 7) / 8) as usize;
    let mut bitmap: Vec<u8> = Vec::with_capacity(nbytes);
    if attr[8] == 0 {
        bitmap.extend_from_slice(attr_resident_value(attr)?);
    } else {
        let runs = attr_runs(attr)?;
        let mut need = nbytes;
        for (lcn, cl) in runs {
            if need == 0 {
                break;
            }
            let avail = (cl.saturating_mul(cluster)) as usize;
            let take = need.min(avail);
            if lcn == u64::MAX {
                bitmap.resize(bitmap.len() + take, 0);
            } else {
                let b = read_disk(map, bk, base + lcn * cluster, take as u64)?;
                bitmap.extend_from_slice(&b);
            }
            need -= take;
        }
    }
    if bitmap.len() < nbytes {
        return Err(format!("$Bitmap too short ({} of {nbytes} bytes)", bitmap.len()));
    }

    let free_at = |c: u64| -> bool { (bitmap[(c / 8) as usize] >> (c % 8)) & 1 == 0 };
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut i = 0u64;
    while i < clusters {
        if free_at(i) {
            let s = i;
            while i < clusters && free_at(i) {
                i += 1;
            }
            ranges.push((s * cluster, i * cluster));
        } else {
            i += 1;
        }
    }
    if let Some(first) = ranges.first_mut() {
        if first.0 == 0 {
            first.0 = cluster; // never touch the boot sector
            if first.0 >= first.1 {
                ranges.remove(0);
            }
        }
    }
    Ok(Some(("ntfs".into(), ranges, Vec::new())))
}

fn find_attr<'a>(rec: &'a [u8], type_id: u32) -> Result<Option<&'a [u8]>, String> {
    let usa_off = u16le(rec, 4) as usize;
    let usa_cnt = u16le(rec, 6) as usize;
    let mut pos = (usa_off + usa_cnt * 2 + 7) & !7;
    while pos + 16 <= rec.len() {
        let t = u32le(rec, pos);
        if t == 0xFFFF_FFFF {
            break;
        }
        let len = u32le(rec, pos + 4) as usize;
        if len < 16 || pos + len > rec.len() {
            return Err("corrupt MFT attribute".into());
        }
        if t == type_id && rec[pos + 9] == 0 {
            return Ok(Some(&rec[pos..pos + len]));
        }
        pos = (pos + len + 7) & !7;
    }
    Ok(None)
}

fn attr_resident_value<'a>(attr: &'a [u8]) -> Result<&'a [u8], String> {
    if attr[8] != 0 {
        return Err("attribute is not resident".into());
    }
    let vlen = u32le(attr, 0x10) as usize;
    let voff = u16le(attr, 0x14) as usize;
    if voff + vlen > attr.len() {
        return Err("resident attribute out of bounds".into());
    }
    Ok(&attr[voff..voff + vlen])
}

fn attr_runs(attr: &[u8]) -> Result<Vec<(u64, u64)>, String> {
    if attr[8] == 0 {
        return Err("attribute is resident".into());
    }
    let run_off = u16le(attr, 0x20) as usize;
    if run_off >= attr.len() {
        return Err("bad runlist offset".into());
    }
    let mut p = run_off;
    let mut runs = Vec::new();
    let mut lcn: i64 = 0;
    while p < attr.len() {
        let h = attr[p];
        p += 1;
        if h == 0 {
            break;
        }
        let lsz = (h & 0x0F) as usize;
        let osz = (h >> 4) as usize;
        if lsz == 0 || lsz > 8 || osz > 8 || p + lsz + osz > attr.len() {
            return Err("bad data run header".into());
        }
        let mut len: u64 = 0;
        for i in 0..lsz {
            len |= (attr[p + i] as u64) << (8 * i);
        }
        p += lsz;
        if len == 0 {
            return Err("zero-length data run".into());
        }
        if osz == 0 {
            runs.push((u64::MAX, len));
        } else {
            let mut v: i64 = 0;
            for i in 0..osz {
                v |= (attr[p + i] as i64) << (8 * i);
            }
            let shift = 64 - osz * 8;
            let delta = (v << shift) >> shift;
            p += osz;
            lcn = lcn.checked_add(delta).ok_or("runlist lcn overflow")?;
            if lcn < 0 {
                return Err("negative data run lcn".into());
            }
            runs.push((lcn as u64, len));
        }
    }
    Ok(runs)
}

// ---------- ext2 / ext3 / ext4 ----------

fn ext_free(map: &DiskMap, bk: &Backing, base: u64) -> Result<FsOut, String> {
    let sb = read_disk(map, bk, base + 1024, 1024)?;
    if u16le(&sb, 0x38) != 0xEF53 {
        return Ok(None);
    }
    let state = u16le(&sb, 0x3A);
    let blocks_lo = u32le(&sb, 0x04) as u64;
    let first_data_block = u32le(&sb, 0x14) as u64;
    let log_block = u32le(&sb, 0x18);
    let blocks_per_group = u32le(&sb, 0x20) as u64;
    let clusters_per_group = u32le(&sb, 0x24) as u64;
    let compat = u32le(&sb, 0x5C);
    let incompat = u32le(&sb, 0x60);
    let ro_compat = u32le(&sb, 0x64);
    if state & 0x0001 == 0 {
        return Err("ext volume is not cleanly unmounted (needs fsck / clean shutdown)".into());
    }
    if log_block > 6 || blocks_per_group == 0 || clusters_per_group != blocks_per_group {
        return Err("bad ext geometry".into());
    }
    if ro_compat & 0x0200 != 0 {
        // RO_COMPAT_BIGALLOC: allocation unit == cluster (s_clusters_per_group), one bitmap bit per cluster
        return Err("ext bigalloc volumes are not supported".into());
    }
    if incompat & 0x0010 != 0 {
        return Err("ext meta_bg volumes are not supported".into());
    }
    let block = 1024u64 << log_block;
    let is64 = incompat & 0x0080 != 0;
    let blocks_hi = if is64 { u32le(&sb, 0x150) as u64 } else { 0 };
    let blocks = blocks_lo | (blocks_hi << 32);
    if blocks == 0 {
        return Err("empty ext volume".into());
    }
    let desc_size = if is64 {
        let d = u16le(&sb, 0xFE) as usize;
        if d >= 64 { d } else { 64 }
    } else {
        32
    };
    let groups = (blocks + blocks_per_group - 1) / blocks_per_group;
    if groups > 4_000_000 {
        return Err("ext group count implausible".into());
    }
    let gdt_off = base + (first_data_block + 1) * block;
    let gdt = read_disk(map, bk, gdt_off, groups * desc_size as u64)?;
    let name = if incompat & 0x00C0 != 0 {
        "ext4"
    } else if compat & 0x0004 != 0 {
        "ext3"
    } else {
        "ext2"
    };
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    for g in 0..groups {
        let d = &gdt[g as usize * desc_size..(g as usize + 1) * desc_size];
        let flags = u16le(d, 0x12);
        if flags & 0x0002 != 0 {
            // EXT4_BG_BLOCK_UNINIT: block bitmap not initialised -> do not guess
            warnings.push(format!("{name}: group {g} block bitmap uninitialised, skipped"));
            continue;
        }
        let mut bm_block = u32le(d, 0x00) as u64;
        if is64 && desc_size >= 64 {
            bm_block |= (u32le(d, 0x20) as u64) << 32;
        }
        let g_first = g * blocks_per_group;
        let g_blocks = blocks_per_group.min(blocks - g_first);
        if g_blocks == 0 || bm_block >= blocks {
            continue;
        }
        let bm_bytes = ((g_blocks + 7) / 8).max(1);
        let bmap = read_disk(map, bk, base + bm_block * block, bm_bytes)?;
        let used = |b: u64| -> bool { (bmap[(b / 8) as usize] >> (b % 8)) & 1 != 0 };
        let mut i = 0u64;
        while i < g_blocks {
            if !used(i) {
                let s = i;
                while i < g_blocks && !used(i) {
                    i += 1;
                }
                ranges.push((base_rel((first_data_block + g_first + s) * block), base_rel((first_data_block + g_first + i) * block)));
            } else {
                i += 1;
            }
        }
    }
    Ok(Some((name.to_string(), ranges, warnings)))
}

// helper: identity, keeps intent readable in the range expressions above
fn base_rel(x: u64) -> u64 {
    x
}

// ---------- FAT12 / 16 / 32 ----------

fn fat_free(map: &DiskMap, bk: &Backing, base: u64) -> Result<FsOut, String> {
    let bs = read_disk(map, bk, base, 512)?;
    if bs[0] != 0xEB && bs[0] != 0xE9 {
        return Ok(None);
    }
    let bps = u16le(&bs, 0x0B) as u64;
    let spc = bs[0x0D] as u64;
    let reserved = u16le(&bs, 0x0E) as u64;
    let nfats = bs[0x10] as u64;
    let root_entries = u16le(&bs, 0x11) as u64;
    let tot16 = u16le(&bs, 0x13) as u64;
    let fatsz16 = u16le(&bs, 0x16) as u64;
    let tot32 = u32le(&bs, 0x20) as u64;
    let fatsz32 = u32le(&bs, 0x24) as u64;
    if bps < 128 || bps > 8192 || !bps.is_power_of_two() {
        return Ok(None);
    }
    if spc == 0 || !spc.is_power_of_two() || spc > 128 || nfats == 0 || nfats > 2 {
        return Ok(None);
    }
    let total = if tot16 != 0 { tot16 } else { tot32 };
    let fatsz = if fatsz16 != 0 { fatsz16 } else { fatsz32 };
    if total == 0 || fatsz == 0 || reserved == 0 {
        return Ok(None);
    }
    let root_dir_sectors = (root_entries * 32 + bps - 1) / bps;
    let first_data = reserved + nfats * fatsz + root_dir_sectors;
    if first_data >= total {
        return Ok(None);
    }
    let count = (total - first_data) / spc;
    if count == 0 || count > 0x0FFF_FFF5 {
        return Ok(None);
    }
    let kind = if count < 4085 {
        12
    } else if count < 65525 {
        16
    } else {
        32
    };
    // FAT32 has the structure signature; use it to avoid false positives
    if kind == 32 && &bs[0x52..0x5A] != b"FAT32   " {
        return Ok(None);
    }
    let fat_bytes = fatsz * bps;
    if fat_bytes > (64 << 20) {
        return Err("FAT table too large".into());
    }
    let fat = read_disk(map, bk, base + reserved * bps, fat_bytes)?;
    let entry = |c: u64| -> u32 {
        match kind {
            12 => {
                let o = (c + c / 2) as usize;
                if o + 1 < fat.len() {
                    let v = u16le(&fat, o);
                    if c & 1 == 0 {
                        (v & 0x0FFF) as u32
                    } else {
                        (v >> 4) as u32
                    }
                } else {
                    0xFFF
                }
            }
            16 => {
                let o = c as usize * 2;
                if o + 2 <= fat.len() {
                    u16le(&fat, o) as u32
                } else {
                    0xFFFF
                }
            }
            _ => {
                let o = c as usize * 4;
                if o + 4 <= fat.len() {
                    u32le(&fat, o) & 0x0FFF_FFFF
                } else {
                    0xFFFF_FFFF
                }
            }
        }
    };
    let data_off = first_data * bps;
    let cluster_size = bps * spc;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut i = 0u64;
    while i < count {
        let free_at = |k: u64| entry(k + 2) == 0;
        if free_at(i) {
            let s = i;
            while i < count && free_at(i) {
                i += 1;
            }
            ranges.push((data_off + s * cluster_size, data_off + i * cluster_size));
        } else {
            i += 1;
        }
    }
    Ok(Some((format!("fat{kind}"), ranges, Vec::new())))
}

// ---------- exFAT ----------

fn exfat_free(map: &DiskMap, bk: &Backing, base: u64) -> Result<FsOut, String> {
    let bs = read_disk(map, bk, base, 512)?;
    if &bs[3..11] != b"EXFAT   " {
        return Ok(None);
    }
    let fat_off = u32le(&bs, 0x50) as u64;
    let fat_len = u32le(&bs, 0x54) as u64;
    let heap_off = u32le(&bs, 0x58) as u64;
    let cluster_count = u32le(&bs, 0x5C) as u64;
    let root_clus = u32le(&bs, 0x60);
    let flags = u16le(&bs, 0x6A);
    let bps_shift = bs[0x6C];
    let spc_shift = bs[0x6D];
    if bps_shift < 9 || bps_shift > 12 || spc_shift >= 32 || bps_shift as u32 + spc_shift as u32 > 31 {
        return Err("exFAT: bad geometry".into());
    }
    let bps = 1u64 << bps_shift;
    let cluster = bps << spc_shift;
    if flags & 0x0002 != 0 {
        return Err("exFAT volume is dirty (unclean shutdown)".into());
    }
    if cluster_count == 0 || root_clus < 2 {
        return Err("exFAT: bad boot sector".into());
    }
    let fat_bytes = fat_len * bps;
    if fat_bytes > (64 << 20) {
        return Err("exFAT: FAT too large".into());
    }
    let fat = read_disk(map, bk, base + fat_off * bps, fat_bytes)?;
    let fat_entry = |c: u64| -> u64 {
        let o = c as usize * 4;
        if o + 4 <= fat.len() {
            (u32le(&fat, o) & 0x0FFF_FFFF) as u64
        } else {
            0xFFFF_FFFF
        }
    };
    let cluster_off = |c: u64| -> u64 { base + heap_off * bps + (c - 2) * cluster };
    let read_chain = |first: u64, len: u64| -> Result<Vec<u8>, String> {
        let mut out: Vec<u8> = Vec::with_capacity(len.min(64 << 20) as usize);
        let mut c = first;
        let mut guard = 0u64;
        while (out.len() as u64) < len && c >= 2 && c < cluster_count + 2 && guard <= cluster_count {
            guard += 1;
            let want = (len - out.len() as u64).min(cluster);
            let b = read_disk(map, bk, cluster_off(c), want)?;
            out.extend_from_slice(&b);
            if out.len() as u64 >= len {
                break;
            }
            let next = fat_entry(c);
            if next < 2 || next >= 0xFFFF_FFF8 {
                break;
            }
            c = next;
        }
        Ok(out)
    };
    // root directory: look for the allocation bitmap entry (0x81)
    let root = read_chain(root_clus as u64, cluster.max(4096))?;
    let mut bmp_first = 0u64;
    for ent in root.chunks_exact(32) {
        if ent[0] == 0x00 {
            break;
        }
        if ent[0] == 0x81 {
            bmp_first = u32le(ent, 0x14) as u64;
            break;
        }
    }
    if bmp_first < 2 {
        return Err("exFAT: allocation bitmap entry not found in root dir".into());
    }
    let nbytes = (cluster_count + 7) / 8;
    let bitmap = read_chain(bmp_first, nbytes)?;
    if (bitmap.len() as u64) < nbytes {
        return Err("exFAT: allocation bitmap truncated".into());
    }
    let used = |c: u64| -> bool {
        let idx = c - 2;
        (bitmap[(idx / 8) as usize] >> (idx % 8)) & 1 != 0
    };
    let data_off = heap_off * bps;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut i = 0u64; // cluster index from 2
    while i < cluster_count {
        if !used(i + 2) {
            let s = i;
            while i < cluster_count && !used(i + 2) {
                i += 1;
            }
            ranges.push((data_off + s * cluster, data_off + i * cluster));
        } else {
            i += 1;
        }
    }
    Ok(Some(("exfat".to_string(), ranges, Vec::new())))
}

// ---------- orchestration ----------

/// Detect the filesystem at `base` (whole disk or one partition).
fn fs_at(map: &DiskMap, bk: &Backing, base: u64) -> Result<FsOut, String> {
    if let Some(x) = ntfs_free(map, bk, base)? {
        return Ok(Some(x));
    }
    if let Some(x) = exfat_free(map, bk, base)? {
        return Ok(Some(x));
    }
    if let Some(x) = fat_free(map, bk, base)? {
        return Ok(Some(x));
    }
    if let Some(x) = ext_free(map, bk, base)? {
        return Ok(Some(x));
    }
    Ok(None)
}

/// Collect all trimmable free ranges of a disk image (absolute byte offsets).
pub fn collect_free_ranges(map: &DiskMap, bk: &Backing) -> Result<(Vec<(u64, u64)>, Vec<(u64, String, u64)>, Vec<String>), String> {
    let parts = parse_partitions(map, bk)?;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    let mut infos: Vec<(u64, String, u64)> = Vec::new();
    let mut warns: Vec<String> = Vec::new();
    if parts.is_empty() {
        match fs_at(map, bk, 0) {
            Ok(Some((fs, rs, w))) => {
                let fb: u64 = rs.iter().map(|(a, b)| b - a).sum();
                ranges.extend(rs);
                infos.push((0, fs, fb));
                warns.extend(w);
            }
            Ok(None) => return Err("no supported filesystem found (ntfs, ext2/3/4, fat12/16/32, exfat)".into()),
            Err(e) => return Err(e),
        }
    } else {
        for (off, _size) in parts {
            match fs_at(map, bk, off) {
                Ok(Some((fs, rs, w))) => {
                    let fb: u64 = rs.iter().map(|(a, b)| b - a).sum();
                    ranges.extend(rs.into_iter().map(|(a, b)| (a + off, b + off)));
                    infos.push((off, fs, fb));
                    warns.extend(w);
                }
                Ok(None) => warns.push(format!("partition @{}: unsupported filesystem, skipped", off)),
                Err(e) => warns.push(format!("partition @{off}: {e}, skipped")),
            }
        }
        if infos.is_empty() && ranges.is_empty() {
            let msg = if warns.is_empty() { "no supported filesystem in any partition".to_string() } else { warns.join("; ") };
            return Err(msg);
        }
    }
    ranges.sort_unstable();
    // merge adjacent ranges
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (a, b) in ranges {
        if b <= a {
            continue;
        }
        match merged.last_mut() {
            Some(last) if last.1 >= a => last.1 = last.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    Ok((merged, infos, warns))
}

impl Pool {
    /// Offline free-space trim (host-side TRIM) of a named pool disk: zero the clusters the
    /// guest filesystem marks free, then fold. No VM may be running. Run GC afterwards.
    pub fn trim_disk_id(&self, id: &str) -> Result<TrimReport, String> {
        self.read_disk(id)?;
        let mut map = self.load_disk_map(id)?;
        let bk = self.backing();
        let (ranges, parts, warnings) = collect_free_ranges(&map, &bk)?;
        let free_bytes: u64 = ranges.iter().map(|(a, b)| b - a).sum();
        let mut rep = TrimReport {
            free_bytes,
            ranges: ranges.len(),
            parts,
            warnings,
            ..Default::default()
        };
        if ranges.is_empty() {
            rep.blocks_after = map.block_count();
            return Ok(rep);
        }
        let mut changed = 0u64;
        for &(a, b) in &ranges {
            let mut pos = a;
            while pos < b {
                let idx = pos / BLOCK_BYTES;
                let bs = idx * BLOCK_BYTES;
                let blen = map.block_len(idx);
                let inb = (pos - bs) as usize;
                let n = ((bs + blen) - pos).min(b - pos) as usize;
                if inb == 0 && n as u64 == blen {
                    if map.get(idx).is_some() {
                        map.set(idx, None);
                        changed += 1;
                    }
                } else if let Some(h) = map.get(idx) {
                    let mut cur = self.objects.get(&h).map_err(|e| format!("block {idx}: {e}"))?;
                    cur[inb..inb + n].fill(0);
                    if crate::fsutil::all_zero(&cur) {
                        map.set(idx, None);
                    } else {
                        let nh = self.objects.put(&cur).map_err(|e| e.to_string())?;
                        map.set(idx, Some(nh));
                    }
                    changed += 1;
                }
                pos += n as u64;
            }
        }
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        map.write_file(&self.disk_map_path(id))?;
        rep.blocks_changed = changed;
        rep.blocks_after = map.block_count();
        Ok(rep)
    }

    /// Trim the pool disk attached at (vmid, disk) (adapter).
    pub fn trim_free_space(&self, vmid: &str, disk: usize) -> Result<TrimReport, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.trim_disk_id(&id)
    }
}
