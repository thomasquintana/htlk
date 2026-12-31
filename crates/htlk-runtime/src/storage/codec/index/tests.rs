use super::*;
use crate::{
    identity::RunId,
    storage::{MemoryBlobs, codec::Manifest},
    store::JournalEntry,
};
use htlk_executable::digest::hash_bytes;
use std::sync::Arc;

#[tokio::test]
async fn coincident_identifiers_are_disjoint_across_record_versions_and_index_domains() {
    let limits = Limits::default();
    let stream = Stream {
        namespace: "ns".into(),
        run: RunId::new("r".into(), &limits).unwrap(),
    };
    let store = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 4096).unwrap();
    let index = Index::new(&stream, &store, &limits, 2, 16).unwrap();
    let key = RecordKey {
        family: RecordFamily::Scope,
        id: "1".into(),
    };
    let keys = || {
        [
            IndexKey::Record(&key, 1),
            IndexKey::Record(&key, 2),
            IndexKey::Artifact("1"),
            IndexKey::Evidence("late", "1"),
            IndexKey::Evidence("mcp", "1"),
            IndexKey::Origin(hash_bytes(b"1")),
            IndexKey::Checkpoint(1),
            IndexKey::Journal(1),
        ]
    };
    let mut root = None;
    for (n, k) in keys().into_iter().enumerate() {
        root = Some(
            index
                .insert(root, k, hash_bytes(&n.to_be_bytes()))
                .await
                .unwrap(),
        );
    }
    let root = root.unwrap();
    for (n, k) in keys().into_iter().enumerate() {
        assert_eq!(
            index.get(root, k).await.unwrap(),
            Some(hash_bytes(&n.to_be_bytes()))
        );
    }
    assert!(index.get(root, IndexKey::Record(&key, 0)).await.is_err());
    assert!(index.get(root, IndexKey::Checkpoint(-1)).await.is_err());
    assert_eq!(
        index.get(root, IndexKey::Record(&key, 3)).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn immutable_splits_preserve_old_roots_and_skip_unselected_pages() {
    let limits = Limits::default();
    let stream = Stream {
        namespace: "ns".into(),
        run: RunId::new("r".into(), &limits).unwrap(),
    };
    let store = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 4096).unwrap();
    let index = Index::new(&stream, &store, &limits, 3, 10).unwrap();
    let target = |n: i64| hash_bytes(&n.to_be_bytes());
    let first = index
        .insert(None, IndexKey::Journal(1), target(1))
        .await
        .unwrap();
    let mut root = first;
    for n in (2..=60).rev() {
        root = index
            .insert(Some(root), IndexKey::Journal(n), target(n))
            .await
            .unwrap();
    }
    for n in 1..=60 {
        assert_eq!(
            index.get(root, IndexKey::Journal(n)).await.unwrap(),
            Some(target(n))
        );
    }
    assert!(
        index
            .get(first, IndexKey::Journal(2))
            .await
            .unwrap()
            .is_none()
    );
    assert!(index.get(first, IndexKey::Journal(-1)).await.is_err());
    assert!(
        index
            .insert(Some(root), IndexKey::Journal(2), target(1))
            .await
            .is_err()
    );
    assert_eq!(
        index
            .insert(Some(root), IndexKey::Journal(1), target(1))
            .await
            .unwrap(),
        root
    );
    let (_, mut path) = index
        .path(root, &IndexKey::Journal(1).encode(&limits).unwrap())
        .await
        .unwrap();
    let (page, _) = path.pop().unwrap();
    store.remove(page.slots[0].1).await.unwrap();
    assert!(index.get(root, IndexKey::Journal(1)).await.is_err());
    assert_eq!(
        index.get(root, IndexKey::Journal(60)).await.unwrap(),
        Some(target(60))
    );
}

#[test]
fn manifest_matches_exact_replay_boundary() {
    use crate::store::{JournalEvent, ReplayState};
    let limits = Limits::default();
    let run = RunId::new("r".into(), &limits).unwrap();
    let id = hash_bytes(b"graph");
    let root = hash_bytes(b"scope");
    let segment = hash_bytes(b"segment");
    let entry = JournalEntry {
        run_id: run.clone(),
        sequence: 1,
        event: JournalEvent::RunCreated,
        record_version: "0.1",
        actor: "owner".into(),
        causation: "initial".into(),
        command_id: None,
        timestamp_ms: 1,
        payload: Array(vec![reference(Some(id)), reference(Some(root))]),
    };
    let replay = ReplayState::begin(&entry, &limits).unwrap();
    let stream = Stream {
        namespace: "ns".into(),
        run,
    };
    let mut manifest = Manifest {
        stream: stream.clone(),
        generation: 1,
        previous: None,
        fingerprint: id,
        root: replay.header().root_scope,
        status: replay.header().status,
        through: 1,
        timestamp_ms: 1,
        segment,
        checkpoint: None,
        index: hash_bytes(b"index"),
    };
    let data = manifest.encode(&limits).unwrap();
    assert_eq!(Manifest::decode(&stream, &data, &limits).unwrap(), manifest);
    manifest.verify(replay.header(), segment).unwrap();
    assert!(manifest.verify(replay.header(), root).is_err());
    manifest.through = 2;
    assert!(manifest.verify(replay.header(), segment).is_err());
    manifest.generation = 2;
    assert!(manifest.encode(&limits).is_err());
}
