//! Shared downloads of immutable bytes. Grants and query limits stay per caller.
use super::DiskCache;
use crate::storage::{BlobError, Blobs};
use htlk_executable::digest::Digest;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::{Notify, OnceCell};

type Response = Result<Arc<[u8]>, BlobError>;
type Flight = Arc<OnceCell<Response>>;

/// Coalesces verified downloads for one storage and security namespace.
/// Retained in-flight payload is bounded by concurrency times object limit.
pub struct Downloads {
    pub(super) blobs: Blobs,
    disk: Option<DiskCache>,
    capacity: usize,
    active: Mutex<BTreeMap<Digest, Flight>>,
    available: Notify,
}

struct Request<'a> {
    pool: &'a Downloads,
    id: Digest,
    flight: Flight,
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.pool.active.lock()
            && Arc::strong_count(&self.flight) == 2
        {
            // Only the map and this request remain. Joins take the same lock.
            active.remove(&self.id);
            self.pool.available.notify_waiters();
        }
    }
}

impl Downloads {
    /// Bind an optional private disk cache to an immutable provider.
    ///
    /// # Errors
    /// Rejects zero concurrency.
    pub fn new(blobs: Blobs, disk: Option<DiskCache>, capacity: usize) -> Result<Self, BlobError> {
        if capacity == 0 {
            return Err(BlobError::Invalid);
        }
        Ok(Self {
            blobs,
            disk,
            capacity,
            active: Mutex::default(),
            available: Notify::new(),
        })
    }

    /// Read selected bytes after authorization. Concurrent callers share a
    /// verified result. If the initializer is cancelled another waiter can take
    /// over. Cancelling the last waiter releases its slot.
    ///
    /// # Errors
    /// Returns provider or integrity failures. Failures are not retained.
    pub async fn get(&self, id: Digest) -> Response {
        loop {
            let available = self.available.notified();
            if let Some(request) = self.join(id)? {
                return request.flight.get_or_init(|| self.fetch(id)).await.clone();
            }
            available.await;
        }
    }

    /// Discard any local disk copy. This is not retention authorization.
    pub async fn invalidate(&self, id: Digest) {
        if let Some(disk) = &self.disk {
            disk.invalidate(id).await;
        }
    }

    fn join(&self, id: Digest) -> Result<Option<Request<'_>>, BlobError> {
        let mut active = self.active.lock().map_err(|_| BlobError::Unavailable)?;
        if active.len() >= self.capacity && !active.contains_key(&id) {
            return Ok(None);
        }
        let flight = active.entry(id).or_default().clone();
        Ok(Some(Request { pool: self, id, flight }))
    }

    async fn fetch(&self, id: Digest) -> Response {
        if let Some(disk) = &self.disk
            && let Some(bytes) = disk.get(id).await
        {
            if bytes.len() > self.blobs.limit() {
                return Err(BlobError::Limit);
            }
            return Ok(bytes.into());
        }
        let bytes: Arc<[u8]> = self.blobs.get(id, None).await?.into();
        if let Some(disk) = &self.disk {
            disk.put(id, bytes.clone()).await;
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests;
