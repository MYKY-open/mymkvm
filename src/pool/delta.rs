//! Append-only delta log (live VM writes) + in-memory overlay index.
//!
//! Record on disk (little endian), v1 (chunked mode, raw payload):
//!   magic u16 = 0x4C44, flags u16 (bit0 = zero record), start u64, len u32,
//!   [payload: len bytes unless zero], checksum u64 = first 8 bytes of BLAKE3(header+payload).
//!
//! Record v2 (flat mode; also the permanent segment format, optionally zstd-compressed):
//!   magic u16 = 0x4C45, flags u16 (bit0 = zero, bit1 = payload is zstd),
//!   start u64, len u32 (logical), comp_len u32 (stored payload bytes), [payload],
//!   checksum u64.
//!
//! A torn tail record (crash mid-write) fails magic or checksum and is ignored.
//!
//! Overlay = non-overlapping BTreeMap<start, Entry>; last write wins. Live NBD writes
//! update it directly; fold replays segment files into the same structure.

use crate::fsutil::pread_exact;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const REC_MAGIC: u16 = 0x4C44;
pub const REC_MAGIC_V2: u16 = 0x4C45;
pub const FLAG_ZERO: u16 = 1;
pub const FLAG_ZSTD: u16 = 2;
pub const HDR_LEN: usize = 16;
pub const HDR_LEN_V2: usize = 20;
pub const CSUM_LEN: usize = 8;
pub const DEFAULT_ROLL_BYTES: u64 = 1 << 30; // 1 GiB per segment

fn checksum(data: &[u8]) -> u64 {
    let h = blake3::hash(data);
    u64::from_le_bytes(h.as_bytes()[..8].try_into().unwrap())
}

/// Compress `data` with zstd if that actually shrinks it; returns (payload, extra flags).
pub fn maybe_compress(data: &[u8]) -> (std::borrow::Cow<'_, [u8]>, u16) {
    match zstd::bulk::compress(data, 3) {
        Ok(c) if c.len() + 64 < data.len() => (std::borrow::Cow::Owned(c), FLAG_ZSTD),
        _ => (std::borrow::Cow::Borrowed(data), 0),
    }
}

/// Append one v2 record (header + payload + checksum) at the end of `file`.
/// Returns `(rec_off, payload_off, comp_len)`.
pub fn append_v2_record(
    file: &mut File,
    size: &mut u64,
    start: u64,
    len: u32,
    flags: u16,
    payload: &[u8],
) -> io::Result<(u64, u64, u32)> {
    let comp_len = payload.len() as u32;
    let mut hdr = [0u8; HDR_LEN_V2];
    hdr[0..2].copy_from_slice(&REC_MAGIC_V2.to_le_bytes());
    hdr[2..4].copy_from_slice(&flags.to_le_bytes());
    hdr[4..12].copy_from_slice(&start.to_le_bytes());
    hdr[12..16].copy_from_slice(&len.to_le_bytes());
    hdr[16..20].copy_from_slice(&comp_len.to_le_bytes());
    let mut h = blake3::Hasher::new();
    h.update(&hdr);
    h.update(payload);
    let c = u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap());
    let rec_off = *size;
    let payload_off = rec_off + HDR_LEN_V2 as u64;
    let mut rec = Vec::with_capacity(HDR_LEN_V2 + payload.len() + CSUM_LEN);
    rec.extend_from_slice(&hdr);
    rec.extend_from_slice(payload);
    rec.extend_from_slice(&c.to_le_bytes());
    file.write_all(&rec)?;
    *size += rec.len() as u64;
    Ok((rec_off, payload_off, comp_len))
}

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub len: u64,
    pub zero: bool,
    /// Index into `Overlay::files`.
    pub seg: usize,
    /// File offset of the *record's* payload start (unused for zero entries).
    /// For split pieces of a record this stays at the record payload start; `skip` covers the offset.
    pub data_off: u64,
    /// Stored payload length when the record is zstd-compressed (0 = raw payload of `len` bytes).
    pub comp: u32,
    /// Byte offset of this piece inside the record's logical payload (0 for whole records).
    pub skip: u32,
    /// Logical length of the whole record (decompression target size; `len` when unsplit).
    pub raw_len: u32,
}

#[derive(Default)]
pub struct Overlay {
    pub entries: BTreeMap<u64, Entry>,
    pub files: Vec<File>,
}

impl Overlay {
    pub fn new() -> Overlay {
        Overlay::default()
    }

    /// Record a write of [start, start+len): later calls win. Splits/trims old entries.
    pub fn put(&mut self, start: u64, len: u64, zero: bool, seg: usize, data_off: u64) {
        self.put_rec(start, len, zero, seg, data_off, 0);
    }

    /// Like [`Overlay::put`] plus the compressed payload length (`comp` = 0 -> raw record).
    pub fn put_rec(&mut self, start: u64, len: u64, zero: bool, seg: usize, data_off: u64, comp: u32) {
        if len == 0 {
            return;
        }
        if zero {
            // zero entries carry no payload info
        }
        let end = start + len;
        let raw_len = len.min(u32::MAX as u64) as u32;
        // fast path 1: exact same-range overwrite with the same length (rewrite in place)
        if let Some(e) = self.entries.get_mut(&start) {
            if e.len == len {
                *e = Entry { len, zero, seg, data_off, comp, skip: 0, raw_len };
                return;
            }
        }
        // fast path 2: append right after the last zero entry (zero ranges merge cheaply;
        // payload entries are separate records and never merge)
        if let Some((&k, e)) = self.entries.iter_mut().next_back() {
            if k + e.len == start && e.zero && zero {
                e.len += len;
                return;
            }
        }
        let mut overlaps: Vec<(u64, Entry)> = Vec::new();
        for (&k, e) in self.entries.range(..end) {
            if k + e.len > start {
                overlaps.push((k, *e));
            }
        }
        for (k, e) in overlaps {
            self.entries.remove(&k);
            let e_end = k + e.len;
            if k < start {
                // left piece: same record origin, shorter length
                self.entries.insert(k, Entry { len: start - k, ..e });
            }
            if e_end > end {
                // right piece: same record, skips `end - k` logical bytes into it
                let skip_add = (end - k) as u32;
                self.entries.insert(
                    end,
                    Entry {
                        len: e_end - end,
                        zero: e.zero,
                        seg: e.seg,
                        data_off: if e.zero { 0 } else { e.data_off },
                        comp: e.comp,
                        skip: if e.zero { 0 } else { e.skip + skip_add },
                        raw_len: if e.raw_len != 0 { e.raw_len } else { e.len as u32 },
                    },
                );
            }
        }
        self.entries.insert(start, Entry { len, zero, seg, data_off, comp, skip: 0, raw_len });
    }

    /// Merged contiguous dirty ranges, sorted.
    pub fn dirty_ranges(&self) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        for (&s, e) in &self.entries {
            let en = s + e.len;
            match out.last_mut() {
                Some(last) if last.1 == s => last.1 = en,
                _ => out.push((s, en)),
            }
        }
        out
    }

    /// Entry covering `pos` (must be inside an entry) or None.
    pub fn entry_at(&self, pos: u64) -> Option<(u64, Entry)> {
        let (&s, e) = self.entries.range(..=pos).next_back()?;
        if pos < s + e.len {
            Some((s, *e))
        } else {
            None
        }
    }

    /// Next entry start strictly greater than `pos` (for skipping gaps).
    pub fn next_entry_start(&self, pos: u64) -> Option<u64> {
        self.entries.range(pos..).next().map(|(&s, _)| s)
    }

    fn read_entry(&self, _start: u64, e: &Entry, off: u64, buf: &mut [u8]) -> io::Result<()> {
        if e.zero {
            buf.fill(0);
            return Ok(());
        }
        let f = &self.files[e.seg];
        let skip = e.skip as u64;
        if e.comp == 0 {
            return pread_exact(f, e.data_off + skip + off, buf);
        }
        // compressed record: decompress the whole record (bounded by the write size),
        // then slice out [skip + off, +buf.len()) of the logical payload
        let raw_len = if e.raw_len != 0 { e.raw_len as usize } else { e.len as usize };
        let mut comp = vec![0u8; e.comp as usize];
        pread_exact(f, e.data_off, &mut comp)?;
        let raw = zstd::bulk::decompress(&comp, raw_len)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        if raw.len() != raw_len {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "decompressed length mismatch"));
        }
        let s = skip as usize + off as usize;
        let en = s + buf.len();
        if en > raw.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "record slice out of range"));
        }
        buf.copy_from_slice(&raw[s..en]);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Read logical bytes: overlay first, then base map, then zero.
/// Returns Ok(()) filling `buf` completely.
pub fn read_logical(
    map: &super::map::DiskMap,
    b: &super::map::Backing,
    overlay: Option<&Overlay>,
    mut pos: u64,
    buf: &mut [u8],
    cache: Option<&super::cache::ChunkCache>,
) -> Result<(), String> {
    let end = pos + buf.len() as u64;
    if end > map.size {
        return Err(format!("read [{pos}, {end}) beyond disk size {}", map.size));
    }
    let mut done = 0usize;
    while pos < end {
        let remaining = &mut buf[done..];
        let next_overlay: Option<u64> = overlay.and_then(|o| {
            if let Some((s, e)) = o.entry_at(pos) {
                Some(s + e.len)
            } else {
                o.next_entry_start(pos)
            }
        });
        match overlay.and_then(|o| o.entry_at(pos)) {
            Some((s, e)) => {
                let upto = end.min(s + e.len);
                let n = (upto - pos) as usize;
                o_read(overlay.unwrap(), s, &e, pos - s, &mut remaining[..n])
                    .map_err(|err| format!("delta read: {err}"))?;
                pos += n as u64;
                done += n;
            }
            None => {
                // gap until next overlay entry (or end): serve from base map
                let upto = match next_overlay {
                    Some(ns) if ns < end => ns,
                    _ => end,
                };
                let n = (upto - pos) as usize;
                map.read_with(b, pos, &mut remaining[..n], cache)
                    .map_err(|e| format!("map read: {e}"))?;
                pos += n as u64;
                done += n;
            }
        }
    }
    Ok(())
}

fn o_read(o: &Overlay, start: u64, e: &Entry, off: u64, buf: &mut [u8]) -> io::Result<()> {
    o.read_entry(start, e, off, buf)
}

// ---------- segment files ----------

pub fn segment_path(dir: &Path, disk: usize, seq: u32) -> PathBuf {
    dir.join(format!("disk{disk}.delta-{seq:06}.log"))
}

/// Existing delta segments for a disk, ordered by seq.
pub fn list_segments(dir: &Path, disk: usize) -> Vec<(u32, PathBuf)> {
    let prefix = format!("disk{disk}.delta-");
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for de in rd.flatten() {
        let name = de.file_name();
        let name = name.to_string_lossy();
        if let Some(rest) = name.strip_prefix(&prefix) {
            if let Some(num) = rest.strip_suffix(".log") {
                if let Ok(seq) = num.parse::<u32>() {
                    out.push((seq, de.path()));
                }
            }
        }
    }
    out.sort_by_key(|(s, _)| *s);
    out
}

pub fn next_seq(dir: &Path, disk: usize) -> u32 {
    list_segments(dir, disk).last().map(|(s, _)| s + 1).unwrap_or(1)
}

/// Append-only writer for the live delta of one disk.
/// In raw (chunked) mode records are v1 without payload compression; in flat mode records are
/// v2 with optional zstd and later become permanent segment files.
pub struct DeltaWriter {
    pub path: PathBuf,
    file: File,
    pub seq: u32,
    size: u64,
    roll_at: u64,
    /// emit v2 records (flat mode), compress payloads when beneficial
    v2: bool,
}

impl DeltaWriter {
    /// Start a fresh segment (next seq) for `disk` in `dir` (chunked/v1 raw records).
    pub fn create(dir: &Path, disk: usize) -> io::Result<DeltaWriter> {
        Self::create_with(dir, disk, false)
    }

    /// Like [`DeltaWriter::create`]; `flat = true` emits v2 records (zstd when it helps).
    pub fn create_with(dir: &Path, disk: usize, flat: bool) -> io::Result<DeltaWriter> {
        std::fs::create_dir_all(dir)?;
        let seq = next_seq(dir, disk);
        let path = segment_path(dir, disk, seq);
        let file = OpenOptions::new().create(true).append(true).read(true).open(&path)?;
        let size = file.metadata()?.len();
        Ok(DeltaWriter { path, file, seq, size, roll_at: DEFAULT_ROLL_BYTES, v2: flat })
    }

    pub fn with_roll_at(mut self, bytes: u64) -> Self {
        self.roll_at = bytes;
        self
    }

    pub fn file(&self) -> io::Result<File> {
        self.file.try_clone()
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn should_roll(&self) -> bool {
        self.size >= self.roll_at
    }

    fn write_record(&mut self, start: u64, len: u32, flags: u16, payload: &[u8]) -> io::Result<u64> {
        let mut rec = Vec::with_capacity(HDR_LEN + payload.len() + CSUM_LEN);
        rec.extend_from_slice(&REC_MAGIC.to_le_bytes());
        rec.extend_from_slice(&flags.to_le_bytes());
        rec.extend_from_slice(&start.to_le_bytes());
        rec.extend_from_slice(&len.to_le_bytes());
        let payload_off = self.size + HDR_LEN as u64;
        rec.extend_from_slice(payload);
        let c = checksum(&rec);
        rec.extend_from_slice(&c.to_le_bytes());
        self.file.write_all(&rec)?;
        self.size += rec.len() as u64;
        Ok(payload_off)
    }

    /// Append a data write. Returns `(payload file offset, comp_len)` where `comp_len` is the
    /// stored payload size when the record is zstd-compressed (0 = raw payload of `len` bytes).
    pub fn append_write(&mut self, start: u64, data: &[u8]) -> io::Result<(u64, u32)> {
        if data.len() > u32::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "delta record too large"));
        }
        if self.v2 {
            let (payload, flags_extra) = maybe_compress(data);
            let (_rec_off, payload_off, comp_len) =
                append_v2_record(&mut self.file, &mut self.size, start, data.len() as u32, flags_extra, &payload)?;
            let comp = if flags_extra & FLAG_ZSTD != 0 { comp_len } else { 0 };
            return Ok((payload_off, comp));
        }
        let off = self.write_record(start, data.len() as u32, 0, data)?;
        Ok((off, 0))
    }

    pub fn append_zero(&mut self, start: u64, len: u64) -> io::Result<()> {
        if len > u32::MAX as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "zero record too large"));
        }
        if self.v2 {
            append_v2_record(&mut self.file, &mut self.size, start, len as u32, FLAG_ZERO, &[])?;
            return Ok(());
        }
        self.write_record(start, len as u32, FLAG_ZERO, &[])?;
        Ok(())
    }

    pub fn sync(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }

    /// Roll to a new segment file. Returns the new writer (old file stays readable).
    pub fn roll(&mut self, dir: &Path, disk: usize) -> io::Result<DeltaWriter> {
        self.sync()?;
        DeltaWriter::create_with(dir, disk, self.v2).map(|mut w| {
            w.roll_at = self.roll_at;
            w
        })
    }
}

/// Replay segment files into an overlay.
/// Returns (overlay, records applied, torn_tail_bytes_dropped).
pub fn replay_files(paths: &[PathBuf]) -> io::Result<(Overlay, u64, u64)> {
    let mut ov = Overlay::new();
    let mut applied = 0u64;
    let mut torn = 0u64;
    for (seg_idx, p) in paths.iter().enumerate() {
        let f = OpenOptions::new().read(true).open(p)?;
        let len = f.metadata()?.len();
        let mut off = 0u64;
        loop {
            if off + HDR_LEN as u64 + CSUM_LEN as u64 > len {
                torn += len - off;
                break;
            }
            let mut hdr = [0u8; HDR_LEN_V2];
            pread_exact(&f, off, &mut hdr[..HDR_LEN])?;
            let magic = u16::from_le_bytes(hdr[0..2].try_into().unwrap());
            let (hdr_len, flags, start, rlen, payload_len, comp): (u64, u16, u64, u64, u64, u32) =
                if magic == REC_MAGIC_V2 {
                    pread_exact(&f, off + HDR_LEN as u64, &mut hdr[HDR_LEN..HDR_LEN_V2])?;
                    let flags = u16::from_le_bytes(hdr[2..4].try_into().unwrap());
                    let start = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
                    let rlen = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as u64;
                    let clen = u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as u64;
                    let zero = flags & FLAG_ZERO != 0;
                    let payload_len = if zero { 0 } else { clen };
                    let comp = if !zero && flags & FLAG_ZSTD != 0 { clen as u32 } else { 0 };
                    (HDR_LEN_V2 as u64, flags, start, rlen, payload_len, comp)
                } else if magic == REC_MAGIC {
                    let flags = u16::from_le_bytes(hdr[2..4].try_into().unwrap());
                    let start = u64::from_le_bytes(hdr[4..12].try_into().unwrap());
                    let rlen = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as u64;
                    let zero = flags & FLAG_ZERO != 0;
                    let payload_len = if zero { 0 } else { rlen };
                    (HDR_LEN as u64, flags, start, rlen, payload_len, 0u32)
                } else {
                    torn += len - off;
                    break;
                };
            let rec_end = off + hdr_len + payload_len + CSUM_LEN as u64;
            if rec_end > len {
                torn += len - off;
                break;
            }
            // checksum over header + payload
            let mut hasher = blake3::Hasher::new();
            hasher.update(&hdr[..hdr_len as usize]);
            if payload_len > 0 {
                let mut buf = vec![0u8; payload_len as usize];
                pread_exact(&f, off + hdr_len, &mut buf)?;
                hasher.update(&buf);
            }
            let mut cs = [0u8; CSUM_LEN];
            pread_exact(&f, off + hdr_len + payload_len, &mut cs)?;
            let want = u64::from_le_bytes(cs);
            let got = u64::from_le_bytes(hasher.finalize().as_bytes()[..8].try_into().unwrap());
            if want != got {
                torn += len - off;
                break;
            }
            let zero = flags & FLAG_ZERO != 0;
            if zero {
                ov.put_rec(start, rlen, true, seg_idx, 0, 0);
            } else {
                ov.put_rec(start, rlen, false, seg_idx, off + hdr_len, comp);
            }
            applied += 1;
            off = rec_end;
        }
        ov.files.push(f);
    }
    Ok((ov, applied, torn))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_last_write_wins_and_splits() {
        let mut o = Overlay::new();
        o.put(0, 100, false, 0, 1000);
        o.put(20, 20, false, 0, 2000);
        // old entry split into [0,20) and [40,100)
        assert_eq!(o.dirty_ranges(), vec![(0, 100)]);
        let (s, e) = o.entry_at(10).unwrap();
        assert_eq!((s, e.data_off, e.len), (0, 1000, 20));
        let (s, e) = o.entry_at(25).unwrap();
        assert_eq!((s, e.data_off, e.len), (20, 2000, 20));
        let (s, e) = o.entry_at(50).unwrap();
        // split pieces keep the record payload offset; the logical offset lives in `skip`
        assert_eq!((s, e.data_off, e.skip, e.len), (40, 1000, 40, 60));
        // zero out a middle chunk
        o.put(30, 10, true, 0, 0);
        let (s, e) = o.entry_at(35).unwrap();
        assert_eq!((s, e.zero, e.len), (30, true, 10));
        let (s, e) = o.entry_at(40).unwrap();
        assert_eq!((s, e.zero, e.data_off, e.skip), (40, false, 1000, 40));
    }

    #[test]
    fn compressed_record_splits_read_back_correctly() {
        // compressed (zstd) record partially overwritten -> pieces keep comp/skip and read correctly
        let d = std::env::temp_dir().join(format!("mymkvm-delta-split-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut w = DeltaWriter::create_with(&d, 0, true).unwrap();
        let big = vec![0x41u8; 256 * 1024];
        let (p_off, comp) = w.append_write(0, &big).unwrap();
        assert!(comp > 0, "expected zstd record, comp={comp}");
        let patch = vec![0x42u8; 16 * 1024];
        let (p2, comp2) = w.append_write(64 * 1024, &patch).unwrap();
        w.sync().unwrap();
        let path = w.path.clone();
        drop(w);
        let (ov, applied, torn) = replay_files(&[path]).unwrap();
        assert_eq!((applied, torn), (2, 0));
        // emulate the live overlay state (records appended in order)
        let mut live = Overlay::new();
        live.files.push(File::open(list_segments(&d, 0)[0].1.clone()).unwrap());
        live.put_rec(0, big.len() as u64, false, 0, p_off, comp);
        live.put_rec(64 * 1024, patch.len() as u64, false, 0, p2, comp2);
        // map with zero base: read through read_logical for left piece / middle / right piece
        let map = super::super::map::DiskMap::new(big.len() as u64);
        let objs = super::super::object::ObjectStore::new(d.join("objects"));
        let segs = super::super::seg::SegStore::new(d.join("segments"));
        let bk = super::super::map::Backing { objects: &objs, segs: &segs };
        let mut got = vec![0u8; big.len()];
        read_logical(&map, &bk, Some(&live), 0, &mut got, None).unwrap();
        assert!(got[..64 * 1024].iter().all(|&b| b == 0x41), "left of the overwrite");
        assert!(got[64 * 1024..80 * 1024].iter().all(|&b| b == 0x42), "overwrite");
        assert!(got[80 * 1024..].iter().all(|&b| b == 0x41), "right of the overwrite");
        // replay overlay agrees with the live one
        let mut got2 = vec![0u8; big.len()];
        read_logical(&map, &bk, Some(&ov), 0, &mut got2, None).unwrap();
        assert_eq!(got, got2);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn overlay_merges_adjacent_ranges() {
        let mut o = Overlay::new();
        o.put(100, 50, false, 0, 0);
        o.put(50, 50, false, 0, 100);
        assert_eq!(o.dirty_ranges(), vec![(50, 150)]);
    }

    #[test]
    fn writer_replay_roundtrip_and_torn_tail() {
        let d = std::env::temp_dir().join(format!("mymkvm-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut w = DeltaWriter::create(&d, 0).unwrap();
        let (p1, comp) = w.append_write(4096, b"hello").unwrap();
        assert_eq!(p1, HDR_LEN as u64);
        assert_eq!(comp, 0);
        w.append_zero(8192, 4096).unwrap();
        w.append_write(100, b"worldworld").unwrap();
        w.sync().unwrap();
        // torn tail: junk bytes appended
        let path = w.path.clone();
        drop(w);
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"JUNKJUNKJUNKJUNKJUNK").unwrap();
        drop(f);

        let segs: Vec<PathBuf> = list_segments(&d, 0).into_iter().map(|(_, p)| p).collect();
        let (ov, applied, torn) = replay_files(&segs).unwrap();
        assert_eq!(applied, 3);
        assert_eq!(torn, 20);
        // read back via overlay
        let mut buf = [0u8; 5];
        ov.read_entry(0, &ov.entry_at(4096).unwrap().1, 0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        let mut buf = [1u8; 100];
        ov.read_entry(0, &ov.entry_at(8192).unwrap().1, 0, &mut buf).unwrap();
        assert!(buf.iter().all(|&b| b == 0));
        assert_eq!(ov.dirty_ranges(), vec![(100, 110), (4096, 4101), (8192, 12288)]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn v2_records_compress_and_replay() {
        let d = std::env::temp_dir().join(format!("mymkvm-delta-v2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut w = DeltaWriter::create_with(&d, 0, true).unwrap();
        let big = vec![0x5Au8; 64 * 1024]; // compressible
        let (p1, comp) = w.append_write(0, &big).unwrap();
        assert!(comp > 0 && (comp as usize) < big.len(), "expected zstd record, comp={comp}");
        assert_eq!(p1, HDR_LEN_V2 as u64);
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let rand: Vec<u8> = (0..64 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect();
        let (_p2, comp2) = w.append_write(64 * 1024, &rand).unwrap();
        assert_eq!(comp2, 0, "incompressible payload should stay raw");
        w.append_zero(128 * 1024, 4096).unwrap();
        w.sync().unwrap();
        let path = w.path.clone();
        drop(w);
        // torn tail
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"GARBAGE").unwrap();
        drop(f);
        let segs: Vec<PathBuf> = list_segments(&d, 0).into_iter().map(|(_, p)| p).collect();
        let (ov, applied, torn) = replay_files(&segs).unwrap();
        assert_eq!(applied, 3);
        assert_eq!(torn, 7);
        // read back compressed + raw + zero through the overlay
        let mut b1 = vec![0u8; big.len()];
        let e1 = ov.entry_at(10).unwrap().1;
        assert!(e1.comp > 0);
        ov.read_entry(0, &e1, 0, &mut b1).unwrap();
        assert_eq!(b1, big);
        // partial read out of the compressed record
        let mut part = [0u8; 16];
        ov.read_entry(0, &e1, 100, &mut part).unwrap();
        assert!(part.iter().all(|&x| x == 0x5A));
        let mut b2 = vec![0u8; rand.len()];
        let e2 = ov.entry_at(64 * 1024).unwrap().1;
        ov.read_entry(0, &e2, 0, &mut b2).unwrap();
        assert_eq!(b2, rand);
        let mut b3 = [1u8; 64];
        let e3 = ov.entry_at(128 * 1024).unwrap().1;
        ov.read_entry(0, &e3, 0, &mut b3).unwrap();
        assert!(b3.iter().all(|&x| x == 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn roll_creates_new_segment() {
        let d = std::env::temp_dir().join(format!("mymkvm-delta-roll-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mut w = DeltaWriter::create(&d, 0).unwrap();
        w.append_write(0, b"a").unwrap();
        let mut w2 = w.roll(&d, 0).unwrap();
        assert_eq!(w.seq, 1);
        assert_eq!(w2.seq, 2);
        w2.append_write(10, b"b").unwrap();
        assert_eq!(list_segments(&d, 0).len(), 2);
        let _ = std::fs::remove_dir_all(&d);
    }
}
