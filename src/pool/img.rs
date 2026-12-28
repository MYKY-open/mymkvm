//! Import raw/qcow2 images into the pool, export pool disks back to raw/qcow2 (R10 + pool flow).

use super::Pool;
use crate::fsutil;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Debug, Default)]
pub struct ImportReport {
    pub size: u64,
    pub chunks: usize,
    pub disk_size_changed: bool,
}

const FMT_RAW: &str = "raw";
const FMT_QCOW2: &str = "qcow2";

/// Sniff image format from the first bytes.
pub fn sniff_format(path: &Path) -> Result<&'static str, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut m = [0u8; 4];
    let n = f.read(&mut m).unwrap_or(0);
    if n == 4 && &m == b"QFI\xfb" {
        return Ok(FMT_QCOW2);
    }
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    if n < 4 {
        return Err("source image is empty or unreadable".into());
    }
    if ext.eq_ignore_ascii_case("qcow2") {
        return Ok(FMT_QCOW2);
    }
    Ok(FMT_RAW)
}

impl Pool {
    /// Import an image file into the named pool disk `id` (replaces current content).
    /// qcow2 is converted to a raw stream with qemu-img first.
    pub fn import_disk_id(&self, id: &str, src: &Path, qemu_img: &Path) -> Result<ImportReport, String> {
        let mut pd = self.read_disk(id)?;
        let old_size = self.load_disk_map(id).map(|m| m.size).unwrap_or(0);
        let fmt = sniff_format(src)?;
        let tmp_raw: Option<PathBuf>;
        let raw_path: PathBuf;
        if fmt == FMT_QCOW2 {
            let tmp = self.data_dir.join("images").join(format!(".import-{}-{}.raw", id, std::process::id()));
            std::fs::create_dir_all(tmp.parent().unwrap()).map_err(|e| e.to_string())?;
            let st = Command::new(qemu_img)
                .args(["convert", "-O", "raw", "-f", "qcow2"])
                .arg(src)
                .arg(&tmp)
                .status()
                .map_err(|e| format!("run qemu-img ({}): {e}", qemu_img.display()))?;
            if !st.success() {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!("qemu-img convert failed ({st})"));
            }
            raw_path = tmp.clone();
            tmp_raw = Some(tmp);
        } else {
            raw_path = src.to_path_buf();
            tmp_raw = None;
        }
        let mut f = File::open(&raw_path).map_err(|e| format!("{}: {e}", raw_path.display()))?;
        let res = self.import_stream(id, &mut f, old_size);
        if let Some(t) = tmp_raw {
            let _ = std::fs::remove_file(&t);
        }
        let (map, bytes, blocks) = res?;
        let mut changed = false;
        if map.size != old_size {
            pd.size_mb = map.size.div_ceil(1024 * 1024);
            self.save_disk(&pd)?;
            changed = true;
        }
        Ok(ImportReport { size: bytes, chunks: blocks, disk_size_changed: changed })
    }

    /// Import into the pool disk attached at (vmid, disk) (adapter).
    pub fn import_disk(&self, vmid: &str, disk: usize, src: &Path, qemu_img: &Path) -> Result<ImportReport, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.import_disk_id(&id, src, qemu_img)
    }

    /// Export a pool disk to raw or qcow2.
    pub fn export_disk_id(&self, id: &str, dest: &Path, qcow2: bool, qemu_img: &Path) -> Result<u64, String> {
        let map = self.load_disk_map(id)?;
        if let Some(p) = dest.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        // write raw stream into a temp file next to dest
        let raw_tmp = if qcow2 {
            self.data_dir.join("images").join(format!(".export-{}-{}.raw", id, std::process::id()))
        } else {
            dest.with_extension("tmp-export")
        };
        if let Some(p) = raw_tmp.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        {
            let f = File::create(&raw_tmp).map_err(|e| format!("{}: {e}", raw_tmp.display()))?;
            let mut w = std::io::BufWriter::new(f);
            let mut buf = vec![0u8; 1 << 20];
            let mut pos = 0u64;
            while pos < map.size {
                let n = ((map.size - pos) as usize).min(buf.len());
                map.read(&self.backing(), pos, &mut buf[..n]).map_err(|e| e.to_string())?;
                w.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                pos += n as u64;
            }
            w.flush().map_err(|e| e.to_string())?;
            w.into_inner().map_err(|e| e.to_string())?.sync_all().map_err(|e| e.to_string())?;
        }
        if qcow2 {
            let st = Command::new(qemu_img)
                .args(["convert", "-O", "qcow2", "-f", "raw"])
                .arg(&raw_tmp)
                .arg(dest)
                .status()
                .map_err(|e| format!("run qemu-img ({}): {e}", qemu_img.display()))?;
            let _ = std::fs::remove_file(&raw_tmp);
            if !st.success() {
                return Err(format!("qemu-img convert failed ({st})"));
            }
        } else {
            std::fs::rename(&raw_tmp, dest).map_err(|e| e.to_string())?;
            fsutil::sync_dir(dest.parent().unwrap_or(Path::new("."))).ok();
        }
        Ok(map.size)
    }

    /// Export the pool disk attached at (vmid, disk) (adapter).
    pub fn export_disk(&self, vmid: &str, disk: usize, dest: &Path, qcow2: bool, qemu_img: &Path) -> Result<u64, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.export_disk_id(&id, dest, qcow2, qemu_img)
    }

    /// Replace a pool disk's content by importing a raw stream (used by import + tests).
    pub fn import_raw_reader_id<R: Read>(&self, id: &str, reader: &mut R) -> Result<ImportReport, String> {
        let mut pd = self.read_disk(id)?;
        let old_size = self.load_disk_map(id).map(|m| m.size).unwrap_or(0);
        let (map, bytes, blocks) = self.import_stream(id, reader, old_size)?;
        let mut changed = false;
        if map.size != old_size {
            pd.size_mb = map.size.div_ceil(1024 * 1024);
            self.save_disk(&pd)?;
            changed = true;
        }
        Ok(ImportReport { size: bytes, chunks: blocks, disk_size_changed: changed })
    }

    /// Import a raw stream into the pool disk attached at (vmid, disk) (adapter).
    pub fn import_raw_reader<R: Read>(&self, vmid: &str, disk: usize, reader: &mut R) -> Result<ImportReport, String> {
        let meta = self.read_meta(vmid)?;
        let id = self.vm_disk_id(&meta, disk)?;
        self.import_raw_reader_id(&id, reader)
    }

    /// Read a raw stream into 64 KiB blocks: all-zero blocks are skipped, every other block is
    /// written once as a content-addressed object. Returns (map, bytes read, blocks stored).
    pub(crate) fn import_stream<R: Read>(&self, id: &str, reader: &mut R, keep_size: u64) -> Result<(super::map::BlockMap, u64, usize), String> {
        use super::map::{BlockMap, BLOCK_BYTES};
        let mut map = BlockMap::new(keep_size.max(1));
        let mut buf = vec![0u8; BLOCK_BYTES as usize];
        let mut pos = 0u64;
        let mut idx = 0u64;
        let mut stored = 0usize;
        loop {
            let mut have = 0usize;
            while have < buf.len() {
                let n = reader.read(&mut buf[have..]).map_err(|e| format!("read image: {e}"))?;
                if n == 0 {
                    break;
                }
                have += n;
            }
            if have == 0 {
                break;
            }
            let piece = &buf[..have];
            if !crate::fsutil::all_zero(piece) {
                let h = self.objects.put_nosync(piece).map_err(|e| e.to_string())?;
                map.blocks.push((idx, h));
                stored += 1;
            }
            pos += have as u64;
            idx += 1;
            if have < buf.len() {
                break;
            }
        }
        if pos > map.size {
            map.size = pos;
        }
        map.validate()?;
        self.objects.flush().map_err(|e| format!("flush objects: {e}"))?;
        map.write_file(&self.disk_map_path(id))?;
        Ok((map, pos, stored))
    }
}

/// Resolve qemu-img: built qemu install first, then system PATH.
pub fn resolve_qemu_img(data_dir: &Path) -> PathBuf {
    let built = data_dir.join("qemu").join("inst").join("bin").join("qemu-img");
    if built.is_file() {
        return built;
    }
    PathBuf::from("qemu-img")
}


