use super::*;
use crate::store::InspectionRunFilter;

#[tokio::test]
async fn frozen_headers_creation_order_and_independent_changes() {
    let store = partition(&["early", "later"]).await;
    let run = seed("early").run_id;
    let at = store.inspection_position_at(1).await.unwrap();
    let old = store
        .open_inspection_snapshot(&run, Some(&at))
        .await
        .unwrap();
    assert_eq!(
        store
            .open_inspection_snapshot(&seed("later").run_id, Some(&at))
            .await,
        Err(StoreError::Missing)
    );
    let lease = store.acquire(&run, "worker".into(), 7, 100).await.unwrap();
    let writes = vec![write("z", None, false, 5), write("a", None, true, 3)];
    store
        .commit(&lease, transition("write", writes, 7))
        .await
        .unwrap();
    let now = store.open_inspection_snapshot(&run, None).await.unwrap();
    assert_eq!(now.header().sequence, 3);
    assert_eq!(now.header().owner.as_deref(), Some("worker"));
    assert_eq!(
        store
            .open_inspection_snapshot(&run, Some(&at))
            .await
            .unwrap(),
        old
    );
    assert!(old.header().owner.is_none());
    let filter = InspectionRunFilter {
        run_id: Some(seed("later").run_id),
        ..Default::default()
    };
    let page = store
        .inspection_runs(None, filter.clone(), 0, 1)
        .await
        .unwrap();
    assert!(page.runs.is_empty());
    let page = store
        .inspection_runs(Some(now.position()), filter, page.next.unwrap(), 20)
        .await
        .unwrap();
    assert_eq!(page.runs[0].run_id, seed("later").run_id);
    assert!(page.next.is_none());
    check_offsets(&store, now.position(), &at).await;
    let foreign = Store::in_memory(Default::default())
        .await
        .unwrap()
        .inspection_position()
        .await
        .unwrap();
    assert_eq!(
        store.open_inspection_snapshot(&run, Some(&foreign)).await,
        Err(StoreError::Invalid)
    );
}

async fn check_offsets(store: &Store, now: &StorePosition, at: &StorePosition) {
    let all = store.inspection_changes(0, None, 10).await.unwrap();
    assert_eq!(all.len(), 6);
    assert_eq!(all[4].key.as_ref().unwrap().id, "a");
    assert_eq!(all[5].key.as_ref().unwrap().id, "z");
    let authority = store.partition().unwrap().unwrap().storage.authority();
    authority
        .offset(Digest::from_bytes([3; 32]), Some(0))
        .await
        .unwrap();
    let mut offset = 0;
    for item in &all {
        let next = store
            .inspection_changes(offset, Some(now), 1)
            .await
            .unwrap();
        assert_eq!(next.as_slice(), std::slice::from_ref(item));
        offset = item.cursor;
    }
    assert!(
        store
            .inspection_changes(offset, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.inspection_changes(0, Some(at), 10).await.unwrap(),
        all[..1]
    );
}
