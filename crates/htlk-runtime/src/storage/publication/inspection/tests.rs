use super::*;
use crate::storage::publication::tests::{Fixed, start};
use std::sync::Arc;

#[tokio::test]
async fn header_reads_skip_journal_but_never_substitute_a_warm_revision_or_fence() {
    let store = PortableStore::ephemeral("recent", Arc::new(Fixed), Limits::default()).unwrap();
    let view = start(&store).await;
    let m = view.manifest();
    let run = &m.stream.run;
    let first = store.at_position(run, 1).await.unwrap();
    let old = store.inspect_boundary(first).await.unwrap().0;
    assert_eq!(old.sequence, 1);
    assert_eq!(old.owner, None);
    store.blobs.remove(m.segment).await.unwrap();
    assert_eq!(
        store
            .header_at(run, store.current(run).await.unwrap())
            .await
            .unwrap(),
        *view.state().header()
    );
    assert_eq!(store.inspect_boundary(first).await.unwrap().0, old);
    assert!(store.open(run.clone(), 10).await.is_err());
    let mut row = store.at_position(run, 2).await.unwrap();
    assert_eq!(
        store.discover(row.key, row.head).await.unwrap(),
        Some(run.clone())
    );
    row.head.fence += 1;
    assert!(store.inspect_boundary(row).await.is_err());
    row.head.generation += 1;
    assert!(store.discover(row.key, row.head).await.is_err());
}

#[tokio::test]
async fn historical_headers_cannot_be_substituted_across_streams_or_revisions() {
    let store = PortableStore::ephemeral("pins", Arc::new(Fixed), Limits::default()).unwrap();
    let view = start(&store).await;
    let m = view.manifest();
    let row = store.at_position(&m.stream.run, 2).await.unwrap();
    let index = Index::new(&m.stream, store.blobs(), store.limits(), 64, 32).unwrap();
    let object = index
        .get(m.index, IndexKey::Evidence("inspection", "boundary"))
        .await
        .unwrap()
        .unwrap();
    let bytes = store.blobs().get(object, None).await.unwrap();
    let Array(fields) = cbor::decode(&bytes, store.limits()).unwrap() else {
        panic!()
    };
    for (slot, bad) in [
        (0, text("htlk.inspection/0.2")),
        (1, text("other")),
        (2, text("another")),
        (3, Integer(1)),
    ] {
        let mut wrong = fields.clone();
        wrong[slot] = bad;
        assert_eq!(
            decode_boundary(row.head, m, &Array(wrong)),
            Err(StoreError::Corrupt)
        );
    }
    let mut wrong = m.clone();
    wrong.status = crate::records::RunStatus::Failed;
    assert_eq!(
        checked_header(&wrong, view.state()),
        Err(StoreError::Corrupt)
    );
    let mut wrong = m.clone();
    wrong.fingerprint = hash_bytes(b"another executable");
    assert_eq!(
        checked_header(&wrong, view.state()),
        Err(StoreError::Corrupt)
    );
}
