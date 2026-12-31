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
    blobs.remove(digest(&page[6]).unwrap()).await.unwrap();
    assert!(codec.restore(root).await.is_err());
}
