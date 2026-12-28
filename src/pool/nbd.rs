//! In-process NBD server: QEMU connects to `data/run/<vmid>.nbd` (unix socket) over the
//! fixed-newstyle NBD protocol (hand-rolled, no external crate).
//!
//! Write-back compressed block pool: guest writes are absorbed in an in-RAM dirty buffer
//! (bounded, default 256 MiB); commits (guest FLUSH in safe mode / debounce / stop / buffer
//! full) zstd-compress each touched 64 KiB block into a content-addressed object (dedup:
//! identical blocks are written once) and atomically rewrite the block map. Reads serve
//! dirty blocks from RAM and committed blocks from objects (through the LRU block cache).

use super::cache::ChunkCache;
use super::map::{fetch_block, Backing, BlockMap, BLOCK_BYTES};
use super::object::ObjectStore;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const MAX_XFER: u64 = 32 << 20;
/// Shared decompressed-block cache per NBD connection (reads).
const CHUNK_CACHE_BYTES: usize = 128 << 20;
/// Default write-back buffer cap per disk (plaintext bytes); reaching it commits early.
pub const DIRTY_CAP_BYTES: u64 = 256 << 20;
/// Debounced flush mode commits at most this often.
const FLUSH_DEBOUNCE: Duration = Duration::from_secs(5);

/// How guest FLUSH requests are handled (see `VmMeta::disk_flush`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushMode {
    /// Commit dirty blocks + fsync on every guest flush (default, durable).
    Safe,
    /// Acknowledge flushes without committing — fast on slow USB, loses recent data on power loss.
    Lazy,
    /// Commit at most every FLUSH_DEBOUNCE seconds.
    Debounce,
}

impl FlushMode {
    pub fn parse(s: &str) -> FlushMode {
        match s.trim() {
            "lazy" => FlushMode::Lazy,
            "debounce" => FlushMode::Debounce,
            _ => FlushMode::Safe,
        }
    }
}

// protocol constants
const NBD_MAGIC: &[u8; 8] = b"NBDMAGIC";
const IHAVEOPT: u64 = 0x4948_4156_454F_5054;
const NBD_REQUEST_MAGIC: u32 = 0x2560_9513;
const NBD_REPLY_MAGIC: u32 = 0x6744_6698;
const NBD_REP_MAGIC: u64 = 0x0003_e889_0455_65a9;

const CMD_READ: u16 = 0;
const CMD_WRITE: u16 = 1;
const CMD_DISC: u16 = 2;
const CMD_FLUSH: u16 = 3;
const CMD_TRIM: u16 = 4;
const CMD_CACHE: u16 = 5;
const CMD_WRITE_ZEROES: u16 = 6;

const OPT_EXPORT_NAME: u32 = 1;
const OPT_ABORT: u32 = 2;
const OPT_LIST: u32 = 3;
const OPT_INFO: u32 = 6;
const OPT_GO: u32 = 7;

const REP_ACK: u32 = 1;
const REP_SERVER: u32 = 2;
const REP_INFO: u32 = 3;
const REP_ERR_UNSUP: u32 = 0x8000_0001;
const REP_ERR_INVALID: u32 = 0x8000_0003;
const REP_ERR_UNKNOWN: u32 = 0x8000_0006;

const INFO_EXPORT: u16 = 0;
const INFO_BLOCK_SIZE: u16 = 3;

const EIO: u32 = 5;
const EINVAL: u32 = 22;
const EROFS: u32 = 30;

/// NBD_FLAG_HAS_FLAGS | SEND_FLUSH | SEND_TRIM | SEND_WRITE_ZEROES | CAN_MULTI_CONN
const EXPORT_FLAGS: u16 = 1 | 4 | 32 | 64 | 256;
/// NBD_FLAG_HAS_FLAGS | READ_ONLY | SEND_FLUSH | CAN_MULTI_CONN
const EXPORT_FLAGS_RO: u16 = 1 | 2 | 4 | 256;

// ---------- live disk (write-back block cache) ----------

struct LiveState {
    map: BlockMap,
    /// block idx -> Some(full plaintext block) | None (block zeroed in buffer)
    dirty: BTreeMap<u64, Option<Vec<u8>>>,
    dirty_bytes: u64,
}

pub struct LiveDisk {
    pub export: String,
    pub disk_idx: usize,
    /// Read-only export (shared read-only attachment): rejects writes/trim, advertises READ_ONLY.
    pub readonly: bool,
    map_path: PathBuf,
    store: ObjectStore,
    flush_mode: FlushMode,
    last_commit: Mutex<Instant>,
    /// Write-back buffer cap (plaintext bytes); exceeding it commits synchronously.
    pub dirty_cap: u64,
    state: RwLock<LiveState>,
}

impl LiveDisk {
    /// Open a live disk over a committed block map; commits rewrite `map_path`.
    pub fn new_mode(
        export: String,
        disk_idx: usize,
        map: BlockMap,
        map_path: PathBuf,
        store: ObjectStore,
        flush_mode: FlushMode,
        readonly: bool,
    ) -> io::Result<Arc<LiveDisk>> {
        Ok(Arc::new(LiveDisk {
            export,
            disk_idx,
            readonly,
            map_path,
            store,
            flush_mode,
            // make sure the first debounce flush really commits
            last_commit: Mutex::new(Instant::now() - FLUSH_DEBOUNCE - Duration::from_secs(1)),
            dirty_cap: DIRTY_CAP_BYTES,
            state: RwLock::new(LiveState { map, dirty: BTreeMap::new(), dirty_bytes: 0 }),
        }))
    }

    pub fn new(
        export: String,
        disk_idx: usize,
        map: BlockMap,
        map_path: PathBuf,
        store: ObjectStore,
        flush_mode: FlushMode,
    ) -> io::Result<Arc<LiveDisk>> {
        Self::new_mode(export, disk_idx, map, map_path, store, flush_mode, false)
    }

    pub fn size(&self) -> u64 {
        self.state.read().unwrap().map.size
    }

    pub fn dirty_bytes(&self) -> u64 {
        self.state.read().unwrap().dirty_bytes
    }

    /// Pending (uncommitted) block count.
    pub fn dirty_blocks(&self) -> usize {
        self.state.read().unwrap().dirty.len()
    }

    fn set_dirty(st: &mut LiveState, idx: u64, val: Option<Vec<u8>>, blen: u64) {
        let old = st.dirty.get(&idx).map(|v| v.as_ref().map(|b| b.len() as u64).unwrap_or(blen));
        let new = val.as_ref().map(|b| b.len() as u64).unwrap_or(blen);
        match val {
            Some(v) => {
                st.dirty.insert(idx, Some(v));
            }
            None => {
                if st.map.get(idx).is_some() {
                    st.dirty.insert(idx, None);
                } else {
                    st.dirty.remove(&idx);
                }
            }
        }
        st.dirty_bytes = st.dirty_bytes.saturating_sub(old.unwrap_or(0)) + if st.dirty.contains_key(&idx) { new } else { 0 };
    }

    /// Current content of block `idx` (dirty buffer first, then committed map, else zeros).
    fn current_block(&self, st: &LiveState, idx: u64) -> Result<Vec<u8>, String> {
        let blen = st.map.block_len(idx) as usize;
        match st.dirty.get(&idx) {
            Some(Some(v)) => Ok(v.clone()),
            Some(None) => Ok(vec![0u8; blen]),
            None => match st.map.get(idx) {
                Some(h) => {
                    let b = fetch_block(&self.store, None, &h)?;
                    if b.len() != blen {
                        return Err(format!("block {idx}: stored len {} != expected {blen}", b.len()));
                    }
                    Ok(b.as_ref().clone())
                }
                None => Ok(vec![0u8; blen]),
            },
        }
    }

    pub fn read(&self, off: u64, buf: &mut [u8], cache: &ChunkCache) -> Result<(), String> {
        let end = off.checked_add(buf.len() as u64).ok_or("read offset overflow")?;
        let st = self.state.read().map_err(|_| "disk lock poisoned".to_string())?;
        if end > st.map.size {
            return Err(format!("read [{off}, {end}) beyond disk size {}", st.map.size));
        }
        let bk = Backing { objects: &self.store };
        let mut pos = off;
        let mut done = 0usize;
        while pos < end {
            let idx = pos / BLOCK_BYTES;
            let block_start = idx * BLOCK_BYTES;
            let blen = st.map.block_len(idx);
            let in_block = (pos - block_start) as usize;
            let n = ((block_start + blen) - pos).min(end - pos) as usize;
            match st.dirty.get(&idx) {
                Some(Some(v)) => buf[done..done + n].copy_from_slice(&v[in_block..in_block + n]),
                Some(None) => buf[done..done + n].fill(0),
                None => match st.map.get(idx) {
                    None => buf[done..done + n].fill(0),
                    Some(h) => {
                        let block = fetch_block(&self.store, Some(cache), &h).map_err(|e| format!("block {idx}: {e}"))?;
                        if block.len() as u64 != blen {
                            return Err(format!("block {idx}: stored len {} != expected {blen}", block.len()));
                        }
                        buf[done..done + n].copy_from_slice(&block[in_block..in_block + n]);
                    }
                },
            }
            pos += n as u64;
            done += n;
        }
        let _ = bk;
        Ok(())
    }

    pub fn write(&self, off: u64, data: &[u8]) -> Result<(), String> {
        if self.readonly {
            return Err("disk is attached read-only".into());
        }
        let end = off.checked_add(data.len() as u64).ok_or("offset overflow")?;
        let mut st = self.state.write().map_err(|_| "disk lock poisoned".to_string())?;
        if end > st.map.size {
            return Err("write beyond disk size".into());
        }
        let mut pos = off;
        let mut done = 0usize;
        while pos < end {
            let idx = pos / BLOCK_BYTES;
            let block_start = idx * BLOCK_BYTES;
            let blen = st.map.block_len(idx);
            let in_block = (pos - block_start) as usize;
            let n = ((block_start + blen) - pos).min(end - pos) as usize;
            let mut cur = self.current_block(&st, idx)?;
            cur[in_block..in_block + n].copy_from_slice(&data[done..done + n]);
            let val = if crate::fsutil::all_zero(&cur) { None } else { Some(cur) };
            Self::set_dirty(&mut st, idx, val, blen);
            pos += n as u64;
            done += n;
        }
        if st.dirty_bytes > self.dirty_cap {
            self.commit_locked(&mut st)?;
        }
        Ok(())
    }

    /// TRIM / WRITE_ZEROES: zero the range in the write-back buffer (no object written yet).
    pub fn zero(&self, off: u64, len: u64) -> Result<(), String> {
        if self.readonly {
            return Err("disk is attached read-only".into());
        }
        let end = off.checked_add(len).ok_or("offset overflow")?;
        let mut st = self.state.write().map_err(|_| "disk lock poisoned".to_string())?;
        if end > st.map.size {
            return Err("trim beyond disk size".into());
        }
        if len == 0 {
            return Ok(());
        }
        let mut pos = off;
        while pos < end {
            let idx = pos / BLOCK_BYTES;
            let block_start = idx * BLOCK_BYTES;
            let blen = st.map.block_len(idx);
            let in_block = (pos - block_start) as usize;
            let n = ((block_start + blen) - pos).min(end - pos) as usize;
            if in_block == 0 && n as u64 == blen {
                Self::set_dirty(&mut st, idx, None, blen);
            } else {
                let mut cur = self.current_block(&st, idx)?;
                cur[in_block..in_block + n].fill(0);
                let val = if crate::fsutil::all_zero(&cur) { None } else { Some(cur) };
                Self::set_dirty(&mut st, idx, val, blen);
            }
            pos += n as u64;
        }
        if st.dirty_bytes > self.dirty_cap {
            self.commit_locked(&mut st)?;
        }
        Ok(())
    }

    pub fn flush(&self) -> io::Result<()> {
        if self.readonly {
            return Ok(());
        }
        match self.flush_mode {
            FlushMode::Lazy => Ok(()),
            FlushMode::Debounce => {
                let last = self.last_commit.lock().unwrap();
                if last.elapsed() < FLUSH_DEBOUNCE {
                    return Ok(());
                }
                drop(last);
                self.commit().map_err(io::Error::other).map(|_| ())
            }
            FlushMode::Safe => self.commit().map_err(io::Error::other).map(|_| ()),
        }
    }

    /// Commit dirty blocks: compress each touched block into an object (dedup: identical
    /// plaintext blocks are written once), fsync objects, atomically rewrite the map.
    /// Returns the number of blocks written/cleared.
    pub fn commit(&self) -> Result<u64, String> {
        if self.readonly {
            return Ok(0);
        }
        let mut st = self.state.write().map_err(|_| "disk lock poisoned".to_string())?;
        if st.dirty.is_empty() {
            return Ok(0);
        }
        self.commit_locked(&mut st)
    }

    fn commit_locked(&self, st: &mut LiveState) -> Result<u64, String> {
        let dirty = std::mem::take(&mut st.dirty);
        let saved_bytes = st.dirty_bytes;
        st.dirty_bytes = 0;
        let res: Result<u64, String> = (|| {
            let mut new_map = st.map.clone();
            let mut changes = 0u64;
            for (idx, val) in &dirty {
                match val {
                    None => {
                        if new_map.get(*idx).is_some() {
                            new_map.set(*idx, None);
                            changes += 1;
                        }
                    }
                    Some(data) => {
                        let h = self.store.put_nosync(data).map_err(|e| format!("put block {idx}: {e}"))?;
                        if new_map.get(*idx) != Some(h) {
                            new_map.set(*idx, Some(h));
                            changes += 1;
                        }
                    }
                }
            }
            self.store.flush().map_err(|e| format!("flush objects: {e}"))?;
            new_map.validate()?;
            new_map.write_file(&self.map_path)?;
            st.map = new_map;
            Ok(changes)
        })();
        match res {
            Ok(n) => {
                *self.last_commit.lock().unwrap() = Instant::now();
                Ok(n)
            }
            Err(e) => {
                // keep the dirty data so nothing is lost in memory; a retry can commit it
                st.dirty = dirty;
                st.dirty_bytes = saved_bytes;
                Err(e)
            }
        }
    }
}

// ---------- NBD server ----------

pub struct NbdServer {
    pub socket: PathBuf,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    conn_streams: Arc<Mutex<Vec<UnixStream>>>,
    conn_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl NbdServer {
    /// Bind the unix socket and start the accept thread.
    pub fn start(socket: PathBuf, disks: Vec<Arc<LiveDisk>>) -> io::Result<NbdServer> {
        let _ = fs::remove_file(&socket);
        if let Some(p) = socket.parent() {
            fs::create_dir_all(p)?;
        }
        let listener = UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let conn_streams = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
        let conn_streams2 = conn_streams.clone();
        let conn_threads = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));
        let conn_threads2 = conn_threads.clone();
        let disks = Arc::new(disks);
        let join = std::thread::spawn(move || {
            loop {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Ok(c) = stream.try_clone() {
                            conn_streams2.lock().unwrap().push(c);
                        }
                        let disks = disks.clone();
                        let h = std::thread::spawn(move || {
                            let _ = handle_conn(stream, &disks);
                        });
                        conn_threads2.lock().unwrap().push(h);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(NbdServer { socket, stop, join: Some(join), conn_streams, conn_threads })
    }

    /// Stop accepting, shut down live connections, join threads, remove socket file.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(s) = UnixStream::connect(&self.socket) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        for s in self.conn_streams.lock().unwrap().drain(..) {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        let threads: Vec<_> = self.conn_threads.lock().unwrap().drain(..).collect();
        for h in threads {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.socket);
    }
}

impl Drop for NbdServer {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------- protocol ----------

fn read_u32_be<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn write_option_reply<W: Write>(w: &mut W, opt: u32, rep_type: u32, data: &[u8]) -> io::Result<()> {
    w.write_all(&NBD_REP_MAGIC.to_be_bytes())?;
    w.write_all(&opt.to_be_bytes())?;
    w.write_all(&rep_type.to_be_bytes())?;
    w.write_all(&(data.len() as u32).to_be_bytes())?;
    w.write_all(data)?;
    w.flush()
}

fn handle_conn(stream: UnixStream, disks: &[Arc<LiveDisk>]) -> io::Result<()> {
    let mut w = stream.try_clone()?;
    let mut r = BufReader::new(stream);
    // server handshake
    w.write_all(NBD_MAGIC)?;
    w.write_all(&IHAVEOPT.to_be_bytes())?;
    w.write_all(&0x0003u16.to_be_bytes())?; // FIXED_NEWSTYLE | NO_ZEROES
    w.flush()?;

    let cflags = read_u32_be(&mut r)?;
    if cflags & 1 == 0 {
        // client did not ask for fixed newstyle: refuse
        return Ok(());
    }
    let no_zeroes = cflags & 2 != 0;

    loop {
        // option request: IHAVEOPT(8) opt(4) len(4)
        let mut hdr = [0u8; 16];
        match r.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof || e.kind() == io::ErrorKind::ConnectionReset => return Ok(()),
            Err(e) => return Err(e),
        }
        let magic = u64::from_be_bytes(hdr[0..8].try_into().unwrap());
        if magic != IHAVEOPT {
            return Ok(());
        }
        let opt = u32::from_be_bytes(hdr[8..12].try_into().unwrap());
        let len = u32::from_be_bytes(hdr[12..16].try_into().unwrap()) as usize;
        if len > 64 * 1024 {
            write_option_reply(&mut w, opt, REP_ERR_INVALID, &[])?;
            return Ok(());
        }
        let mut payload = vec![0u8; len];
        r.read_exact(&mut payload)?;

        match opt {
            OPT_LIST => {
                for d in disks {
                    let mut data = Vec::new();
                    data.extend_from_slice(&(d.export.len() as u32).to_be_bytes());
                    data.extend_from_slice(d.export.as_bytes());
                    write_option_reply(&mut w, opt, REP_SERVER, &data)?;
                }
                write_option_reply(&mut w, opt, REP_ACK, &[])?;
            }
            OPT_INFO | OPT_GO => {
                if payload.len() < 6 {
                    write_option_reply(&mut w, opt, REP_ERR_INVALID, &[])?;
                    continue;
                }
                let nlen = u32::from_be_bytes(payload[0..4].try_into().unwrap()) as usize;
                if 4 + nlen + 2 > payload.len() {
                    write_option_reply(&mut w, opt, REP_ERR_INVALID, &[])?;
                    continue;
                }
                let name = String::from_utf8_lossy(&payload[4..4 + nlen]).to_string();
                let rest = &payload[4 + nlen..];
                let nreq = u16::from_be_bytes(rest[0..2].try_into().unwrap()) as usize;
                let mut reqs = Vec::new();
                for i in 0..nreq {
                    if 2 + i * 2 + 2 <= rest.len() {
                        reqs.push(u16::from_be_bytes(rest[2 + i * 2..4 + i * 2].try_into().unwrap()));
                    }
                }
                match disks.iter().find(|d| d.export == name) {
                    Some(d) => {
                        // NBD_INFO_EXPORT
                        let mut info = Vec::with_capacity(12);
                        info.extend_from_slice(&INFO_EXPORT.to_be_bytes());
                        info.extend_from_slice(&d.size().to_be_bytes());
                        info.extend_from_slice(&export_flags(d).to_be_bytes());
                        write_option_reply(&mut w, opt, REP_INFO, &info)?;
                        if reqs.contains(&INFO_BLOCK_SIZE) {
                            let mut bs = Vec::with_capacity(14);
                            bs.extend_from_slice(&INFO_BLOCK_SIZE.to_be_bytes());
                            bs.extend_from_slice(&4096u32.to_be_bytes()); // min
                            bs.extend_from_slice(&4096u32.to_be_bytes()); // preferred
                            bs.extend_from_slice(&(MAX_XFER as u32).to_be_bytes()); // max
                            write_option_reply(&mut w, opt, REP_INFO, &bs)?;
                        }
                        write_option_reply(&mut w, opt, REP_ACK, &[])?;
                        if opt == OPT_GO {
                            return transmission(d, &mut r, w);
                        }
                    }
                    None => {
                        write_option_reply(&mut w, opt, REP_ERR_UNKNOWN, &[])?;
                    }
                }
            }
            OPT_EXPORT_NAME => {
                let name = String::from_utf8_lossy(&payload).to_string();
                match disks.iter().find(|d| d.export == name) {
                    Some(d) => {
                        w.write_all(&d.size().to_be_bytes())?;
                        w.write_all(&export_flags(d).to_be_bytes())?;
                        if !no_zeroes {
                            w.write_all(&[0u8; 124])?;
                        }
                        w.flush()?;
                        return transmission(d, &mut r, w);
                    }
                    None => return Ok(()), // per spec: close connection
                }
            }
            OPT_ABORT => {
                write_option_reply(&mut w, opt, REP_ACK, &[])?;
                return Ok(());
            }
            _ => {
                write_option_reply(&mut w, opt, REP_ERR_UNSUP, &[])?;
            }
        }
    }
}

fn export_flags(d: &LiveDisk) -> u16 {
    if d.readonly {
        EXPORT_FLAGS_RO
    } else {
        EXPORT_FLAGS
    }
}

/// Sequencing for pipelined mutations vs reads: a read may start once every mutation
/// submitted before it (in request order) has been applied.
struct Order {
    submitted: AtomicU64,
    done: AtomicU64,
    abort: AtomicBool,
    wait_m: Mutex<()>,
    wait_cv: Condvar,
}

impl Order {
    fn new() -> Order {
        Order {
            submitted: AtomicU64::new(0),
            done: AtomicU64::new(0),
            abort: AtomicBool::new(false),
            wait_m: Mutex::new(()),
            wait_cv: Condvar::new(),
        }
    }
    fn wait_writes(&self, seq: u64) {
        if self.done.load(Ordering::SeqCst) >= seq || self.abort.load(Ordering::SeqCst) {
            return;
        }
        let mut g = self.wait_m.lock().unwrap();
        while self.done.load(Ordering::SeqCst) < seq && !self.abort.load(Ordering::SeqCst) {
            g = self.wait_cv.wait(g).unwrap();
        }
    }
    fn finish_one(&self) {
        self.done.fetch_add(1, Ordering::SeqCst);
        let _g = self.wait_m.lock().unwrap();
        self.wait_cv.notify_all();
    }
    fn abort(&self) {
        self.abort.store(true, Ordering::SeqCst);
        let _g = self.wait_m.lock().unwrap();
        self.wait_cv.notify_all();
    }
}

fn reply_header(buf: &mut [u8], err: u32, handle: u64) {
    buf[0..4].copy_from_slice(&NBD_REPLY_MAGIC.to_be_bytes());
    buf[4..8].copy_from_slice(&err.to_be_bytes());
    buf[8..16].copy_from_slice(&handle.to_be_bytes());
}

fn write_reply(w: &Mutex<UnixStream>, msg: &[u8]) -> io::Result<()> {
    let mut g = w.lock().unwrap();
    g.write_all(msg)
}

fn send_simple_reply(w: &Mutex<UnixStream>, err: u32, handle: u64) -> io::Result<()> {
    let mut b = [0u8; 16];
    reply_header(&mut b, err, handle);
    write_reply(w, &b)
}

enum MutJob {
    Write { handle: u64, offset: u64, data: Vec<u8> },
    Zero { handle: u64, offset: u64, len: u64 },
    Flush { handle: u64 },
}

struct ReadJob {
    handle: u64,
    offset: u64,
    len: u64,
    /// wait until `done >= wait_for` (all mutations submitted before this read applied)
    wait_for: u64,
}

fn transmission(disk: &Arc<LiveDisk>, r: &mut BufReader<UnixStream>, w: UnixStream) -> io::Result<()> {
    let writer = Arc::new(Mutex::new(w));
    let order = Arc::new(Order::new());

    // single FIFO mutation thread: preserves guest write ordering
    let (tx_mut, rx_mut) = std::sync::mpsc::channel::<MutJob>();
    let mut_handle = {
        let writer = writer.clone();
        let order = order.clone();
        let disk = disk.clone();
        std::thread::spawn(move || {
            while let Ok(job) = rx_mut.recv() {
                let (handle, res) = match job {
                    MutJob::Write { handle, offset, data } => (handle, disk.write(offset, &data)),
                    MutJob::Zero { handle, offset, len } => (handle, disk.zero(offset, len)),
                    MutJob::Flush { handle } => (handle, disk.flush().map_err(|e| e.to_string())),
                };
                order.finish_one();
                let err = if res.is_ok() { 0 } else { EIO };
                if send_simple_reply(&writer, err, handle).is_err() {
                    order.abort();
                    // keep draining so dropped replies do not unblock nothing; just exit
                    break;
                }
            }
        })
    };

    // read worker pool: parallel reads sharing one decompressed-chunk cache
    let nworkers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8);
    let (tx_read, rx_read) = std::sync::mpsc::channel::<ReadJob>();
    let rx_read = Arc::new(Mutex::new(rx_read));
    let cache = Arc::new(ChunkCache::new(CHUNK_CACHE_BYTES));
    let mut read_workers = Vec::with_capacity(nworkers);
    for _ in 0..nworkers {
        let rx = rx_read.clone();
        let writer = writer.clone();
        let order = order.clone();
        let disk = disk.clone();
        let cache = cache.clone();
        read_workers.push(std::thread::spawn(move || loop {
            let job = {
                let g = rx.lock().unwrap();
                match g.recv() {
                    Ok(j) => j,
                    Err(_) => break,
                }
            };
            order.wait_writes(job.wait_for);
            if order.abort.load(Ordering::SeqCst) {
                break;
            }
            // one buffer: 16-byte reply header + payload (filled in place)
            let mut out = vec![0u8; 16 + job.len as usize];
            let ok = disk.read(job.offset, &mut out[16..], &cache).is_ok();
            if ok {
                reply_header(&mut out[..16], 0, job.handle);
            } else {
                out.truncate(16);
                reply_header(&mut out[..16], EIO, job.handle);
            }
            if write_reply(&writer, &out).is_err() {
                order.abort();
                break;
            }
        }));
    }

    let res: io::Result<()> = (|| {
        loop {
            let mut req = [0u8; 28];
            // read with EOF detection on the first byte
            let mut first = [0u8; 1];
            match r.read(&mut first) {
                Ok(0) => return Ok(()),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset || e.kind() == io::ErrorKind::BrokenPipe => return Ok(()),
                Err(e) => return Err(e),
            }
            req[0] = first[0];
            if let Err(e) = r.read_exact(&mut req[1..]) {
                if e.kind() == io::ErrorKind::UnexpectedEof || e.kind() == io::ErrorKind::ConnectionReset {
                    return Ok(());
                }
                return Err(e);
            }
            let magic = u32::from_be_bytes(req[0..4].try_into().unwrap());
            if magic != NBD_REQUEST_MAGIC {
                return Ok(());
            }
            let _flags = u16::from_be_bytes(req[4..6].try_into().unwrap());
            let cmd = u16::from_be_bytes(req[6..8].try_into().unwrap());
            let handle = u64::from_be_bytes(req[8..16].try_into().unwrap());
            let offset = u64::from_be_bytes(req[16..24].try_into().unwrap());
            let length = u32::from_be_bytes(req[24..28].try_into().unwrap()) as u64;

            match cmd {
                CMD_READ => {
                    let end = offset.checked_add(length);
                    if length > MAX_XFER || end.is_none() || end.unwrap() > disk.size() {
                        send_simple_reply(&writer, EINVAL, handle)?;
                        continue;
                    }
                    let wait_for = order.submitted.load(Ordering::SeqCst);
                    tx_read
                        .send(ReadJob { handle, offset, len: length, wait_for })
                        .map_err(|_| io::Error::other("read workers gone"))?;
                }
                CMD_WRITE => {
                    let end = offset.checked_add(length);
                    if disk.readonly {
                        let mut left = length as usize;
                        let mut sink = [0u8; 65536];
                        while left > 0 {
                            let n = left.min(sink.len());
                            r.read_exact(&mut sink[..n])?;
                            left -= n;
                        }
                        send_simple_reply(&writer, EROFS, handle)?;
                        continue;
                    }
                    if length > MAX_XFER {
                        // still must consume payload to stay in sync
                        let mut sink = vec![0u8; length as usize];
                        r.read_exact(&mut sink)?;
                        send_simple_reply(&writer, EINVAL, handle)?;
                        continue;
                    }
                    let mut data = vec![0u8; length as usize];
                    r.read_exact(&mut data)?;
                    if end.is_none() || end.unwrap() > disk.size() {
                        send_simple_reply(&writer, EINVAL, handle)?;
                        continue;
                    }
                    order.submitted.fetch_add(1, Ordering::SeqCst);
                    tx_mut
                        .send(MutJob::Write { handle, offset, data })
                        .map_err(|_| io::Error::other("mutation worker gone"))?;
                }
                CMD_DISC => {
                    send_simple_reply(&writer, 0, handle)?;
                    return Ok(());
                }
                CMD_FLUSH => {
                    order.submitted.fetch_add(1, Ordering::SeqCst);
                    tx_mut.send(MutJob::Flush { handle }).map_err(|_| io::Error::other("mutation worker gone"))?;
                }
                CMD_TRIM | CMD_WRITE_ZEROES => {
                    if disk.readonly {
                        send_simple_reply(&writer, EROFS, handle)?;
                        continue;
                    }
                    let end = offset.checked_add(length);
                    if end.is_none() || end.unwrap() > disk.size() {
                        send_simple_reply(&writer, EINVAL, handle)?;
                        continue;
                    }
                    order.submitted.fetch_add(1, Ordering::SeqCst);
                    tx_mut
                        .send(MutJob::Zero { handle, offset, len: length })
                        .map_err(|_| io::Error::other("mutation worker gone"))?;
                }
                CMD_CACHE => send_simple_reply(&writer, 0, handle)?,
                _ => send_simple_reply(&writer, EINVAL, handle)?,
            }
        }
    })();

    // drain: close queues, let workers finish pending work, join
    drop(tx_read);
    drop(tx_mut);
    for h in read_workers {
        let _ = h.join();
    }
    let _ = mut_handle.join();
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::Pool;
    use std::path::Path;

    fn setup(name: &str) -> (Pool, std::path::PathBuf) {
        let d = std::env::temp_dir().join(format!("mymkvm-nbd-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let p = Pool::open_or_init(&d).unwrap();
        (p, d)
    }

    fn test_vm(pool: &Pool) -> crate::vm::VmMeta {
        let d = pool.create_disk("nbdtest-disk0", 20480).unwrap();
        let mut meta = crate::vm::VmMeta::new_default("aa11bb22".into(), "nbdtest".into(), "x86_64".into());
        meta.disks = vec![crate::vm::DiskCfg::attach(d.id)];
        pool.create_vm(&meta).unwrap();
        meta
    }

    // ----- minimal NBD client for tests -----

    struct TestClient {
        stream: UnixStream,
        size: u64,
        flags: u16,
    }

    impl TestClient {
        fn connect(socket: &Path, export: &str) -> TestClient {
            let mut s = UnixStream::connect(socket).unwrap();
            // server handshake
            let mut magic = [0u8; 8];
            s.read_exact(&mut magic).unwrap();
            assert_eq!(&magic, b"NBDMAGIC");
            let mut rest = [0u8; 10];
            s.read_exact(&mut rest).unwrap();
            let ihr = u64::from_be_bytes(rest[0..8].try_into().unwrap());
            assert_eq!(ihr, IHAVEOPT);
            let hflags = u16::from_be_bytes(rest[8..10].try_into().unwrap());
            assert_eq!(hflags & 3, 3);
            // client flags: fixed newstyle | no zeroes
            s.write_all(&3u32.to_be_bytes()).unwrap();
            // OPT_GO with export name + NBD_INFO_BLOCK_SIZE request
            let mut opt = Vec::new();
            opt.extend_from_slice(&IHAVEOPT.to_be_bytes());
            opt.extend_from_slice(&OPT_GO.to_be_bytes());
            let mut payload = Vec::new();
            payload.extend_from_slice(&(export.len() as u32).to_be_bytes());
            payload.extend_from_slice(export.as_bytes());
            payload.extend_from_slice(&1u16.to_be_bytes());
            payload.extend_from_slice(&INFO_BLOCK_SIZE.to_be_bytes());
            opt.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            opt.extend_from_slice(&payload);
            s.write_all(&opt).unwrap();
            // read option replies until ACK
            let mut size = 0u64;
            let mut flags = 0u16;
            loop {
                let mut rep = [0u8; 20];
                s.read_exact(&mut rep).unwrap();
                let m = u64::from_be_bytes(rep[0..8].try_into().unwrap());
                assert_eq!(m, NBD_REP_MAGIC);
                let _o = u32::from_be_bytes(rep[8..12].try_into().unwrap());
                let t = u32::from_be_bytes(rep[12..16].try_into().unwrap());
                let l = u32::from_be_bytes(rep[16..20].try_into().unwrap()) as usize;
                let mut data = vec![0u8; l];
                s.read_exact(&mut data).unwrap();
                if t == REP_INFO {
                    let it = u16::from_be_bytes(data[0..2].try_into().unwrap());
                    if it == INFO_EXPORT {
                        size = u64::from_be_bytes(data[2..10].try_into().unwrap());
                        flags = u16::from_be_bytes(data[10..12].try_into().unwrap());
                    }
                } else if t == REP_ACK {
                    break;
                } else if t & 0x8000_0000 != 0 {
                    panic!("option error {t:#x}");
                }
            }
            TestClient { stream: s, size, flags }
        }

        fn send_cmd(&mut self, cmd: u16, offset: u64, len: u32, payload: &[u8]) -> (u32, Vec<u8>) {
            let handle = 0x1122334455667788u64;
            let mut req = Vec::new();
            req.extend_from_slice(&NBD_REQUEST_MAGIC.to_be_bytes());
            req.extend_from_slice(&0u16.to_be_bytes());
            req.extend_from_slice(&cmd.to_be_bytes());
            req.extend_from_slice(&handle.to_be_bytes());
            req.extend_from_slice(&offset.to_be_bytes());
            req.extend_from_slice(&len.to_be_bytes());
            req.extend_from_slice(payload);
            self.stream.write_all(&req).unwrap();
            let mut rep = [0u8; 16];
            self.stream.read_exact(&mut rep).unwrap();
            let m = u32::from_be_bytes(rep[0..4].try_into().unwrap());
            assert_eq!(m, NBD_REPLY_MAGIC);
            let err = u32::from_be_bytes(rep[4..8].try_into().unwrap());
            let h = u64::from_be_bytes(rep[8..16].try_into().unwrap());
            assert_eq!(h, handle);
            let mut out = Vec::new();
            if cmd == CMD_READ && err == 0 {
                out = vec![0u8; len as usize];
                self.stream.read_exact(&mut out).unwrap();
            }
            (err, out)
        }

        fn write(&mut self, off: u64, data: &[u8]) -> u32 {
            self.send_cmd(CMD_WRITE, off, data.len() as u32, data).0
        }
        fn read(&mut self, off: u64, len: usize) -> Vec<u8> {
            let (err, d) = self.send_cmd(CMD_READ, off, len as u32, &[]);
            assert_eq!(err, 0);
            d
        }
        fn flush(&mut self) -> u32 {
            self.send_cmd(CMD_FLUSH, 0, 0, &[]).0
        }
        fn trim(&mut self, off: u64, len: u64) -> u32 {
            self.send_cmd(CMD_TRIM, off, len as u32, &[]).0
        }
    }

    #[test]
    fn nbd_read_write_flush_trim_roundtrip() {
        let (pool, dir) = setup("rw");
        let meta = test_vm(&pool);
        let did = meta.disks[0].disk.clone();
        let map = pool.load_map(&meta.id, 0).unwrap();
        let disk = LiveDisk::new("disk0".into(), 0, map.clone(), pool.disk_map_path(&did), pool.objects.clone(), FlushMode::Safe).unwrap();
        let sock = dir.join("run").join("test.nbd");
        let mut srv = NbdServer::start(sock.clone(), vec![disk.clone()]).unwrap();

        let mut c = TestClient::connect(&sock, "disk0");
        assert_eq!(c.size, 20 * 1024 * 1024 * 1024);
        assert_eq!(c.flags & 1, 1);
        // zero-initialized
        assert!(c.read(0, 4096).iter().all(|&b| b == 0));
        // write, flush, read back
        let pat: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        assert_eq!(c.write(65536, &pat), 0);
        assert_eq!(c.flush(), 0);
        assert_eq!(c.read(65536, 8192), pat);
        // partial overlapped write
        assert_eq!(c.write(65536 + 100, &[0xAA; 10]), 0);
        let got = c.read(65536, 8192);
        assert_eq!(&got[100..110], &[0xAA; 10]);
        assert_eq!(&got[110..200], &pat[110..200]);
        // trim
        assert_eq!(c.trim(65536, 4096), 0);
        assert!(c.read(65536, 4096).iter().all(|&b| b == 0));
        assert_eq!(c.read(65536 + 4096, 100), &pat[4096..4196]);
        // out of bounds write is rejected, connection stays usable
        assert_eq!(c.write(c.size - 10, &[1u8; 100]), EINVAL);

        // abrupt close then stop server; commit the buffered mutations (stop() does this in LiveVm)
        drop(c);
        srv.stop();
        assert!(!sock.exists());
        disk.commit().unwrap();

        // flush committed (safe mode): data must survive on disk already
        let map2 = pool.load_map(&meta.id, 0).unwrap();
        assert!(map2.blocks.len() > 0, "flush should have committed objects");
        let mut buf = vec![0u8; 8192];
        map2.read(&pool.backing(), 65536, &mut buf).unwrap();
        assert!(buf[..4096].iter().all(|&b| b == 0), "trimmed range must read zero after commit");
        assert_eq!(&buf[4096..4196], &pat[4096..4196]);
        assert_eq!(buf[4196..], pat[4196..]);
        // an overwrite after commit stays buffered until the next flush/stop
        let disk2 = LiveDisk::new("disk0".into(), 0, map2.clone(), pool.disk_map_path(&did), pool.objects.clone(), FlushMode::Safe).unwrap();
        disk2.write(0, b"buffered").unwrap();
        assert!(disk2.dirty_bytes() > 0);
        assert_eq!(pool.load_map(&meta.id, 0).unwrap().blocks.len(), map2.blocks.len(), "map unchanged while buffered");
        disk2.commit().unwrap();
        let mut b2 = [0u8; 8];
        pool.load_map(&meta.id, 0).unwrap().read(&pool.backing(), 0, &mut b2).unwrap();
        assert_eq!(&b2, b"buffered");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_modes_ok() {
        let (pool, d) = setup("flushmodes");
        let mut meta = test_vm(&pool);
        for mode in ["safe", "lazy", "debounce"] {
            meta.disk_flush = mode.into();
            pool.save_meta(&meta).unwrap();
            let live = pool.start_live(&meta.id).unwrap();
            let ld = live.disks[0].clone();
            ld.write(65536, b"hello").unwrap();
            assert!(ld.flush().is_ok(), "flush in {mode}");
            assert!(ld.flush().is_ok(), "second flush in {mode}");
            let cache = ChunkCache::new(1 << 20);
            let mut buf = vec![0u8; 5];
            ld.read(65536, &mut buf, &cache).unwrap();
            assert_eq!(&buf, b"hello");
            drop(ld);
            live.stop();
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn nbd_out_of_bounds_error_no_payload() {
        let (pool, dir) = setup("oob");
        let meta = test_vm(&pool);
        let did = meta.disks[0].disk.clone();
        let map = pool.load_map(&meta.id, 0).unwrap();
        let disk = LiveDisk::new("disk0".into(), 0, map, pool.disk_map_path(&did), pool.objects.clone(), FlushMode::Safe).unwrap();
        let sock = dir.join("run").join("oob.nbd");
        let srv = NbdServer::start(sock.clone(), vec![disk]).unwrap();
        let mut c = TestClient::connect(&sock, "disk0");
        // error read: server replies error with no payload; emulate raw exchange
        let handle = 7u64;
        let mut req = Vec::new();
        req.extend_from_slice(&NBD_REQUEST_MAGIC.to_be_bytes());
        req.extend_from_slice(&0u16.to_be_bytes());
        req.extend_from_slice(&CMD_READ.to_be_bytes());
        req.extend_from_slice(&handle.to_be_bytes());
        req.extend_from_slice(&(c.size - 10).to_be_bytes());
        req.extend_from_slice(&100u32.to_be_bytes());
        c.stream.write_all(&req).unwrap();
        let mut rep = [0u8; 16];
        c.stream.read_exact(&mut rep).unwrap();
        let err = u32::from_be_bytes(rep[4..8].try_into().unwrap());
        assert_eq!(err, EINVAL);
        // connection still usable
        assert_eq!(c.write(0, &[1, 2, 3, 4]), 0);
        assert_eq!(c.read(0, 4), vec![1, 2, 3, 4]);
        drop(c);
        drop(srv);
        let _ = fs::remove_dir_all(&dir);
    }
}
