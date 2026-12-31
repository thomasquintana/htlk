use super::*;
use crate::storage::{
    Blobs, MemoryBlobs,
    codec::{Checkpoint, Dependencies, Index, IndexKey, Manifest, export_journal},
};
use std::sync::Arc;

mod inspection;
mod lifecycle;

struct Clock;

impl crate::clock::CoordinatorClock for Clock {
    fn now_ms(&self) -> Result<i64, crate::failure::RuntimeFailure> {
        Ok(7)
    }
}

pub(super) async fn partition(names: &[&str]) -> Store {
    with_limits(names, Limits::default()).await
}

async fn with_limits(names: &[&str], limits: Limits) -> Store {
    use crate::storage::{PortableStore, codec::Batch};
    let original = Store::in_memory(Default::default()).await.unwrap();
    let storage = PortableStore::ephemeral("tests", Arc::new(Clock), limits.clone()).unwrap();
    for name in names {
        let run = seed(name);
        original.create_run(run.clone()).await.unwrap();
        let entries = original.journal(&run.run_id, 0, 1).await.unwrap();
        storage
            .create(
                run.run_id,
                Batch {
                    id: "start".into(),
                    entries,
                },
                Default::default(),
            )
            .await
            .unwrap();
    }
    original.close().await.unwrap();
    Store::portable(
        storage,
        StoreConfig {
            limits,
            ..Default::default()
        },
        Default::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn portable_history_matches_independent_committed_rows() {
    let store = Store::in_memory(StoreConfig::default()).await.unwrap();
    let seed = seed("portable");
    let id = &seed.run_id;
    store.create_run(seed.clone()).await.unwrap();
    let lease = store.acquire(id, "worker".into(), 1, 100).await.unwrap();
    let changes = vec![write("a", None, false, 42), write("b", None, true, 9)];
    let commit = store
        .commit(&lease, transition("decision", changes, 2))
        .await
        .unwrap();
    let pin = store.open_inspection_snapshot(id, None).await.unwrap();
    let blobs = Blobs::new("compare", Arc::new(MemoryBlobs::default()), 65536).unwrap();
    let old = export_journal(&store, &pin, &blobs).await.unwrap();
    let codec = Checkpoint::new(&old.stream, &blobs, &store.config().limits, 1, 10).unwrap();
    let initial = codec.replay(&old, 10).await.unwrap();
    assert_eq!(initial.header(), pin.header());
    assert_eq!(initial.command("decision").unwrap().1, commit);
    let mut dependencies = Dependencies::default();
    dependencies
        .origins
        .insert(seed.fingerprint, seed.fingerprint);
    let checkpoint = codec
        .write(&initial, old.segment, &dependencies)
        .await
        .unwrap();
    let last = write("a", Some(1), true, 91);
    store
        .commit(&lease, transition("final", vec![last.clone()], 3))
        .await
        .unwrap();
    let now = store.open_inspection_snapshot(id, None).await.unwrap();
    let mut head = export_journal(&store, &now, &blobs).await.unwrap();
    let index = Index::new(&head.stream, &blobs, &store.config().limits, 64, 32).unwrap();
    assert_eq!(
        index
            .get(head.index, IndexKey::Journal(commit.sequence))
            .await
            .unwrap(),
        Some(old.segment)
    );
    head.checkpoint = Some(checkpoint);
    let bytes = head.encode(&store.config().limits).unwrap();
    let head = Manifest::decode(&old.stream, &bytes, &store.config().limits).unwrap();
    let replay = codec.replay(&head, 2).await.unwrap();
    assert_eq!(replay.header(), &store.run_header(id).await.unwrap());
    assert_eq!(replay.records().count(), 2);
    for record in replay.records() {
        assert_eq!(record, &store.record(id, &record.key).await.unwrap());
    }
    assert_eq!(
        initial.record(&last.key).unwrap().payload,
        Value::Integer(42)
    );
    assert_eq!(replay.command("decision"), initial.command("decision"));
    assert!(codec.replay(&head, 1).await.is_err());
}
