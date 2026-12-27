//! Content-addressed object store: one immutable compressed chunk per object file.
//! Object file = `[magic "MKV1"][algo u8][reserved 3][raw_len u64 LE][comp_len u64 LE][payload]`.
//! Id = BLAKE3(plaintext).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub type Hash = [u8; 32];

pub const OBJ_MAGIC: &[u8; 4] = b"MKV1";
pub const ALGO_ZSTD: u8 = 1;
pub const MAX_OBJ_HEADER: usize = 24;

#[derive(Debug)]
pub enum ObjectError {
    Io(std::io::Error),
    /// Hash exists but the stored length differs from the content we tried to store.
    Collision { hash: Hash, stored_len: u64, new_len: u64 },
    Corrupt { hash: Hash, why: String },
}

impl std::fmt::Display for ObjectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ObjectError::Io(e) => write!(f, "io: {e}"),
            ObjectError::Collision { hash, stored_len, new_len } => write!(
                f,
                "HASH COLLISION ALARM: object {} stored raw_len {stored_len} != new raw_len {new_len}",
                hex(hash)
            ),
            ObjectError::Corrupt { hash, why } => write!(f, "corrupt object {}: {why}", hex(hash)),
        }
    }
}
impl std::error::Error for ObjectError {}
impl From<std::io::Error> for ObjectError {
    fn from(e: std::io::Error) -> Self {
        ObjectError::Io(e)
    }
}

pub fn hex(h: &Hash) -> String {
    let mut s = String::with_capacity(64);
    for b in h {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub fn unhex(s: &str) -> Option<Hash> {
    if s.len() != 64 {
        return None;
    }
    let mut h = [0u8; 32];
    for i in 0..32 {
        h[i] = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(h)
}

pub fn hash_of(data: &[u8]) -> Hash {
    *blake3::hash(data).as_bytes()
}

#[derive(Clone)]
pub struct ObjectStore {
    root: PathBuf,
    zstd_level: i32,
}

impl ObjectStore {
    pub fn new(root: impl Into<PathBuf>) -> ObjectStore {
        ObjectStore { root: root.into(), zstd_level: 3 }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn set_zstd_level(&mut self, l: i32) {
        self.zstd_level = l;
    }

    pub fn path_for(&self, hash: &Hash) -> PathBuf {
        let s = hex(hash);
        self.root.join(&s[..2]).join(&s)
    }

    pub fn exists(&self, hash: &Hash) -> bool {
        self.path_for(hash).is_file()
    }

    /// Store plaintext chunk. Returns its content hash. Dedupes if already present.
    pub fn put(&self, raw: &[u8]) -> Result<Hash, ObjectError> {
        let hash = hash_of(raw);
        let path = self.path_for(&hash);
        if path.is_file() {
            // verify same length (collision alarm); header check only.
            // A corrupt/short file (e.g. crash between rename and flush) is simply rewritten.
            if let Ok((stored_len, _)) = read_header_existing(&path, &hash) {
                if stored_len != raw.len() as u64 {
                    return Err(ObjectError::Collision { hash, stored_len, new_len: raw.len() as u64 });
                }
                return Ok(hash);
            }
        }
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let comp = zstd::bulk::compress(raw, self.zstd_level).map_err(|e| ObjectError::Corrupt {
            hash,
            why: format!("zstd compress: {e}"),
        })?;
        let mut buf = Vec::with_capacity(MAX_OBJ_HEADER + comp.len());
        buf.extend_from_slice(OBJ_MAGIC);
        buf.push(ALGO_ZSTD);
        buf.extend_from_slice(&[0u8; 3]);
        buf.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(comp.len() as u64).to_le_bytes());
        buf.extend_from_slice(&comp);
        crate::fsutil::atomic_write(&path, &buf)?;
        Ok(hash)
    }

    /// Store plaintext chunk without fsyncing it. Bulk-writer fast path (fold/import):
    /// call [`ObjectStore::flush`] once before publishing a map that references these objects.
    /// Per-object `fsync` on f2fs costs tens of ms; a single `syncfs` at commit is ~100x cheaper.
    pub fn put_nosync(&self, raw: &[u8]) -> Result<Hash, ObjectError> {
        let hash = hash_of(raw);
        let path = self.path_for(&hash);
        if path.is_file() {
            // corrupt/short leftover (crash between rename and flush) is rewritten in place
            if let Ok((stored_len, _)) = read_header_existing(&path, &hash) {
                if stored_len != raw.len() as u64 {
                    return Err(ObjectError::Collision { hash, stored_len, new_len: raw.len() as u64 });
                }
                return Ok(hash);
            }
        }
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let comp = zstd::bulk::compress(raw, self.zstd_level).map_err(|e| ObjectError::Corrupt {
            hash,
            why: format!("zstd compress: {e}"),
        })?;
        let mut buf = Vec::with_capacity(MAX_OBJ_HEADER + comp.len());
        buf.extend_from_slice(OBJ_MAGIC);
        buf.push(ALGO_ZSTD);
        buf.extend_from_slice(&[0u8; 3]);
        buf.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        buf.extend_from_slice(&(comp.len() as u64).to_le_bytes());
        buf.extend_from_slice(&comp);
        let tmp = dir.join(format!(
            ".{}.tmp.{}.{}",
            hex(&hash),
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(&buf)?;
        }
        fs::rename(&tmp, &path)?;
        Ok(hash)
    }

    /// Flush every pending object write with one `syncfs` over the pool filesystem.
    pub fn flush(&self) -> Result<(), ObjectError> {
        use std::os::unix::io::AsRawFd;
        let f = fs::File::open(&self.root)?;
        if unsafe { libc::syncfs(f.as_raw_fd()) } != 0 {
            return Err(ObjectError::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Fetch and decompress a chunk, verifying its hash.
    pub fn get(&self, hash: &Hash) -> Result<Vec<u8>, ObjectError> {
        let path = self.path_for(hash);
        let bytes = fs::read(&path).map_err(|e| ObjectError::Corrupt {
            hash: *hash,
            why: format!("missing/unreadable ({}): {e}", path.display()),
        })?;
        if bytes.len() < MAX_OBJ_HEADER {
            return Err(ObjectError::Corrupt { hash: *hash, why: "file shorter than header".into() });
        }
        if &bytes[0..4] != OBJ_MAGIC {
            return Err(ObjectError::Corrupt { hash: *hash, why: "bad magic".into() });
        }
        let algo = bytes[4];
        let raw_len = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
        let comp_len = u64::from_le_bytes(bytes[16..24].try_into().unwrap()) as usize;
        let payload = &bytes[MAX_OBJ_HEADER..];
        if payload.len() != comp_len {
            return Err(ObjectError::Corrupt {
                hash: *hash,
                why: format!("payload len {} != header comp_len {comp_len}", payload.len()),
            });
        }
        let raw = match algo {
            ALGO_ZSTD => zstd::bulk::decompress(payload, raw_len).map_err(|e| ObjectError::Corrupt {
                hash: *hash,
                why: format!("zstd decompress: {e}"),
            })?,
            other => return Err(ObjectError::Corrupt { hash: *hash, why: format!("unknown algo {other}") }),
        };
        if raw.len() != raw_len {
            return Err(ObjectError::Corrupt {
                hash: *hash,
                why: format!("decompressed len {} != header raw_len {raw_len}", raw.len()),
            });
        }
        if hash_of(&raw) != *hash {
            return Err(ObjectError::Corrupt { hash: *hash, why: "content hash mismatch".into() });
        }
        Ok(raw)
    }

    pub fn size_of(&self, hash: &Hash) -> u64 {
        fs::metadata(self.path_for(hash)).map(|m| m.len()).unwrap_or(0)
    }

    pub fn remove(&self, hash: &Hash) -> Result<(), ObjectError> {
        let p = self.path_for(hash);
        match fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // prune empty fan-out dir
        if let Some(d) = p.parent() {
            let _ = fs::remove_dir(d);
        }
        Ok(())
    }

    /// All object files: (hash, file size).
    pub fn list(&self) -> Vec<(Hash, u64)> {
        let mut out = Vec::new();
        let Ok(rd) = fs::read_dir(&self.root) else { return out };
        for de in rd.flatten() {
            let p = de.path();
            if !p.is_dir() {
                continue;
            }
            let Ok(inner) = fs::read_dir(&p) else { continue };
            for fe in inner.flatten() {
                let fp = fe.path();
                if !fp.is_file() {
                    continue;
                }
                let name = fe.file_name();
                let name = name.to_string_lossy();
                if let Some(h) = unhex(&name) {
                    let len = fe.metadata().map(|m| m.len()).unwrap_or(0);
                    out.push((h, len));
                }
            }
        }
        out
    }
}

fn read_header_existing(path: &Path, hash: &Hash) -> Result<(u64, u64), ObjectError> {
    use std::io::Read;
    let mut f = fs::File::open(path)?;
    let mut hdr = [0u8; MAX_OBJ_HEADER];
    f.read_exact(&mut hdr).map_err(|_| ObjectError::Corrupt { hash: *hash, why: "short existing object".into() })?;
    if &hdr[0..4] != OBJ_MAGIC {
        return Err(ObjectError::Corrupt { hash: *hash, why: "existing object bad magic".into() });
    }
    let raw_len = u64::from_le_bytes(hdr[8..16].try_into().unwrap());
    let comp_len = u64::from_le_bytes(hdr[16..24].try_into().unwrap());
    Ok((raw_len, comp_len))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(name: &str) -> ObjectStore {
        let d = std::env::temp_dir().join(format!("mymkvm-obj-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        ObjectStore::new(&d)
    }

    #[test]
    fn put_get_roundtrip() {
        let s = tmp_store("rt");
        let data = b"hello chunk content repeated repeated repeated".repeat(200);
        let h = s.put(&data).unwrap();
        assert!(s.exists(&h));
        let back = s.get(&h).unwrap();
        assert_eq!(back, data);
        let _ = fs::remove_dir_all(s.root());
    }

    #[test]
    fn dedup_same_content_same_object() {
        let s = tmp_store("dd");
        let data = vec![7u8; 100_000];
        let h1 = s.put(&data).unwrap();
        let h2 = s.put(&data).unwrap();
        assert_eq!(h1, h2);
        assert_eq!(s.list().len(), 1);
        let _ = fs::remove_dir_all(s.root());
    }

    #[test]
    fn compression_actually_shrinks() {
        let s = tmp_store("cm");
        let data = vec![0xABu8; 64 * 1024];
        let h = s.put(&data).unwrap();
        assert!(s.size_of(&h) < 1024, "zstd should crush repeated bytes, size={}", s.size_of(&h));
        assert_eq!(s.get(&h).unwrap(), data);
        let _ = fs::remove_dir_all(s.root());
    }

    #[test]
    fn corruption_detected() {
        let s = tmp_store("corrupt");
        let data = b"some data that will be corrupted".repeat(10);
        let h = s.put(&data).unwrap();
        // flip a byte in the payload
        let p = s.path_for(&h);
        let mut bytes = fs::read(&p).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        fs::write(&p, &bytes).unwrap();
        assert!(matches!(s.get(&h), Err(ObjectError::Corrupt { .. })));
        let _ = fs::remove_dir_all(s.root());
    }

    #[test]
    fn corrupt_leftover_object_is_rewritten() {
        let s = tmp_store("rewrite");
        let data = b"chunk that survived a crash test".repeat(50);
        let h = s.put(&data).unwrap();
        // simulate a crash between rename and flush: file exists but is short/garbage
        fs::write(s.path_for(&h), b"short").unwrap();
        assert!(s.get(&h).is_err());
        let h2 = s.put(&data).unwrap();
        assert_eq!(h, h2);
        assert_eq!(s.get(&h).unwrap(), data);
        // same for the bulk writer path
        fs::write(s.path_for(&h), b"garbage-not-an-object").unwrap();
        let h3 = s.put_nosync(&data).unwrap();
        assert_eq!(h, h3);
        assert_eq!(s.get(&h).unwrap(), data);
        let _ = fs::remove_dir_all(s.root());
    }

    #[test]
    fn hex_roundtrip() {
        let h = hash_of(b"x");
        assert_eq!(unhex(&hex(&h)).unwrap(), h);
    }
}
