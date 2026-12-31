use super::*;
use crate::{
    artifact::ArtifactMetadata,
    identity::ArtifactId,
    storage::{
        Blobs, MemoryBlobs,
        cache::{ArtifactAccess, Downloads, Resolver},
        codec::{Index, IndexKey, Manifest, Stream},
    },
};
use std::{cell::Cell, sync::Arc};

struct Access(Cell<Option<StoreError>>);

impl ArtifactAccess for Access {
    fn discover(&self, _: &Manifest, _: ArtifactId) -> Result<(), StoreError> {
        Ok(())
    }

    fn metadata(&self, _: &Manifest, _: &ArtifactMetadata) -> Result<(), StoreError> {
        Ok(())
    }

    fn content(&self, _: &Manifest, _: &ArtifactMetadata) -> Result<(), StoreError> {
        self.0.get().map_or(Ok(()), Err)
    }
}

#[actix::test]
async fn pinned_metadata_never_fetches_values_and_hot_hits_recheck_current_rights() {
    let store = Store::in_memory(StoreConfig::default()).await.unwrap();
    let (run, admitted) = initialize(&store).await;
    let artifact = publish(&store, &run, &admitted).await;
    let header = store.run_header(&run).await.unwrap();
    let limits = &store.config().limits;
    let blobs = Blobs::new(
        "test",
        Arc::new(MemoryBlobs::default()),
        limits.max_document_bytes,
    )
    .unwrap();
    let stream = Stream {
        namespace: "test".into(),
        run,
    };
    let id = artifact.metadata().artifact_id();
    let encoded = cbor::encode(&artifact.metadata().to_value(limits).unwrap(), limits).unwrap();
    let metadata = blobs.put(encoded).await.unwrap();
    let index = Index::new(&stream, &blobs, limits, 16, 8)
        .unwrap()
        .insert(None, IndexKey::Artifact(&id.to_string()), metadata)
        .await
        .unwrap();
    let head = Manifest {
        stream,
        generation: 1,
        previous: None,
        fingerprint: header.fingerprint,
        root: header.root_scope,
        status: header.status,
        timestamp_ms: header.last_time_ms,
        through: header.sequence,
        segment: Digest::from_bytes([0; 32]),
        checkpoint: None,
        index,
    };
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        check(&blobs, &head, &artifact),
    )
    .await
    .unwrap();
}

async fn check(blobs: &Blobs, head: &Manifest, artifact: &PreparedArtifact) {
    let id = artifact.metadata().artifact_id();
    let resolver = |capacity| {
        Resolver::new(
            Downloads::new(blobs.clone(), None, 1).unwrap(),
            Limits::default(),
            capacity,
        )
    };
    let cached = resolver(8192);
    let uncached = resolver(0);
    let policy = Access(Cell::new(Some(StoreError::Fenced)));
    for bound in [0, Limits::default().max_document_bytes + 1] {
        assert_eq!(
            cached.value(head, id, bound, &policy).await,
            Err(StoreError::Invalid)
        );
    }
    let meta = cached.metadata(head, id, &policy).await.unwrap();
    assert_eq!(meta.artifact_id(), id);
    let size = artifact.bytes().len();
    assert_eq!(
        cached.value(head, id, size, &policy).await,
        Err(StoreError::Fenced)
    );
    let digest = blobs.put(artifact.bytes().to_owned()).await.unwrap();
    policy.0.set(None);
    let value = cached.value(head, id, size, &policy).await.unwrap();
    assert_eq!(
        uncached.value(head, id, size, &policy).await.unwrap(),
        value
    );
    assert!(Arc::ptr_eq(
        &value,
        &cached.value(head, id, size, &policy).await.unwrap()
    ));
    assert!(cached.value(head, id, size - 1, &policy).await.is_err());
    policy.0.set(Some(StoreError::Expired));
    assert_eq!(
        cached.value(head, id, size, &policy).await,
        Err(StoreError::Expired)
    );
    policy.0.set(Some(StoreError::Fenced));
    assert_eq!(
        cached.value(head, id, size, &policy).await,
        Err(StoreError::Fenced)
    );
    cached.invalidate(digest).await;
    policy.0.set(None);
    assert!(!Arc::ptr_eq(
        &value,
        &cached.value(head, id, size, &policy).await.unwrap()
    ));
}
