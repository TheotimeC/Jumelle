//! BLAKE3 over the logical content of a file: holes are hashed as zeros.

use crate::frame::CHUNK;
use std::time::Instant;

static ZEROS: [u8; CHUNK] = [0; CHUNK];

/// A BLAKE3 hasher that records the time spent hashing.
pub struct LogicalHasher {
    inner: blake3::Hasher,
    /// Nanoseconds spent inside the hash function.
    pub ns: u64,
}

impl Default for LogicalHasher {
    fn default() -> Self {
        Self::new()
    }
}

impl LogicalHasher {
    pub fn new() -> Self {
        Self {
            inner: blake3::Hasher::new(),
            ns: 0,
        }
    }

    pub fn data(&mut self, bytes: &[u8]) {
        let t = Instant::now();
        self.inner.update(bytes);
        self.ns += t.elapsed().as_nanos() as u64;
    }

    /// Hashes `n` zero bytes without reading anything from disk or the stream.
    pub fn zeros(&mut self, mut n: u64) {
        let t = Instant::now();
        while n > 0 {
            let step = n.min(CHUNK as u64) as usize;
            self.inner.update(&ZEROS[..step]);
            n -= step as u64;
        }
        self.ns += t.elapsed().as_nanos() as u64;
    }

    pub fn finish(&self) -> [u8; 32] {
        *self.inner.finalize().as_bytes()
    }
}
