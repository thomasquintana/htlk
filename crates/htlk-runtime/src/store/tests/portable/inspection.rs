use super::*;
use crate::store::InspectionRunFilter;

#[tokio::test]
async fn historical_filters_include_zero_and_reject_invalid_pins_and_ranges() {
    let store = partition(&["created"]).await;
    let run = seed("created");
    let snapshot = store
        .open_inspection_snapshot(&run.run_id, None)
        .await
        .unwrap();
    let pin = snapshot.position();
    let list = |since_ms, until_ms, after| {
        store.inspection_runs(
            Some(pin),
            InspectionRunFilter {
                since_ms,
                until_ms,
                run_id: Some(run.run_id.clone()),
                fingerprint: Some(run.fingerprint),
                status: Some(RunStatus::Running),
            },
            after,
            1,
        )
    };
    assert_eq!(
        list(Some(0), Some(0), 0).await.unwrap().runs,
        [snapshot.header().clone()]
    );
    for (start, end, cursor) in [(0, 0, -1), (-1, 0, 0), (0, -1, 0), (1, 0, 0)] {
        assert_eq!(
            list(Some(start), Some(end), cursor).await.unwrap_err(),
            StoreError::Invalid
        );
    }
    for position in [-1, pin.number() + 1] {
        assert_eq!(
            store.inspection_position_at(position).await,
            Err(StoreError::Invalid)
        );
    }
    assert_eq!(
        store.inspection_journal(&snapshot, -1, 1).await,
        Err(StoreError::Invalid)
    );
    assert!(
        store
            .inspection_journal(&snapshot, 1, 1)
            .await
            .unwrap()
            .is_empty()
    );
    store
        .acquire(&run.run_id, "worker".into(), 7, 100)
        .await
        .unwrap();
    assert_eq!(
        list(Some(0), Some(0), 0).await.unwrap().runs,
        [snapshot.header().clone()]
    );
}

#[tokio::test]
async fn byte_bounded_header_and_change_pages_resume_at_the_first_unreturned_run() {
    let names: Vec<_> = (0..10).map(|n| n.to_string().repeat(511)).collect();
    let input: Vec<_> = names.iter().map(String::as_str).collect();
    let store = with_limits(
        &input,
        Limits {
            max_document_bytes: 4096,
            ..Default::default()
        },
    )
    .await;
    let pin = store.inspection_position().await.unwrap();
    let mut runs = vec![];
    let mut changes = vec![];
    let mut cursor = 0;
    for _ in 0..=names.len() {
        let page = store
            .inspection_runs(Some(&pin), Default::default(), cursor, 10)
            .await
            .unwrap();
        assert!(page.runs.len() < 10);
        runs.extend(page.runs.into_iter().map(|h| h.run_id));
        let Some(next) = page.next else {
            break;
        };
        assert!(next > cursor);
        cursor = next;
    }
    cursor = 0;
    for _ in 0..=names.len() {
        let page = store
            .inspection_changes(cursor, Some(&pin), 10)
            .await
            .unwrap();
        assert!(page.len() < 10);
        let Some(item) = page.last() else {
            break;
        };
        assert!(item.cursor > cursor);
        cursor = item.cursor;
        changes.extend(page.into_iter().map(|c| c.run_id));
    }
    assert_eq!(
        runs,
        names
            .iter()
            .map(|name| seed(name).run_id)
            .collect::<Vec<_>>()
    );
    assert_eq!(changes, runs);
}

#[tokio::test]
async fn journal_budget_does_not_advance_beyond_the_last_returned_revision() {
    let store = with_limits(
        &["large"],
        Limits {
            max_document_bytes: 16384,
            ..Default::default()
        },
    )
    .await;
    let run = seed("large").run_id;
    let lease = store.acquire(&run, "worker".into(), 7, 100).await.unwrap();
    for (name, prior) in [("one", None), ("two", Some(1)), ("three", Some(2))] {
        let mut item = write("item", prior, false, 0);
        item.payload = Value::Bytes(vec![name.as_bytes()[0]; 7000]);
        store
            .commit(&lease, transition(name, vec![item], 7))
            .await
            .unwrap();
    }
    let snapshot = store.open_inspection_snapshot(&run, None).await.unwrap();
    let records = store
        .inspection_record_page(&snapshot, RecordFamily::Observation, 0, 10)
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].record.revision, 3);
    let first = store.inspection_journal(&snapshot, 2, 10).await.unwrap();
    assert_eq!(first.len(), 2);
    let last = store
        .inspection_journal(&snapshot, first[1].sequence, 10)
        .await
        .unwrap();
    assert_eq!(last.len(), 1);
    assert_eq!(last[0].sequence, snapshot.header().sequence);
}

#[tokio::test]
async fn historical_records_and_journal_are_isolated_from_later_publications() {
    let store = partition(&["record"]).await;
    let run = seed("record").run_id;
    let lease = store.acquire(&run, "owner".into(), 7, 100).await.unwrap();
    let initial = write("z", None, false, 4);
    let key = initial.key.clone();
    store
        .commit(&lease, transition("first", vec![initial], 7))
        .await
        .unwrap();
    let old = store.open_inspection_snapshot(&run, None).await.unwrap();
    let writes = vec![write("a", None, true, 5), write("z", Some(1), true, 6)];
    store
        .commit(&lease, transition("second", writes, 7))
        .await
        .unwrap();
    let latest = store.open_inspection_snapshot(&run, None).await.unwrap();
    let family = RecordFamily::Observation;
    let first = store
        .inspection_record_page(&latest, family, 0, 1)
        .await
        .unwrap();
    assert_eq!(first[0].record.key, key);
    assert_eq!(first[0].record.payload, Value::Integer(6));
    let cursor = first[0].cursor;
    let tail = store
        .inspection_record_page(&latest, family, cursor, 5)
        .await
        .unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].record.key.id, "a");
    assert_eq!(
        store.inspection_record(&old, &tail[0].record.key).await,
        Err(StoreError::Missing)
    );
    assert!(
        store
            .inspection_record_page(&old, family, cursor, 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .inspection_record_page(&latest, family, i64::MAX, 2)
            .await
            .unwrap()
            .is_empty()
    );
    let storage = &store.partition().unwrap().unwrap().storage;
    let view = storage.open(run, 8).await.unwrap();
    let segment = view.manifest().segment;
    storage.blobs().remove(segment).await.unwrap();
    check_replay(&store, &old, &key).await;
    assert!(store.inspection_journal(&latest, 3, 1).await.is_err());
    assert_eq!(
        store.inspection_record(&latest, &key).await.unwrap(),
        first[0].record
    );
}

async fn check_replay(store: &Store, old: &InspectionSnapshot, key: &RecordKey) {
    let entries = store.inspection_journal(old, 0, 100).await.unwrap();
    assert_eq!(entries.len(), 3);
    let limits = Limits::default();
    let mut state = ReplayState::begin(&entries[0], &limits).unwrap();
    for entry in &entries[1..] {
        state.apply(entry, &limits).unwrap();
    }
    assert_eq!(state.header(), old.header());
    assert_eq!(
        state.record(key).unwrap(),
        &store.inspection_record(old, key).await.unwrap()
    );
}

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
