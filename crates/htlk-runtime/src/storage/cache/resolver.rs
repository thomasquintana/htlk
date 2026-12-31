//! Selected reads from an authority-pinned manifest.
use super::{DiskCache, Downloads, EntityCache};
use crate::{
    artifact::ArtifactMetadata,
    identity::{ArtifactId, ValueDigest},
    storage::{
        PortableStore,
        codec::{Index, IndexKey, Manifest},
    },
    store::StoreError,
};
use htlk_executable::{
    cbor::{Limits, Value},
    digest::Digest,
};
use std::sync::Arc;

/// Current request-scoped authorization. The trusted caller supplies a pinned
/// manifest and protects the selected bytes from collection during the read.
/// Implementations must never use a historic grant or cached retention decision.
pub trait ArtifactAccess {
    /// Check discovery before reading metadata or disclosing existence.
    fn discover(&self, pin: &Manifest, id: ArtifactId) -> Result<(), StoreError>;

    /// Check current label and metadata access.
    fn metadata(&self, pin: &Manifest, metadata: &ArtifactMetadata) -> Result<(), StoreError>;

    /// Independently check content rights and current producing-run expiry.
    fn content(&self, pin: &Manifest, metadata: &ArtifactMetadata) -> Result<(), StoreError>;
}

/// Trusted resolver for one namespace and security domain. Mutable state
/// remains outside the cache. Index references come from a committed head.
pub struct Resolver {
    downloads: Downloads,
    entities: EntityCache,
    partition: Option<PortableStore>,
}

impl PortableStore {
    /// Bind a cache to this authority so every content selection also checks
    /// live expiry, including hits from old manifests and other processes.
    ///
    /// # Errors
    /// Rejects a zero transfer concurrency limit.
    pub fn resolver(
        &self,
        disk: Option<DiskCache>,
        concurrency: usize,
        capacity: usize,
    ) -> Result<Resolver, StoreError> {
        let downloads = Downloads::new(self.blobs().clone(), disk, concurrency)?;
        let mut resolver = Resolver::new(downloads, self.limits().clone(), capacity);
        resolver.partition = Some(self.clone());
        Ok(resolver)
    }
}

impl Resolver {
    /// Construct an isolated resolver; `capacity` is decoded resident bytes.
    pub fn new(downloads: Downloads, limits: Limits, capacity: usize) -> Self {
        Self {
            downloads,
            entities: EntityCache::new(limits, capacity),
            partition: None,
        }
    }

    /// Select protected metadata without touching artifact content.
    ///
    /// # Errors
    /// Missing or malformed data, wrong namespace or current access denial.
    pub async fn metadata(
        &self,
        pin: &Manifest,
        id: ArtifactId,
        access: &impl ArtifactAccess,
    ) -> Result<ArtifactMetadata, StoreError> {
        access.discover(pin, id)?;
        let limits = &self.entities.limits;
        let index = Index::new(&pin.stream, &self.downloads.blobs, limits, 256, 32)?;
        let target = index
            .get(pin.index, IndexKey::Artifact(&id.to_string()))
            .await?
            .ok_or(StoreError::Missing)?;
        let value = self.entity(target, None).await?;
        let metadata =
            ArtifactMetadata::from_value(&value, limits).map_err(|_| StoreError::Corrupt)?;
        if metadata.artifact_id() != id {
            return Err(StoreError::Corrupt);
        }
        authorize_metadata(access, pin, &metadata)?;
        Ok(metadata)
    }

    /// Resolve one selected artifact. Checks are repeated after waiting, and
    /// the typed digest is checked against this producer even on a cache hit.
    ///
    /// # Errors
    /// Denial, expiry, oversized or corrupt values, or unavailable provider.
    pub async fn value(
        &self,
        pin: &Manifest,
        id: ArtifactId,
        max_bytes: usize,
        access: &impl ArtifactAccess,
    ) -> Result<Arc<Value>, StoreError> {
        if !(1..=self.entities.limits.max_document_bytes).contains(&max_bytes) {
            return Err(StoreError::Invalid);
        }
        let meta = self.metadata(pin, id, access).await?;
        access.content(pin, &meta)?;
        let value = self.select(&meta, max_bytes).await?;
        let typed = ValueDigest::new(meta.value_type(), &value, &self.entities.limits)
            .map_err(|_| StoreError::Corrupt)?;
        if typed != meta.content_digest() {
            return Err(StoreError::Corrupt);
        }
        authorize_metadata(access, pin, &meta)?;
        access.content(pin, &meta)?;
        Ok(value)
    }

    async fn select(&self, meta: &ArtifactMetadata, max: usize) -> Result<Arc<Value>, StoreError> {
        self.live(meta).await?;
        let result = self.entity(meta.storage_reference(), Some(max)).await;
        self.live(meta).await?;
        result
    }

    async fn live(&self, meta: &ArtifactMetadata) -> Result<(), StoreError> {
        if let Some(store) = &self.partition
            && let Err(error) = store.artifact_reference(meta.artifact_id()).await
        {
            if error == StoreError::Expired {
                self.invalidate(meta.storage_reference()).await;
            }
            return Err(error);
        }
        Ok(())
    }

    async fn entity(&self, id: Digest, bound: Option<usize>) -> Result<Arc<Value>, StoreError> {
        if let Some((value, size)) = self.entities.lookup(id) {
            check_size(size, bound)?;
            return Ok(value);
        }
        if let Some(max) = bound {
            let size = self.downloads.blobs.length(id).await?;
            check_size(size, Some(max))?;
        }
        let data = self.downloads.get(id).await?;
        check_size(data.len(), bound)?;
        Ok(self.entities.decode(id, &data)?)
    }

    /// Evict resident and local bytes without changing current retention.
    pub async fn invalidate(&self, id: Digest) {
        self.entities.invalidate(id);
        self.downloads.invalidate(id).await;
    }
}

fn check_size(size: usize, bound: Option<usize>) -> Result<(), StoreError> {
    if bound.is_some_and(|max| size > max) {
        return Err(StoreError::Budget);
    }
    Ok(())
}

fn authorize_metadata(
    access: &impl ArtifactAccess,
    pin: &Manifest,
    meta: &ArtifactMetadata,
) -> Result<(), StoreError> {
    access.discover(pin, meta.artifact_id())?;
    access.metadata(pin, meta)
}
