use super::*;
use crate::storage::{cache::ArtifactAccess, codec::Manifest};
use RetentionDisposition::{Expired, Protected};
use std::sync::atomic::{AtomicI64, Ordering};

struct Allow;

impl ArtifactAccess for Allow {
    fn discover(&self, _: &Manifest, _: ArtifactId) -> Result<(), StoreError> {
        Ok(())
    }

    fn metadata(&self, _: &Manifest, _: &ArtifactMetadata) -> Result<(), StoreError> {
        Ok(())
    }

    fn content(&self, _: &Manifest, _: &ArtifactMetadata) -> Result<(), StoreError> {
        Ok(())
    }
}

#[tokio::test]
async fn current_expiry_overrides_permissive_grants_and_evicts_warm_copies() {
    use crate::storage::cache::DiskCache;
    let (store, clock) = partition();
    clock.set(1);
    let (artifact, lease) = publish_input(&store, "cached").await;
    let storage = &store.partition().unwrap().unwrap().storage;
    let pinned = storage.open(lease.run_id().clone(), 16).await.unwrap();
    let pin = pinned.manifest();
    let path = std::env::temp_dir().join(format!("htlk-expired-{}", std::process::id()));
    std::fs::create_dir(&path).unwrap();
    let disk = DiskCache::open(&path, 65536, Duration::from_secs(60))
        .await
        .unwrap();
    let resolver = storage.resolver(Some(disk.clone()), 2, 65536).unwrap();
    let meta = artifact.metadata();
    let id = meta.artifact_id();
    let read = || resolver.value(pin, id, 4096, &Allow);
    let value = read().await.unwrap();
    assert!(Arc::ptr_eq(&value, &read().await.unwrap()));
    finish(&store, &lease).await;
    assert_eq!(
        store.expire_artifact(meta, "owner", 1, 0).await.unwrap(),
        Expired { at_ms: 1 }
    );
    collect_pages(&store).await;
    assert!(disk.get(meta.storage_reference()).await.is_some());
    assert_eq!(read().await, Err(StoreError::Expired));
    assert!(disk.get(meta.storage_reference()).await.is_none());
    assert_eq!(resolver.metadata(pin, id, &Allow).await.unwrap(), *meta);
    assert_eq!(read().await, Err(StoreError::Expired));
    drop(resolver);
    drop(disk);
    std::fs::remove_dir_all(path).unwrap();
}

#[derive(Default)]
struct Clock(AtomicI64);

impl Clock {
    fn set(&self, now: i64) {
        self.0.store(now, Ordering::SeqCst)
    }
}

impl crate::clock::CoordinatorClock for Clock {
    fn now_ms(&self) -> Result<i64, RuntimeFailure> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

fn partition() -> (Store, Arc<Clock>) {
    let clock = Arc::new(Clock::default());
    let storage =
        crate::storage::PortableStore::ephemeral("expiry", clock.clone(), Limits::default())
            .unwrap();
    (
        Store::portable(storage, Default::default(), Default::default()).unwrap(),
        clock,
    )
}

async fn publish_input(store: &Store, name: &str) -> (PreparedArtifact, RunLease) {
    let (_, [artifact], lease) = setup_in(store.clone(), name).await;
    store.stage_artifact(&artifact).await.unwrap();
    store
        .commit(&lease, transition("publish", vec![write(&artifact)]))
        .await
        .unwrap();
    (artifact, lease)
}

async fn collect_pages(store: &Store) {
    assert_eq!(
        store.collect_garbage(None, 0).await,
        Err(StoreError::Invalid)
    );
    let mut after = None;
    loop {
        let page = store.collect_garbage(after, 13).await.unwrap();
        assert!(page.scanned <= 13 && page.removed <= page.scanned);
        if page.next.is_none() {
            break;
        }
        assert!(page.next > after);
        after = page.next;
    }
}

#[tokio::test]
async fn shared_addresses_survive_until_the_last_expiry_and_replay_survives_collection() {
    let (store, time) = partition();
    time.set(1);
    let (one, producer) = publish_input(&store, "first").await;
    let (two, other) = publish_input(&store, "second").await;
    let storage = &store.partition().unwrap().unwrap().storage;
    let blobs = storage.blobs();
    let address = one.metadata().storage_reference();
    assert_eq!(address, two.metadata().storage_reference());
    assert_ne!(one.metadata().artifact_id(), two.metadata().artifact_id());
    let orphan = blobs.put(b"unaccepted".to_vec()).await.unwrap();
    finish(&store, &producer).await;
    let expire = async |a: &PreparedArtifact| {
        assert_eq!(
            store
                .expire_artifact(a.metadata(), "owner", 1, 0)
                .await
                .unwrap(),
            Expired { at_ms: 1 }
        );
    };
    expire(&one).await;
    let old = store
        .open_inspection_snapshot(producer.run_id(), None)
        .await
        .unwrap();
    collect_pages(&store).await;
    assert_eq!(
        blobs.length(orphan).await,
        Err(crate::storage::BlobError::Missing)
    );
    assert_eq!(blobs.get(address, None).await.unwrap(), two.bytes());
    finish(&store, &other).await;
    expire(&two).await;
    let before = storage.authority().watermark().await.unwrap();
    assert!(store.collect_garbage(None, 256).await.unwrap().removed >= 1);
    assert_eq!(
        blobs.length(address).await,
        Err(crate::storage::BlobError::Missing)
    );
    assert_eq!(storage.authority().watermark().await.unwrap().1, before.1);
    let recovered = storage.open(producer.run_id().clone(), 128).await.unwrap();
    assert_eq!(recovered.state().header(), old.header());
    assert_eq!(
        store
            .inspection_record(&old, &write(&one).key)
            .await
            .unwrap()
            .payload,
        write(&one).payload
    );
    expire(&one).await;
}

#[tokio::test]
async fn expiry_honors_nested_consumers_and_retains_only_metadata_for_old_snapshots() {
    let (store, time) = partition();
    time.set(1);
    let (artifact, producer) = publish_input(&store, "producer").await;
    let meta = artifact.metadata();
    let id = meta.artifact_id();
    let expire = |now| store.expire_artifact(meta, "host", now, 5);
    assert_eq!(expire(1).await.unwrap(), Protected);
    finish(&store, &producer).await;
    let old = store
        .open_inspection_snapshot(producer.run_id(), None)
        .await
        .unwrap();
    let (_, [], consumer) = setup_in(store.clone(), "consumer").await;
    let mut link = write(&artifact);
    link.key = RecordKey {
        family: RecordFamily::Observation,
        id: "nested".into(),
    };
    link.payload = Value::Array(vec![Value::Text(id.to_string())]);
    store
        .commit(&consumer, transition("link", vec![link.clone()]))
        .await
        .unwrap();
    time.set(6);
    assert_eq!(expire(6).await.unwrap(), Protected);
    time.set(7);
    finish(&store, &consumer).await;
    time.set(11);
    assert_eq!(expire(11).await.unwrap(), Protected);
    time.set(12);
    assert_eq!(expire(12).await.unwrap(), Expired { at_ms: 12 });
    time.set(16);
    assert_eq!(expire(16).await.unwrap(), Expired { at_ms: 12 });
    let key = write(&artifact).key;
    assert_eq!(
        store.inspection_record(&old, &key).await.unwrap().payload,
        write(&artifact).payload
    );
    assert_eq!(&store.artifact_metadata(id).await.unwrap(), meta);
    assert_eq!(
        store
            .artifact_bytes_limited(id, meta.storage_reference(), 1)
            .await,
        Err(StoreError::Expired)
    );
    let tail = store
        .journal(producer.run_id(), old.header().sequence, 5)
        .await
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].event, JournalEvent::ArtifactExpired);
    let (_, [], late) = setup_in(store.clone(), "late").await;
    assert_eq!(
        store.commit(&late, transition("after", vec![link])).await,
        Err(StoreError::Expired)
    );
}

#[tokio::test]
async fn producer_promises_outlive_shorter_deployments_and_malformed_usage_fails_closed() {
    for duration in [-1, 0, 10] {
        let (store, time) = partition();
        time.set(1);
        let (artifact, lease) = publish_input(&store, "audit").await;
        let mut usage = write(&artifact);
        usage.key = RecordKey {
            family: RecordFamily::Usage,
            id: "run".into(),
        };
        usage.payload = Value::Map(
            Map::try_from_entries([("audit_retention_ms".into(), Value::Integer(duration))])
                .unwrap(),
        );
        let mut end = transition("end", vec![usage]);
        end.next_status = Some(RunStatus::Succeeded);
        store.commit(&lease, end).await.unwrap();
        let expire = |now| store.expire_artifact(artifact.metadata(), "owner", now, 0);
        time.set(10);
        if duration <= 0 {
            assert_eq!(expire(10).await, Err(StoreError::Corrupt));
        } else {
            assert_eq!(expire(10).await.unwrap(), Protected);
            time.set(11);
            assert_eq!(expire(11).await.unwrap(), Expired { at_ms: 11 });
        }
    }
}
