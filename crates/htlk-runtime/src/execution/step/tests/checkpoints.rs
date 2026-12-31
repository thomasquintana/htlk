use super::*;
use crate::{
    mcp::client::{McpOwner, McpOwnerScope},
    storage::{PortableStore, codec::Checkpoint},
    store::StoreError,
};

tokio::task_local! {
    static STORAGE: PortableStore;
}

async fn waiting(storage: &PortableStore) -> (Arc<Runtime>, HostContext, RunLease, WaitId) {
    STORAGE
        .scope(
            storage.clone(),
            PARTITION.scope(|| STORAGE.with(Clone::clone), waiting_run()),
        )
        .await
}

fn equivalent(saved: &ReplayState, actual: &ReplayState) {
    assert_eq!(actual.header(), saved.header());
    assert_eq!(actual.eligible_at_ms(), saved.eligible_at_ms());
    assert_eq!(actual.start_receipt(), saved.start_receipt());
    assert!(actual.commands().eq(saved.commands()));
    assert!(actual.records().eq(saved.records()));
}

#[tokio::test]
async fn export_pins_the_wait_origin_and_protected_evidence_without_issuing_a_position() {
    let storage = partition();
    let (runtime, actor, lease, wait) = waiting(&storage).await;
    let run = lease.run_id();
    let db = &runtime.store;
    let owner = McpOwner::new(
        actor.clone(),
        McpOwnerScope::Run(run.clone()),
        lease.fence(),
        storage.limits(),
    )
    .unwrap();
    let server = htlk_executable::digest::hash_bytes(b"server");
    db.open_mcp_epoch(&owner, server, 1000).await.unwrap();
    db.save_late_response(run, &server.to_string(), &Value::Null, &Default::default())
        .await
        .unwrap();
    let view = storage.open(run.clone(), 128).await.unwrap();
    let before = storage.authority().watermark().await.unwrap();
    let root = view.export_checkpoint().await.unwrap();
    assert_eq!(view.export_checkpoint().await.unwrap(), root);
    assert_eq!(storage.authority().watermark().await.unwrap(), before);
    let codec = Checkpoint::new(
        &view.manifest().stream,
        storage.blobs(),
        storage.limits(),
        4096,
        65536,
    )
    .unwrap();
    let saved = codec.restore(root).await.unwrap();
    equivalent(&saved.state, view.state());
    assert_eq!(saved.segment, view.manifest().segment);
    let deps = &saved.dependencies;
    let fp = saved.state.header().fingerprint;
    assert_eq!(
        storage.blobs().get(deps.origins[&fp], None).await.unwrap(),
        storage.graph_bytes(fp).await.unwrap()
    );
    for domain in ["mcp", "provenance", "artifact", "late"] {
        assert!(
            deps.objects.keys().any(|(kind, _)| kind == domain),
            "{domain}"
        );
    }
    accept_reply(&runtime, &actor, &lease, wait).await;
    assert_eq!(view.export_checkpoint().await, Err(StoreError::Conflict));
    equivalent(&saved.state, &codec.restore(root).await.unwrap().state);
}
