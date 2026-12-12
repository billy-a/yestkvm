use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};

/// Bounded content-addressed icon cache keyed by SHA-256 digest.
///
/// Window list updates transfer only `[u8; 32]` hashes; pixel payloads are transmitted
/// once on cache miss.
#[derive(Debug)]
pub struct IconCache {
    max_entries: usize,
    entries: HashMap<[u8; 32], Vec<u8>>,
    insertion_order: VecDeque<[u8; 32]>,
}

impl IconCache {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            entries: HashMap::new(),
            insertion_order: VecDeque::new(),
        }
    }

    /// Computes the SHA-256 digest for normalized RGBA/PNG icon bytes.
    pub fn compute_hash(bytes: &[u8]) -> [u8; 32] {
        let digest = Sha256::digest(bytes);
        digest.into()
    }

    /// Inserts `bytes` if its SHA-256 digest is absent, evicting the oldest entry if full.
    pub fn insert_and_hash(&mut self, bytes: Vec<u8>) -> [u8; 32] {
        let hash = Self::compute_hash(&bytes);
        if self.entries.contains_key(&hash) {
            return hash;
        }
        if self.entries.len() >= self.max_entries
            && let Some(oldest) = self.insertion_order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(hash, bytes);
        self.insertion_order.push_back(hash);
        hash
    }

    pub fn contains(&self, hash: &[u8; 32]) -> bool {
        self.entries.contains_key(hash)
    }

    pub fn get(&self, hash: &[u8; 32]) -> Option<&[u8]> {
        self.entries.get(hash).map(Vec::as_slice)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl Default for IconCache {
    fn default() -> Self {
        Self::new(256)
    }
}
