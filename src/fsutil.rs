//! Small filesystem helpers: atomic writes, flock-based pool lock, free space,
//! cleanup of stale temp files.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

/// Write `bytes` to `path` atomically: temp file in same dir, fsync, rename, fsync dir.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    sync_dir(dir)?;
    Ok(())
}

/// Write a file from a streaming reader via temp + rename.
pub fn atomic_write_from<R: Read>(path: &Path, mut r: R) -> io::Result<u64> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(
        ".{}.tmp.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        std::process::id()
    ));
    let mut total = 0u64;
    {
        let mut f = std::io::BufWriter::new(File::create(&tmp)?);
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = r.read(&mut buf)?;
            if n == 0 {
                break;
            }
            f.write_all(&buf[..n])?;
            total += n as u64;
        }
        f.flush()?;
        f.into_inner().map_err(|e| e.into_error())?.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    sync_dir(dir)?;
    Ok(total)
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
    Ok(())
}

/// Recursive cleanup of `.*.tmp.*` leftovers (objects/<aa>/, vms/<vmid>/, snapshots/, ...).
pub fn cleanup_tmp_tree(dir: &Path) {
    cleanup_tmp_tree_depth(dir, 0);
}

fn cleanup_tmp_tree_depth(dir: &Path, depth: usize) {
    if depth > 6 {
        return;
    }
    cleanup_tmp(dir);
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            cleanup_tmp_tree_depth(&p, depth + 1);
        }
    }
}

/// Remove `.*.tmp.<pid>` leftovers and explicit `.tmp` files in one directory (non-recursive).
pub fn cleanup_tmp(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.contains(".tmp.") {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Recursive size of a directory in bytes.
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    for e in rd.flatten() {
        let p = e.path();
        match e.metadata() {
            Ok(m) if m.is_dir() => total += dir_size(&p),
            Ok(m) => total += m.len(),
            Err(_) => {}
        }
    }
    total
}

/// Free bytes available on the filesystem containing `path`.
pub fn free_space(path: &Path) -> u64 {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = CString::new(path.as_os_str().as_bytes()) else { return 0 };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return 0;
    }
    (st.f_bavail as u64).saturating_mul(st.f_frsize as u64)
}

/// flock-based lock on `data/run/pool.lock`.
/// Running VMs / folds hold shared; GC/repack hold exclusive.
pub struct PoolLock {
    file: File,
    _exclusive: bool,
}

impl PoolLock {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("run").join("pool.lock")
    }

    /// Acquire shared lock, blocking.
    pub fn shared(data_dir: &Path) -> io::Result<PoolLock> {
        Self::acquire(data_dir, libc::LOCK_SH)
    }

    /// Try exclusive lock without blocking. Fails if any shared holder exists.
    pub fn try_exclusive(data_dir: &Path) -> io::Result<PoolLock> {
        Self::try_lock(data_dir, libc::LOCK_EX)
    }

    /// Try shared lock without blocking. Fails if an exclusive holder (GC) exists.
    pub fn try_shared(data_dir: &Path) -> io::Result<PoolLock> {
        Self::try_lock(data_dir, libc::LOCK_SH)
    }

    /// Blocking exclusive lock (tests).
    pub fn exclusive(data_dir: &Path) -> io::Result<PoolLock> {
        Self::acquire(data_dir, libc::LOCK_EX)
    }

    fn open(data_dir: &Path) -> io::Result<File> {
        let p = Self::path(data_dir);
        if let Some(d) = p.parent() {
            fs::create_dir_all(d)?;
        }
        OpenOptions::new().create(true).read(true).write(true).open(&p)
    }

    fn acquire(data_dir: &Path, op: i32) -> io::Result<PoolLock> {
        let file = Self::open(data_dir)?;
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
            if rc == 0 {
                return Ok(PoolLock { file, _exclusive: op == libc::LOCK_EX });
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    fn try_lock(data_dir: &Path, op: i32) -> io::Result<PoolLock> {
        let file = Self::open(data_dir)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), op | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(PoolLock { file, _exclusive: op == libc::LOCK_EX });
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::WouldBlock {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "pool is busy (a VM is running or another operation is in progress)",
            ));
        }
        Err(err)
    }
}

impl Drop for PoolLock {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Fill a buffer with zeros.
pub fn fill_zero(buf: &mut [u8]) {
    buf.fill(0);
}

/// True if every byte is zero.
pub fn all_zero(buf: &[u8]) -> bool {
    let mut chunks = buf.chunks_exact(8);
    for c in &mut chunks {
        if u64::from_ne_bytes(c.try_into().unwrap()) != 0 {
            return false;
        }
    }
    chunks.remainder().iter().all(|&b| b == 0)
}

/// Read exactly `buf.len()` bytes at `off` via pread (thread-safe, no seek).
pub fn pread_exact(f: &File, off: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut done = 0;
    while done < buf.len() {
        let n = f.read_at(&mut buf[done..], off + done as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("short read at offset {off} (wanted {} bytes, got {done})", buf.len()),
            ));
        }
        done += n;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces() {
        let d = std::env::temp_dir().join(format!("mymkvm-fsu-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let p = d.join("x.toml");
        atomic_write(&p, b"one").unwrap();
        atomic_write(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn flock_conflict() {
        let d = std::env::temp_dir().join(format!("mymkvm-lock-{}", std::process::id()));
        fs::create_dir_all(d.join("run")).unwrap();
        let sh = PoolLock::shared(&d).unwrap();
        // exclusive must fail while shared held (same process, separate fd -> separate file description)
        assert!(PoolLock::try_exclusive(&d).is_err());
        drop(sh);
        let ex = PoolLock::try_exclusive(&d).unwrap();
        drop(ex);
        let _ = fs::remove_dir_all(&d);
    }
    #[test]
    fn cleanup_tmp_tree_removes_nested_temp_files() {
        let d = std::env::temp_dir().join(format!("mymkvm-cleanup-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let nested = d.join("objects").join("ab");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join(".deadbeef.tmp.123.4"), b"x").unwrap();
        fs::write(nested.join("keepme"), b"y").unwrap();
        fs::write(d.join(".manifest.tmp.9"), b"z").unwrap();
        cleanup_tmp_tree(&d);
        assert!(!nested.join(".deadbeef.tmp.123.4").exists());
        assert!(!d.join(".manifest.tmp.9").exists());
        assert!(nested.join("keepme").exists());
        let _ = fs::remove_dir_all(&d);
    }

}
