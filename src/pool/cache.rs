//! Tiny decompressed-chunk LRU cache (speeds up repeated reads of the same chunk).
//!
//! Thread-safe: a hit is a short lock + `Arc` clone; loading/decompressing an object happens
//! outside the lock so parallel NBD readers can decompress different chunks concurrently.

use super::object::{Hash, ObjectError, ObjectStore};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

struct Inner {
    map: HashMap<Hash, Arc<Vec<u8>>>,
    order: VecDeque<Hash>,
    bytes: usize,
}

pub struct ChunkCache {
    inner: Mutex<Inner>,
    max_bytes: usize,
}

impl ChunkCache {
    pub fn new(max_bytes: usize) -> ChunkCache {
        ChunkCache {
            inner: Mutex::new(Inner { map: HashMap::new(), order: VecDeque::new(), bytes: 0 }),
            max_bytes,
        }
    }

    pub fn get(&self, store: &ObjectStore, hash: &Hash) -> Result<Arc<Vec<u8>>, ObjectError> {
        if let Some(v) = self.inner.lock().unwrap().map.get(hash) {
            return Ok(v.clone());
        }
        // miss: fetch + verify + decompress outside the lock (parallel readers overlap)
        let raw = Arc::new(store.get(hash)?);
        let len = raw.len();
        if len <= self.max_bytes {
            let mut g = self.inner.lock().unwrap();
            if !g.map.contains_key(hash) {
                while g.bytes + len > self.max_bytes {
                    let Some(old) = g.order.pop_front() else { break };
                    if let Some(v) = g.map.remove(&old) {
                        g.bytes -= v.len();
                    }
                }
                g.order.push_back(*hash);
                g.map.insert(*hash, raw.clone());
                g.bytes += len;
            }
        }
        Ok(raw)
    }
}
