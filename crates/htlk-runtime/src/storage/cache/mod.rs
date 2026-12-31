//! Disposable immutable entity caches. Mutable grants and expiration decisions
//! must be checked by each request, even when the selected entity is resident.
use super::BlobError;
mod disk;
mod downloads;
mod resolver;
pub use disk::DiskCache;
pub use downloads::Downloads;
use htlk_executable::{
    cbor::{self, Limits, Value},
    digest::{Digest, hash_bytes},
};
pub use resolver::{ArtifactAccess, Resolver};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

/// Private cache instance for one storage namespace and security domain.
/// Decoding limits are fixed at construction. The digest identifies the exact
/// object, including its wire version. Zero capacity disables retention.
pub struct EntityCache {
    limits: Limits,
    capacity: usize,
    state: Mutex<Resident>,
}

#[derive(Default)]
struct Resident {
    entries: VecDeque<Entry>,
    weight: usize,
}

struct Entry {
    digest: Digest,
    encoded_len: usize,
    value: Arc<Value>,
    weight: usize,
}

impl EntityCache {
    /// Create an empty, isolated cache, with a byte budget for decoded entities.
    pub fn new(limits: Limits, capacity: usize) -> Self {
        Self {
            limits,
            capacity,
            state: Mutex::default(),
        }
    }

    /// Total charged size of retained entries. Request-held arcs have their own
    /// lifetime and must also fit the requesting operation's resource limits.
    pub fn retained_bytes(&self) -> usize {
        self.state.lock().map_or(0, |state| state.weight)
    }

    /// Get the exact version, promoting a hit. A poisoned cache is a miss.
    pub fn get(&self, digest: Digest) -> Option<Arc<Value>> {
        self.lookup(digest).map(|(value, _)| value)
    }

    fn lookup(&self, digest: Digest) -> Option<(Arc<Value>, usize)> {
        let mut state = self.state.lock().ok()?;
        let pos = state.entries.iter().position(|e| e.digest == digest)?;
        let entry = state.entries.remove(pos)?;
        let value = (entry.value.clone(), entry.encoded_len);
        state.entries.push_back(entry);
        Some(value)
    }

    /// Verify and decode a selected object. Oversized entries bypass retention.
    ///
    /// # Errors
    /// Returns corruption for digest or canonical encoding failures.
    pub fn decode(&self, digest: Digest, bytes: &[u8]) -> Result<Arc<Value>, BlobError> {
        if hash_bytes(bytes) != digest {
            return Err(BlobError::Corrupt);
        }
        let value = Arc::new(cbor::decode(bytes, &self.limits).map_err(|_| BlobError::Corrupt)?);
        let weight = weight(&value).saturating_add(size_of::<Entry>() * 2 + 2 * size_of::<usize>());
        if weight <= self.capacity
            && let Ok(mut state) = self.state.lock()
        {
            state.retain(
                Entry {
                    digest,
                    encoded_len: bytes.len(),
                    weight,
                    value: value.clone(),
                },
                self.capacity,
            );
        }
        Ok(value)
    }

    /// Drop this version's cache ownership without touching durable storage.
    pub fn invalidate(&self, digest: Digest) {
        if let Ok(mut state) = self.state.lock()
            && let Some(i) = state.entries.iter().position(|e| e.digest == digest)
            && let Some(entry) = state.entries.remove(i)
        {
            state.weight -= entry.weight;
        }
    }
}

impl Resident {
    fn retain(&mut self, entry: Entry, capacity: usize) {
        if self.entries.iter().any(|e| e.digest == entry.digest) {
            return;
        }
        while self.weight > capacity - entry.weight {
            let old = self
                .entries
                .pop_front()
                .expect("nonzero weight requires a resident entry");
            self.weight -= old.weight;
        }
        self.weight += entry.weight;
        self.entries.push_back(entry);
    }
}

fn weight(value: &Value) -> usize {
    let nested = match value {
        Value::Text(s) => s.capacity(),
        Value::Bytes(b) => b.capacity(),
        Value::Array(items) => {
            let spare = (items.capacity() - items.len()).saturating_mul(size_of::<Value>());
            items.iter().map(weight).fold(spare, usize::saturating_add)
        },
        Value::Map(map) => map
            .iter()
            .map(|(key, value)| {
                weight(value)
                    .saturating_add(key.len())
                    .saturating_add(size_of::<String>())
            })
            .fold(0, usize::saturating_add),
        _ => 0,
    };
    size_of::<Value>().saturating_add(nested)
}

#[cfg(test)]
mod tests;
