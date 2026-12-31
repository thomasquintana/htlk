use super::*;
use crate::{
    identity::RunId,
    storage::MemoryBlobs,
    store::{JournalEntry, JournalEvent},
};
use htlk_executable::digest::hash_bytes;
use std::sync::Arc;

#[tokio::test]
async fn restore_checks_every_page_and_never_loads_artifacts() {
    let limits = Limits::default();
    let stream = Stream {
        namespace: "ns".into(),
        run: RunId::new("r".into(), &limits).unwrap(),
    };
    let blobs = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 1024).unwrap();
    let graph = hash_bytes(b"graph");
    let segment = hash_bytes(b"journal");
    let entry = JournalEntry {
        run_id: stream.run.clone(),
        sequence: 1,
        event: JournalEvent::RunCreated,
        actor: "test".into(),
        timestamp_ms: 1,
        causation: "test".into(),
        command_id: None,
        record_version: "0.1",
        payload: Array(vec![
            reference(Some(graph)),
            reference(Some(hash_bytes(b"scope"))),
        ]),
    };
    let state = ReplayState::begin(&entry, &limits).unwrap();
    let mut deps = Dependencies::default();
    let codec = Checkpoint::new(&stream, &blobs, &limits, 1, 4).unwrap();
    assert!(codec.write(&state, segment, &deps).await.is_err());
    deps.origins.insert(graph, hash_bytes(b"envelope"));
    deps.objects
        .insert(("artifact".into(), "a".into()), hash_bytes(b"not loaded"));
    let root = codec.write(&state, segment, &deps).await.unwrap();
    let restored = codec.restore(root).await.unwrap();
    assert_eq!(state.header(), restored.state.header());
    assert_eq!(restored.dependencies, deps);
    assert_eq!(restored.segment, segment);
    let short = Checkpoint::new(&stream, &blobs, &limits, 1, 1).unwrap();
    assert!(short.restore(root).await.is_err());
    assert!(short.write(&state, segment, &deps).await.is_err());
    let Array(values) = codec.load(root).await.unwrap() else {
        unreachable!()
    };
    let head = digest(&values[7]).unwrap();
    let Array(page) = codec.load(head).await.unwrap() else {
        unreachable!()
    };
    for slot in [4, 5] {
        let mut altered = page.clone();
        altered[slot] = Integer(3);
        let mut redirect = values.clone();
        redirect[7] = reference(Some(codec.put(altered).await.unwrap()));
        let changed = codec.put(redirect).await.unwrap();
        assert!(codec.restore(changed).await.is_err());
    }
    blobs.remove(digest(&page[6]).unwrap()).await.unwrap();
    assert!(codec.restore(root).await.is_err());
}

fn snapshot(sequence: i64) -> Snapshot {
    let run_id = RunId::new("run".into(), &Limits::default()).unwrap();
    let header = RunHeader {
        root_scope: crate::identity::ScopeInstanceId::root(&run_id, &Limits::default()).unwrap(),
        run_id,
        sequence,
        fingerprint: hash_bytes(b"graph"),
        status: crate::records::RunStatus::Running,
        owner: Some("worker".into()),
        fence: 1,
        expires_at_ms: Some(20),
        last_time_ms: 10,
    };
    Snapshot {
        state: ReplayState::from_header(header, 20),
        segment: hash_bytes(b"segment"),
        dependencies: Dependencies::default(),
    }
}

#[test]
fn restored_lease_requires_both_owner_and_expiry_and_exact_eligibility() {
    let state = snapshot(3).state;
    let stream = Stream {
        namespace: "ns".into(),
        run: state.header().run_id.clone(),
    };
    let Array(items) = encode_header(&state) else {
        panic!()
    };
    for (slot, bad) in [(3, Null), (4, Integer(0)), (5, Null), (7, Integer(19))] {
        let mut altered = items.clone();
        altered[slot] = bad;
        assert!(decode_header(&stream, 3, &Array(altered)).is_err());
    }
}

#[test]
fn restored_pages_reject_duplicates_misclassified_dependencies_and_out_of_range_receipts() {
    let graph = reference(Some(hash_bytes(b"graph")));
    let envelope = reference(Some(hash_bytes(b"envelope")));
    let origin = Array(vec![text("origin"), graph.clone(), envelope.clone()]);
    let object = |tag, kind| Array(vec![text(tag), text(kind), text("key"), envelope.clone()]);
    let command = |n| Array(vec![text("command"), text("id"), graph.clone(), Integer(n)]);
    let start = Array(vec![
        text("start"),
        text("host"),
        text("start_run"),
        graph.clone(),
        text("key"),
        graph.clone(),
        Integer(5),
    ]);
    let restore = |n, items, maximum| {
        let limits = Limits {
            max_document_bytes: maximum,
            ..Default::default()
        };
        items::Order::default().restore(&mut snapshot(n), &Array(items), 4, &limits)
    };
    let dep = object("dependency", "late");
    restore(
        3,
        vec![command(2), start.clone(), origin.clone(), dep.clone()],
        512,
    )
    .unwrap();
    for invalid in [
        vec![origin.clone(), origin.clone()],
        vec![Array(vec![
            text("dependency"),
            graph.clone(),
            envelope.clone(),
        ])],
        vec![object("origin", "late")],
        vec![object("dependency", "unknown")],
        vec![command(1)],
        vec![command(4)],
    ] {
        assert!(restore(3, invalid, 512).is_err());
    }
    assert!(restore(1, vec![start], 512).is_err());
    assert!(restore(3, vec![origin, dep], 127).is_err());
    restore(3, vec![command(2)], 98).unwrap();
    assert!(restore(3, vec![command(2)], 97).is_err());
}

#[tokio::test]
async fn aggregate_encoded_bytes_split_a_checkpoint_before_the_item_limit() {
    let mut snapshot = snapshot(3);
    let stream = Stream {
        namespace: "ns".into(),
        run: snapshot.state.header().run_id.clone(),
    };
    let limits = Limits::default();
    let blobs = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 512).unwrap();
    let codec = Checkpoint::new(&stream, &blobs, &limits, 16, 4).unwrap();
    let deps = &mut snapshot.dependencies;
    deps.origins
        .insert(snapshot.state.header().fingerprint, hash_bytes(b"graph"));
    for name in ["a", "b", "c"] {
        deps.objects.insert(
            ("mcp".into(), name.repeat(100)),
            hash_bytes(name.as_bytes()),
        );
    }
    let root = codec
        .write(&snapshot.state, snapshot.segment, deps)
        .await
        .unwrap();
    let Array(fields) = codec.load(root).await.unwrap() else {
        panic!()
    };
    assert_eq!(fields[8], Integer(3));
    assert_eq!(codec.restore(root).await.unwrap().dependencies, *deps);
}
