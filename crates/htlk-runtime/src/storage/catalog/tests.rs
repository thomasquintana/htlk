use super::*;
#[cfg(feature = "postgres")]
mod postgres;
mod worker;
use crate::storage::publication::tests::{Fixed, start};
use htlk_executable::{cbor::Limits, digest::hash_bytes};
use std::sync::Arc;

fn store() -> PortableStore {
    PortableStore::ephemeral("reports", Arc::new(Fixed), Limits::default()).unwrap()
}

#[tokio::test]
async fn historical_summaries_use_exact_objects_without_a_consumer() {
    let store = store();
    let fp = hash_bytes(b"graph");
    let register =
        |source: &[u8]| store.register(fp, Some(b"private graph".to_vec()), source.to_vec());
    register(b"first").await.unwrap();
    let view = start(&store).await;
    register(b"second").await.unwrap();
    let before = store.authority().watermark().await.unwrap();
    assert_eq!(before, (4, 2));
    for (serial, count) in [(1, 1), (4, 2)] {
        let event = store.catalog_event(serial).await.unwrap().unwrap();
        assert!(
            matches!(event.updates.as_slice(),[Summary::Registration{fingerprint,sources,..}] if *fingerprint==fp && *sources==count)
        );
    }
    let created = store.catalog_event(2).await.unwrap().unwrap();
    assert_eq!(
        (created.serial, created.position, created.time_ms),
        (2, 1, 20)
    );
    assert!(
        matches!(created.updates.as_slice(),[Summary::Run{sequence:1,generation:1,manifest,..}] if Some(*manifest)==view.manifest().previous)
    );
    let acquired = store.catalog_event(3).await.unwrap().unwrap();
    assert!(
        matches!(acquired.updates.as_slice(),[Summary::Run{sequence:2,generation:2,manifest,..}] if *manifest==view.head().object)
    );
    assert_eq!(store.catalog_event(5).await.unwrap(), None);
    assert_eq!(store.catalog_event(0).await, Err(StoreError::Invalid));
    assert_eq!(store.authority().watermark().await.unwrap(), before);
}
