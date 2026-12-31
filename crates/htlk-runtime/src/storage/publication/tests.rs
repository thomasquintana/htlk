use super::*;
use crate::{
    clock::CoordinatorClock,
    storage::codec::{reference, text},
    store::{JournalEntry, JournalEvent, RecordFamily, RecordKey},
};
use htlk_executable::cbor::{
    Map,
    Value::{Array, Bool, Integer, Null},
};
use std::sync::Arc;
mod collection;

pub(in crate::storage) struct Fixed;

impl CoordinatorClock for Fixed {
    fn now_ms(&self) -> std::result::Result<i64, crate::failure::RuntimeFailure> {
        Ok(20)
    }
}

fn run() -> RunId {
    RunId::new("run".into(), &Limits::default()).unwrap()
}

#[tokio::test]
async fn registration_retains_detached_sources_across_replay_and_rejected_replacement() {
    let limits = Limits::default();
    let store = PortableStore::ephemeral("sources", Arc::new(Fixed), limits.clone()).unwrap();
    let graph = b"original".to_vec();
    let fp = hash_bytes(&graph);
    let sources = [text("one"), text("two")];
    let [a, b] = sources
        .each_ref()
        .map(|s| htlk_executable::cbor::encode(s, &limits).unwrap());
    store
        .register(fp, Some(graph.clone()), a.clone())
        .await
        .unwrap();
    store.register(fp, None, b.clone()).await.unwrap();
    let accepted = store.authority.watermark().await.unwrap();
    store.register(fp, None, a.clone()).await.unwrap();
    assert!(store.register(fp, Some(vec![0]), b.clone()).await.is_err());
    assert_eq!(store.authority.watermark().await.unwrap(), accepted);
    assert_eq!(store.graph_bytes(fp).await.unwrap(), graph);
    let mut expected = [
        (hash_bytes(&a), sources[0].clone()),
        (hash_bytes(&b), sources[1].clone()),
    ];
    expected.sort_by_key(|(id, _)| *id);
    let first = store.provenance(fp, None, 1).await.unwrap();
    assert_eq!(first, expected[..1]);
    let second = store.provenance(fp, Some(first[0].0), 1).await.unwrap();
    assert_eq!(second, expected[1..]);
    assert!(
        store
            .provenance(fp, Some(second[0].0), 1)
            .await
            .unwrap()
            .is_empty()
    );
}

fn entry(sequence: i64, event: JournalEvent, payload: Value) -> JournalEntry {
    JournalEntry {
        sequence,
        run_id: run(),
        event,
        record_version: "0.1",
        actor: "owner".into(),
        timestamp_ms: 10,
        causation: "ownership".into(),
        command_id: (event == JournalEvent::RecordsCommitted).then(|| sequence.to_string()),
        payload,
    }
}

fn batch(entry: JournalEntry) -> Batch {
    Batch {
        id: entry.sequence.to_string(),
        entries: vec![entry],
    }
}

fn decision(sequence: i64, previous: Value, final_record: bool) -> JournalEntry {
    let write = Array(vec![
        text("usage"),
        text("count"),
        previous,
        Bool(final_record),
        Integer(sequence),
    ]);
    let body = Array(vec![Array(vec![write]), Null, Null, Null]);
    entry(
        sequence,
        JournalEvent::RecordsCommitted,
        Array(vec![text("owner"), Integer(1), body]),
    )
}

pub(in crate::storage) async fn start(store: &PortableStore) -> RunView {
    let creation = batch(entry(
        1,
        JournalEvent::RunCreated,
        Array(vec![
            reference(Some(hash_bytes(b"graph"))),
            reference(Some(hash_bytes(b"scope"))),
        ]),
    ));
    let (view, r) = store
        .create(run(), creation.clone(), PublicationWindow::default())
        .await
        .unwrap();
    assert_eq!(
        store
            .create(run(), creation, PublicationWindow::default())
            .await
            .unwrap()
            .1,
        r
    );
    let acquire = batch(entry(
        2,
        JournalEvent::OwnershipAcquired,
        Array(vec![text("owner"), Integer(1), Integer(100)]),
    ));
    view.append(acquire, PublicationWindow::default())
        .await
        .unwrap()
        .0
}

#[tokio::test]
async fn collection_generation_retires_stale_preparations_without_committing_partial_history() {
    let store = PortableStore::ephemeral("stage", Arc::new(Fixed), Limits::default()).unwrap();
    let view = start(&store).await;
    let stage = store.stage().await.unwrap();
    let data = batch(decision(3, Null, true));
    let mut change = stage
        .prepare(
            view.manifest.stream.clone(),
            Some((view.head, view.manifest.clone(), view.state.clone())),
            data.clone(),
            Default::default(),
        )
        .await
        .unwrap();
    let object = change.seal(&stage, None, false).await.unwrap();
    let request = change.proposal.request;
    let serial = store.authority.watermark().await.unwrap().0;
    let reserve = |at| Publication {
        request: Request {
            id: hash_bytes(b"retire"),
            digest: staging::idle(),
        },
        observed_ms: 0,
        deadline_ms: None,
        processing: None,
        changes: BTreeMap::from([(
            staging::gate(),
            Change {
                expected: None,
                object: staging::idle(),
                ownership: Ownership::Collect(at),
            },
        )]),
    };
    assert_eq!(
        store.authority.publish(reserve(serial - 1)).await,
        Err(StoreError::Conflict)
    );
    let retired = store.authority.publish(reserve(serial)).await.unwrap();
    assert_eq!(retired.position, 2);
    assert!(matches!(
        change.accept(&stage, object).await,
        Err(StoreError::Conflict)
    ));
    assert_eq!(store.authority.reconcile(request).await.unwrap(), None);
    assert_eq!(store.current(&run()).await.unwrap(), view.head);
    let (fresh, receipt) = view.append(data, Default::default()).await.unwrap();
    assert_eq!(receipt.position, 3);
    check_inventory(&store, &fresh, receipt).await;
}

async fn check_inventory(store: &PortableStore, fresh: &RunView, receipt: Receipt) {
    let notification = store
        .authority
        .notification(receipt.serial)
        .await
        .unwrap()
        .unwrap();
    let inventory = notification.heads[&staging::inventory(receipt.request)].object;
    let bytes = store.blobs.get(inventory, None).await.unwrap();
    let Array(row) = htlk_executable::cbor::decode(&bytes, &store.limits).unwrap() else {
        panic!()
    };
    let Array(ref ids) = row[5] else {
        panic!()
    };
    for id in [
        fresh.head.object,
        fresh.manifest.segment,
        fresh.manifest.index,
    ] {
        assert!(ids.contains(&reference(Some(id))));
    }
}

#[tokio::test]
async fn a_full_then_single_orphan_page_leaves_no_reservation_objects() {
    let store = PortableStore::ephemeral("pages", Arc::new(Fixed), Limits::default()).unwrap();
    for i in 0..1001_u32 {
        store.blobs.put(i.to_be_bytes().to_vec()).await.unwrap();
    }
    let page = store.collect(None, 1000).await.unwrap();
    assert_eq!((page.scanned, page.removed), (1000, 1000));
    assert!(page.next.is_some());
    let end = store.collect(page.next, 1000).await.unwrap();
    assert_eq!((end.scanned, end.removed, end.next), (1, 1, None));
    assert_eq!(store.collect(None, 1).await.unwrap().scanned, 0);
    assert_eq!(store.authority.watermark().await.unwrap(), (4, 0));
}

#[tokio::test]
async fn damaged_inventory_stops_collection_and_committed_nonrun_bytes_survive() {
    let store = PortableStore::ephemeral("mark", Arc::new(Fixed), Limits::default()).unwrap();
    let view = start(&store).await;
    let graph = b"registered";
    let response = b"protected response";
    let labels = b"labels";
    let witness = b"provenance";
    store
        .register(hash_bytes(graph), Some(graph.to_vec()), witness.to_vec())
        .await
        .unwrap();
    store
        .late_response(&run(), "attempt", response.to_vec(), labels.to_vec())
        .await
        .unwrap();
    let orphan = store.blobs.put(b"abandoned".to_vec()).await.unwrap();
    let event = store.authority.notification(2).await.unwrap().unwrap();
    let root = event.heads[&staging::inventory(event.receipt.request)].object;
    let bytes = store.blobs.get(root, None).await.unwrap();
    store.blobs.remove(root).await.unwrap();
    assert_eq!(store.collect(None, 128).await, Err(StoreError::Missing));
    assert_eq!(store.pending_collection().await.unwrap(), None);
    assert!(store.blobs.length(orphan).await.is_ok());
    store.blobs.put(bytes).await.unwrap();
    assert_eq!(store.collect(None, 128).await.unwrap().removed, 1);
    for data in [&graph[..], response, labels, witness] {
        assert_eq!(store.blobs.get(hash_bytes(data), None).await.unwrap(), data);
    }
    assert_eq!(store.open(run(), 2).await.unwrap().head, view.head);
}

#[tokio::test]
async fn one_position_for_two_revisions_and_no_partial_visibility_on_rejection() {
    let store = PortableStore::ephemeral("ns", Arc::new(Fixed), Limits::default()).unwrap();
    let view = start(&store).await;
    let stale = store.open(run(), 2).await.unwrap();
    let mut bad = batch(decision(3, Null, false));
    bad.entries.push(decision(4, Integer(2), true));
    assert!(
        view.append(bad, PublicationWindow::default())
            .await
            .is_err()
    );
    let view = store.open(run(), 2).await.unwrap();
    assert_eq!(view.state().records().count(), 0);
    let mut good = batch(decision(3, Null, false));
    good.entries.push(decision(4, Integer(1), true));
    let (committed, receipt) = view
        .append(good, PublicationWindow::default())
        .await
        .unwrap();
    assert_eq!((receipt.position, committed.manifest.through), (3, 4));
    let mut raced = batch(decision(3, Null, true));
    raced.id = "raced".into();
    assert!(matches!(
        stale.append(raced, PublicationWindow::default()).await,
        Err(StoreError::Conflict)
    ));
    assert!(
        committed
            .append(
                batch(decision(5, Integer(2), true)),
                PublicationWindow::default()
            )
            .await
            .is_err()
    );
    let recovered = store.open(run(), 3).await.unwrap();
    let key = RecordKey {
        family: RecordFamily::Usage,
        id: "count".into(),
    };
    let saved = recovered.state().record(&key).unwrap();
    assert_eq!((saved.revision, &saved.payload), (2, &Integer(4)));
    assert!(saved.final_record);
    let head = recovered.manifest();
    let index = Index::new(&head.stream, store.blobs(), &store.limits, 64, 32).unwrap();
    for revision in 1..=2 {
        assert_eq!(
            index
                .get(head.index, IndexKey::Record(&key, revision))
                .await
                .unwrap(),
            Some(head.segment)
        );
    }
}

#[tokio::test]
async fn acceptance_uses_current_time_not_preparation_time_and_rejects_missing_producers() {
    let store = PortableStore::ephemeral("ns", Arc::new(Fixed), Limits::default()).unwrap();
    let view = start(&store).await;
    let wait = Value::Map(
        Map::try_from_entries(vec![
            ("state".into(), text("accepted")),
            ("expires_at".into(), Integer(20)),
        ])
        .unwrap(),
    );
    let commit = |family, payload| {
        let write = Array(vec![
            text(family),
            text("proposed"),
            Null,
            Bool(true),
            payload,
        ]);
        let body = Array(vec![Array(vec![write]), Null, Null, Null]);
        batch(entry(
            3,
            JournalEvent::RecordsCommitted,
            Array(vec![text("owner"), Integer(1), body]),
        ))
    };
    assert!(matches!(
        view.append(commit("wait", wait), PublicationWindow::default())
            .await,
        Err(StoreError::Fenced)
    ));
    let view = store.open(run(), 2).await.unwrap();
    assert!(
        view.append(commit("artifact", Null), PublicationWindow::default())
            .await
            .is_err()
    );
    let object = |entries: Vec<(&str, Value)>| {
        Value::Map(
            Map::try_from_entries(entries.into_iter().map(|(k, v)| (k.to_string(), v))).unwrap(),
        )
    };
    let absent_id = text(&hash_bytes(b"not published").to_string());
    let output = object(vec![("state", text("value")), ("artifact_id", absent_id)]);
    let ports = object(vec![("x", output)]);
    for (family, payload) in [
        (
            "invocation",
            object(vec![
                ("status", text("succeeded")),
                ("outputs", ports.clone()),
            ]),
        ),
        ("scope", object(vec![("carried", ports)])),
    ] {
        let view = store.open(run(), 2).await.unwrap();
        assert!(matches!(
            view.append(commit(family, payload), PublicationWindow::default())
                .await,
            Err(StoreError::Missing)
        ));
    }
    assert_eq!(store.open(run(), 2).await.unwrap().manifest.through, 2);
}

#[cfg(unix)]
#[tokio::test]
async fn durable_binding_requires_matching_durable_peers_and_reopens_parked_runs() {
    use crate::storage::{FileBlobs, MemoryBlobs};
    let root = std::env::temp_dir().join(format!("htlk-bind-{}", std::process::id()));
    let directory = root.join("objects");
    std::fs::create_dir_all(&directory).unwrap();
    let authority = ExecutionAuthority::create_local(root.join("authority"), "ns", Arc::new(Fixed))
        .await
        .unwrap();
    let files = Arc::new(FileBlobs::open(&directory).await.unwrap());
    let blobs = |ns| Blobs::new(ns, files.clone(), 65536).unwrap();
    let memory = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 65536).unwrap();
    let ephemeral = ExecutionAuthority::ephemeral("ns", Arc::new(Fixed)).unwrap();
    for (control, data) in [
        (authority.clone(), memory),
        (authority.clone(), blobs("other")),
        (ephemeral, blobs("ns")),
    ] {
        assert!(matches!(
            PortableStore::new(control, data, Limits::default()),
            Err(StoreError::Invalid)
        ));
    }
    let store = PortableStore::new(authority, blobs("ns"), Limits::default()).unwrap();
    let mut view = start(&store).await;
    for (n, event, until) in [
        (3, JournalEvent::OwnershipRenewed, 110),
        (4, JournalEvent::OwnershipParked, 80),
    ] {
        let mut change = entry(
            n,
            event,
            Array(vec![text("owner"), Integer(1), Integer(until)]),
        );
        change.timestamp_ms = 20;
        view = view
            .append(batch(change), Default::default())
            .await
            .unwrap()
            .0;
    }
    drop(view);
    drop(store);
    let control = ExecutionAuthority::open_local(root.join("authority"), "ns", Arc::new(Fixed))
        .await
        .unwrap();
    let store = PortableStore::new(control, blobs("ns"), Limits::default()).unwrap();
    let view = store.open(run(), 4).await.unwrap();
    assert_eq!(view.state().eligible_at_ms(), 80);
    let head = view.head;
    for invalid in [
        Head {
            owner: Some(hash_bytes(b"owner")),
            ..head
        },
        Head { fence: 0, ..head },
        Head { eligible_ms: 0, ..head },
    ] {
        assert!(validation::verify_owner(invalid, view.state()).is_err());
    }
    drop(view);
    drop(store);
    std::fs::remove_dir_all(root).unwrap();
}
