//! FastCDC content-defined chunking (v1 feature, A2).
//! Defaults: min 8 KiB / avg 64 KiB / max 256 KiB (recorded in pool manifest).

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CdcParams {
    pub min: usize,
    pub avg: usize,
    pub max: usize,
}

impl Default for CdcParams {
    fn default() -> Self {
        CdcParams { min: 8 * 1024, avg: 64 * 1024, max: 256 * 1024 }
    }
}

impl CdcParams {
    pub fn validate(&self) -> Result<(), String> {
        if self.min == 0 || self.avg < self.min || self.max < self.avg {
            return Err(format!("bad CDC params: min={} avg={} max={}", self.min, self.avg, self.max));
        }
        if !self.avg.is_power_of_two() {
            return Err("avg must be a power of two".into());
        }
        Ok(())
    }
}

/// Deterministic gear table (splitmix64) — any good random table gives the CDC property.
fn gear_table() -> &'static [u64; 256] {
    use std::sync::OnceLock;
    static T: OnceLock<[u64; 256]> = OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u64; 256];
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for v in t.iter_mut() {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            *v = z ^ (z >> 31);
        }
        t
    })
}

/// Streaming FastCDC chunker.
///
/// Feed bytes with [`Chunker::push`]; complete chunks come back in order.
/// Call [`Chunker::finish`] at end of stream for the trailing chunk.
pub struct Chunker {
    p: CdcParams,
    buf: Vec<u8>,
    start: usize, // consumed prefix not yet drained
    mask_s: u64, // harder to cut before avg
    mask_l: u64, // easier to cut after avg
}

impl Chunker {
    pub fn new(p: CdcParams) -> Chunker {
        p.validate().expect("invalid CDC params");
        let bits = p.avg.trailing_zeros();
        // normalized chunking level 2: bits+1 ones before avg, bits-1 ones after
        let mask_s = if bits >= 2 { (1u64 << (bits + 1)) - 1 } else { u64::MAX };
        let mask_l = if bits >= 2 { (1u64 << (bits - 1)) - 1 } else { u64::MAX };
        Chunker { p, buf: Vec::with_capacity(p.max * 2), start: 0, mask_s, mask_l }
    }

    pub fn params(&self) -> CdcParams {
        self.p
    }

    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        // compact once per push instead of draining (memmove) per chunk
        if self.start > 0 {
            self.buf.drain(..self.start);
            self.start = 0;
        }
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            match find_boundary(&self.buf[self.start..], &self.p, self.mask_s, self.mask_l) {
                Some(cut) => {
                    out.push(self.buf[self.start..self.start + cut].to_vec());
                    self.start += cut;
                }
                None => break,
            }
        }
        out
    }

    pub fn finish(&mut self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let rest = self.buf.len() - self.start;
            if rest == 0 {
                break;
            }
            match find_boundary(&self.buf[self.start..], &self.p, self.mask_s, self.mask_l) {
                Some(cut) => {
                    out.push(self.buf[self.start..self.start + cut].to_vec());
                    self.start += cut;
                }
                None => {
                    out.push(self.buf[self.start..].to_vec());
                    self.buf.clear();
                    self.start = 0;
                    break;
                }
            }
        }
        out
    }

    pub fn buffered(&self) -> usize {
        self.buf.len() - self.start
    }
}

/// Find a cut point. Returns `None` when more data is needed (buffer < max and no boundary yet).
/// When `buf.len() >= max`, always returns `Some(<= max)`.
fn find_boundary(buf: &[u8], p: &CdcParams, mask_s: u64, mask_l: u64) -> Option<usize> {
    let n = buf.len();
    if n == 0 {
        return None;
    }
    if n < p.min {
        return None;
    }
    let gear = gear_table();
    let limit = n.min(p.max);
    let mut fp: u64 = 0;
    let mut i = 0usize;
    // hash from 0 so boundaries depend on content preceding the min offset too
    // region 1: [0, min) — no cut allowed
    let head = &buf[..p.min.min(limit)];
    for &b in head {
        fp = (fp << 1).wrapping_add(gear[b as usize]);
        i += 1;
    }
    // region 2: [min, avg) — harder mask
    let mid = &buf[i.min(limit)..p.avg.min(limit)];
    for &b in mid {
        fp = (fp << 1).wrapping_add(gear[b as usize]);
        i += 1;
        if fp & mask_s == 0 {
            return Some(i);
        }
    }
    // region 3: [avg, max) — easier mask
    if i < limit {
        for &b in &buf[i..limit] {
            fp = (fp << 1).wrapping_add(gear[b as usize]);
            i += 1;
            if fp & mask_l == 0 {
                return Some(i);
            }
        }
    }
    if n >= p.max {
        Some(p.max)
    } else {
        None
    }
}

/// Chunk an in-memory buffer in one go.
pub fn chunk_all(data: &[u8], p: CdcParams) -> Vec<Vec<u8>> {
    let mut c = Chunker::new(p);
    let mut out = c.push(data);
    out.extend(c.finish());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        // xorshift-ish deterministic bytes
        let mut x = seed | 1;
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

    #[test]
    fn chunk_sizes_within_bounds_and_reassemble() {
        let p = CdcParams::default();
        let data = pseudo_random(3 * 1024 * 1024, 42);
        let chunks = chunk_all(&data, p);
        assert!(chunks.len() > 4, "expected multiple chunks, got {}", chunks.len());
        for (i, c) in chunks.iter().enumerate() {
            assert!(c.len() <= p.max, "chunk {i} too big: {}", c.len());
            if i + 1 < chunks.len() {
                assert!(c.len() >= p.min, "chunk {i} too small: {}", c.len());
            }
        }
        let joined: Vec<u8> = chunks.concat();
        assert_eq!(joined, data);
    }

    #[test]
    fn streaming_equals_oneshot() {
        let p = CdcParams::default();
        let data = pseudo_random(1_500_000, 7);
        let one = chunk_all(&data, p);
        let mut c = Chunker::new(p);
        let mut streamed = Vec::new();
        for piece in data.chunks(7777) {
            streamed.extend(c.push(piece));
        }
        streamed.extend(c.finish());
        assert_eq!(one, streamed);
    }

    #[test]
    fn shift_resync_dedup() {
        // content-defined boundaries: prepending bytes only changes the first chunk(s)
        let p = CdcParams::default();
        let base = pseudo_random(2 * 1024 * 1024, 99);
        let mut shifted = pseudo_random(12345, 5);
        shifted.extend_from_slice(&base);

        let ca = chunk_all(&base, p);
        let cb = chunk_all(&shifted, p);
        let set_a: std::collections::HashSet<_> = ca.iter().map(|c| blake3::hash(c)).collect();
        let matched = cb.iter().filter(|c| set_a.contains(&blake3::hash(c))).count();
        let ratio = matched as f64 / cb.len() as f64;
        assert!(ratio > 0.9, "expected >90% dedup after shift, got {:.2} ({} of {})", ratio, matched, cb.len());
    }

    #[test]
    fn identical_data_chunks_identically() {
        let p = CdcParams::default();
        let a = pseudo_random(500_000, 1);
        let b = a.clone();
        assert_eq!(chunk_all(&a, p), chunk_all(&b, p));
    }

    #[test]
    fn small_input_one_chunk() {
        let p = CdcParams::default();
        let d = vec![1u8; 100];
        let c = chunk_all(&d, p);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0], d);
    }
}
