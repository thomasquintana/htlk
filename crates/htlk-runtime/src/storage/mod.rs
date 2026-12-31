//! Trusted byte storage for portable execution. Possession grants raw access;
//! applications must enforce authorization and retention above this layer.
use htlk_executable::digest::{Digest, hash_bytes};
use std::{fmt, future::Future, pin::Pin, sync::Arc};
use tokio::io::{AsyncRead, AsyncReadExt};

pub mod authority;
pub mod cache;
pub mod catalog;
pub mod codec;
mod publication;
pub(crate) use publication::Barrier;
pub use publication::{CheckpointPolicy, PortableStore, PublicationWindow, RunView};

#[cfg(unix)]
mod filesystem;
#[cfg(unix)]
pub use filesystem::FileBlobs;
mod memory;
pub use memory::MemoryBlobs;
#[cfg(feature = "s3")]
mod provider;
#[cfg(feature = "s3")]
pub use provider::S3Blobs;
#[cfg(test)]
mod tests;

/// Stable, payload-free storage failures.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlobError {
    /// Invalid namespace, length, or range.
    Invalid,
    /// Configured object limit exceeded.
    Limit,
    /// No object at this key.
    Missing,
    /// An existing object or response failed verification.
    Corrupt,
    /// Provider failure. Reconcile writes by key before progressing.
    Unavailable,
}

impl fmt::Display for BlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "object storage: {self:?}")
    }
}

impl std::error::Error for BlobError {}

/// Provider's declared persistence model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Process-local testing only.
    Ephemeral,
    /// Qualified for restart under the host's documented failure model.
    Durable,
}

/// A validated namespace and the digest of the exact stored bytes.
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub struct BlobKey {
    namespace: Arc<str>,
    digest: Digest,
}

impl BlobKey {
    /// Storage namespace, independent of run identities.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// SHA-256 over the complete object.
    pub fn digest(&self) -> Digest {
        self.digest
    }

    /// Relative portable path, without a provider URL or credentials.
    pub fn path(&self) -> String {
        let text = self.digest.to_string();
        let hex = &text["sha256:".len()..];
        format!("{}/objects/{}/{hex}", self.namespace, &hex[..2])
    }
}

/// Create-only outcome. Existing data must be independently verified.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Creation {
    /// All bytes were atomically stored at the declared durability.
    Created,
    /// The key existed and was left untouched.
    Existing,
}

/// Future that may borrow the provider and request for one operation.
pub type Transfer<'a, T> = Pin<Box<dyn Future<Output = Result<T, BlobError>> + Send + 'a>>;

/// Bounded collection discovery in one namespace. A listing never grants a
/// right to delete. Providers must return ascending, distinct digests.
pub struct BlobPage {
    lower: BlobKey,
    exclusive: bool,
    limit: usize,
}

impl BlobPage {
    /// Namespace to enumerate.
    pub fn namespace(&self) -> &str {
        self.lower.namespace()
    }

    /// Exclusive lower bound, if this is a continuation.
    pub fn after(&self) -> Option<&BlobKey> {
        self.exclusive.then_some(&self.lower)
    }

    /// Maximum response size (1 through 1000).
    pub fn limit(&self) -> usize {
        self.limit
    }

    fn validate(&self, ids: &[Digest]) -> Result<(), BlobError> {
        if ids.len() > self.limit
            || ids.windows(2).any(|pair| pair[0] >= pair[1])
            || self
                .after()
                .zip(ids.first())
                .is_some_and(|(k, id)| k.digest() >= *id)
        {
            return Err(BlobError::Corrupt);
        }
        Ok(())
    }
}

/// Application adapter. Never overwrite or expose partial writes. On cancellation
/// an in-progress create may finish; keep staging protection until reconciled.
/// Do not include provider diagnostics or credentials in returned errors.
pub trait BlobProvider: Send + Sync {
    /// Declared restart guarantee.
    fn durability(&self) -> Durability;

    /// Atomically create or report a collision without modifying existing data.
    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation>;

    /// Create an immutable dependency of a pending publication. Providers
    /// which group media flushes must still make complete bytes readable and
    /// guarantee that [`Self::flush`] covers all earlier successful prepares,
    /// including collisions and writes by other cooperating handles.
    fn prepare<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.create(key, bytes)
    }

    /// Finish durability of prepared dependencies before authority publication.
    /// The default applies to providers with individually durable creation.
    fn flush(&self) -> Transfer<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    /// True only for the exact authority whose transaction log durably
    /// includes this provider's prepared writes. Forwarding adapters must
    /// delegate every operation to the same underlying provider.
    fn shares_log(&self, _authority: &authority::ExecutionAuthority) -> bool {
        false
    }

    /// Return exact object length or `Missing`.
    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64>;

    /// Stream one object in order, propagating sink errors and bounding buffers.
    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()>;

    /// Remove an object, succeeding also when already absent.
    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()>;

    /// Optional collection discovery. Return a full page unless exhausted.
    fn candidates<'a>(&'a self, _page: &'a BlobPage) -> Transfer<'a, Vec<Digest>> {
        Box::pin(async { Err(BlobError::Unavailable) })
    }
}

/// A single bounded transfer. No unverified data is released to callers.
pub struct BlobSink {
    limit: usize,
    bytes: Vec<u8>,
}

impl BlobSink {
    /// Maximum remaining response size.
    pub fn remaining(&self) -> usize {
        self.limit - self.bytes.len()
    }

    /// Append one fragment.
    ///
    /// # Errors
    /// Rejects excess data before appending it.
    pub fn push(&mut self, fragment: &[u8]) -> Result<(), BlobError> {
        if fragment.len() > self.remaining() {
            return Err(BlobError::Limit);
        }
        self.bytes
            .try_reserve(fragment.len())
            .map_err(|_| BlobError::Limit)?;
        self.bytes.extend_from_slice(fragment);
        Ok(())
    }
}

/// Namespace-bound immutable object client. Stream large histories as separate
/// bounded objects; each transfer buffers at most one object's logical contents.
#[derive(Clone)]
pub struct Blobs {
    namespace: Arc<str>,
    provider: Arc<dyn BlobProvider>,
    limit: usize,
    stage: Option<Arc<publication::Stage>>,
}

impl Blobs {
    /// Bind a provider to a single namespace and a nonzero byte limit.
    ///
    /// # Errors
    /// Rejects nonportable names or unusable limits.
    pub fn new(
        namespace: &str,
        provider: Arc<dyn BlobProvider>,
        limit: usize,
    ) -> Result<Self, BlobError> {
        if !valid_namespace(namespace) || !(1..=isize::MAX as usize).contains(&limit) {
            return Err(BlobError::Invalid);
        }
        Ok(Self {
            namespace: namespace.into(),
            provider,
            limit,
            stage: None,
        })
    }

    /// Maximum bytes of one object.
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// Declared restart guarantee.
    pub fn durability(&self) -> Durability {
        self.provider.durability()
    }

    /// Bind a content digest to this namespace.
    pub fn key(&self, digest: Digest) -> BlobKey {
        BlobKey {
            namespace: self.namespace.clone(),
            digest,
        }
    }

    /// Collect bounded chunks up to EOF before starting immutable publication.
    ///
    /// # Errors
    /// Rejects read errors, oversized streams and storage failures.
    pub async fn put_stream(&self, mut input: impl AsyncRead + Unpin) -> Result<Digest, BlobError> {
        let mut sink = BlobSink {
            limit: self.limit,
            bytes: Vec::new(),
        };
        let mut chunk = [0; 8192];
        loop {
            let size = (sink.remaining() + 1).min(chunk.len());
            let count = input
                .read(&mut chunk[..size])
                .await
                .map_err(|_| BlobError::Unavailable)?;
            if count == 0 {
                return self.put(sink.bytes).await;
            }
            sink.push(&chunk[..count])?;
        }
    }

    /// Store bytes once. A duplicate is successful only after exact verification.
    ///
    /// # Errors
    /// Fails on excess length, corrupt existing data or provider failure.
    pub async fn put(&self, bytes: Vec<u8>) -> Result<Digest, BlobError> {
        let digest = self.put_transient(bytes).await?;
        if let Some(stage) = &self.stage {
            stage.remember(digest)?;
        }
        Ok(digest)
    }

    async fn put_transient(&self, bytes: Vec<u8>) -> Result<Digest, BlobError> {
        self.write(bytes, self.stage.is_some()).await
    }

    // Only proposed runtime values can share a later publication barrier.
    // They are retained by live references, never by a permanent inventory.
    pub(crate) async fn propose(&self, bytes: Vec<u8>) -> Result<Digest, BlobError> {
        self.write(bytes, true).await
    }

    async fn write(&self, bytes: Vec<u8>, prepared: bool) -> Result<Digest, BlobError> {
        if bytes.len() > self.limit {
            return Err(BlobError::Limit);
        }
        let digest = hash_bytes(&bytes);
        if let Some(stage) = &self.stage {
            stage.check(digest)?;
        }
        let size = bytes.len();
        let key = self.key(digest);
        let outcome = if prepared {
            self.provider.prepare(&key, bytes).await?
        } else {
            self.provider.create(&key, bytes).await?
        };
        if outcome == Creation::Existing {
            self.get(digest, Some(size)).await?;
        }
        Ok(digest)
    }

    /// Obtain unverified metadata without reading content.
    ///
    /// # Errors
    /// Fails if absent, unavailable or too large.
    pub async fn length(&self, digest: Digest) -> Result<usize, BlobError> {
        let size = self.provider.length(&self.key(digest)).await?;
        if size > self.limit as u64 {
            return Err(BlobError::Limit);
        }
        Ok(size as usize)
    }

    /// Read and verify the whole object against its digest and optional exact size.
    ///
    /// # Errors
    /// Fails on invalid size, provider error, truncation or digest mismatch.
    pub async fn get(&self, digest: Digest, expected: Option<usize>) -> Result<Vec<u8>, BlobError> {
        let limit = expected.unwrap_or(self.limit);
        if limit > self.limit {
            return Err(BlobError::Limit);
        }
        let mut sink = BlobSink { limit, bytes: Vec::new() };
        self.provider.read(&self.key(digest), &mut sink).await?;
        if expected.is_some_and(|size| size != sink.bytes.len())
            || hash_bytes(&sink.bytes) != digest
        {
            return Err(BlobError::Corrupt);
        }
        Ok(sink.bytes)
    }

    /// Read a byte range of an object with a known size. A whole-object digest
    /// requires verifying even the bytes outside the requested range.
    ///
    /// # Errors
    /// Rejects invalid bounds before I/O, then applies the checks of [`Self::get`].
    pub async fn range(
        &self,
        digest: Digest,
        size: usize,
        range: std::ops::Range<usize>,
    ) -> Result<Vec<u8>, BlobError> {
        if range.start > range.end || range.end > size {
            return Err(BlobError::Invalid);
        }
        let mut bytes = self.get(digest, Some(size)).await?;
        let len = range.len();
        bytes.copy_within(range, 0);
        bytes.truncate(len);
        Ok(bytes)
    }

    /// Enumerate potential collection candidates, without reading any values.
    ///
    /// # Errors
    /// Unsupported listing, malformed order or limits outside 1 through 1000.
    pub async fn candidates(
        &self,
        after: Option<Digest>,
        limit: usize,
    ) -> Result<Vec<Digest>, BlobError> {
        if !(1..=1000).contains(&limit) {
            return Err(BlobError::Invalid);
        }
        let page = BlobPage {
            lower: self.key(after.unwrap_or(Digest::from_bytes([0; 32]))),
            exclusive: after.is_some(),
            limit,
        };
        let ids = self.provider.candidates(&page).await?;
        page.validate(&ids)?;
        Ok(ids)
    }

    /// Remove under an exclusive authority deletion reservation.
    ///
    /// # Errors
    /// Reconcile provider failures before releasing the reservation.
    pub async fn remove(&self, digest: Digest) -> Result<(), BlobError> {
        self.provider.remove(&self.key(digest)).await
    }
}

fn valid_namespace(namespace: &str) -> bool {
    (1..=128).contains(&namespace.len())
        && namespace
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[test]
fn rejects_oversized_fragment_before_copying() {
    let mut sink = BlobSink {
        limit: 3,
        bytes: Vec::new(),
    };
    sink.push(b"ab").unwrap();
    assert_eq!(sink.push(b"cd"), Err(BlobError::Limit));
    assert_eq!(sink.bytes, b"ab");
}
