use super::*;
use htlk_executable::digest::Digest;
#[cfg(unix)]
mod restart;
use crate::{
    mcp::client::{McpOwner, McpOwnerScope},
    storage::{
        CheckpointPolicy, PortableStore, RunView,
        codec::{Batch, Checkpoint, Index, IndexKey},
    },
    store::{JournalEntry, JournalEvent, StoreError},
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

async fn check_boundary(storage: &PortableStore, view: &RunView) {
    let m = view.manifest();
    let index = Index::new(&m.stream, storage.blobs(), storage.limits(), 64, 32).unwrap();
    let root = index
        .get(m.index, IndexKey::Checkpoint(m.through))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(m.checkpoint, Some(root));
    let mut full = m.clone();
    full.checkpoint = None;
    let codec = Checkpoint::new(&m.stream, storage.blobs(), storage.limits(), 4096, 65536).unwrap();
    equivalent(view.state(), &codec.replay(&full, 128).await.unwrap());
    equivalent(
        view.state(),
        storage.open(m.stream.run.clone(), 1).await.unwrap().state(),
    );
}

fn renewal(view: &RunView, lease: &RunLease) -> Batch {
    let actor = lease.owner().to_owned();
    let payload = Value::Array(vec![
        Value::Text(actor.clone()),
        Value::Integer(lease.fence()),
        Value::Integer(12000),
    ]);
    Batch {
        id: "test-barrier".into(),
        entries: vec![JournalEntry {
            run_id: lease.run_id().clone(),
            sequence: view.manifest().through + 1,
            event: JournalEvent::OwnershipRenewed,
            record_version: "0.1",
            actor,
            timestamp_ms: 1000,
            causation: "ownership".into(),
            command_id: None,
            payload,
        }],
    }
}

#[tokio::test]
async fn forced_checkpoint_shares_one_position_and_cannot_change_on_duplicate_publication() {
    let storage = partition().with_checkpoint_policy(CheckpointPolicy {
        interval: None,
        on_park: false,
        on_terminal: false,
    });
    let (rt, _, lease, _) = waiting(&storage).await;
    let run = lease.run_id();
    let view = storage.open(run.clone(), 128).await.unwrap();
    assert!(view.manifest().checkpoint.is_none());
    assert_eq!(rt.store.checkpoint_payload_bytes().await.unwrap(), (0, 0));
    let batch = renewal(&view, &lease);
    let before = storage.authority().watermark().await.unwrap();
    let commit = || {
        view.clone()
            .append_checkpoint(batch.clone(), Default::default())
    };
    let (accepted, receipt) = commit().await.unwrap();
    assert_eq!(receipt.position, before.1 + 1);
    assert_eq!(receipt.serial, before.0 + 1);
    assert_eq!(commit().await.unwrap().1, receipt);
    assert!(matches!(
        view.append(batch, Default::default()).await,
        Err(StoreError::IdempotencyConflict)
    ));
    check_boundary(&storage, &accepted).await;
    let blobs = storage.blobs();
    let root = blobs
        .get(accepted.manifest().checkpoint.unwrap(), None)
        .await
        .unwrap();
    let Value::Array(parts) = cbor::decode(&root, storage.limits()).unwrap() else {
        panic!()
    };
    assert_eq!(parts[8], Value::Integer(1));
    let chunk = crate::storage::codec::digest(&parts[7]).unwrap();
    let bytes = (root.len() + blobs.get(chunk, None).await.unwrap().len()) as u64;
    assert_eq!(
        rt.store.checkpoint_payload_bytes().await.unwrap(),
        (bytes, 2 * bytes)
    );
    rt.store.renew(&lease, 1000, 13000).await.unwrap();
    assert_eq!(
        rt.store.checkpoint_payload_bytes().await.unwrap(),
        (bytes, 3 * bytes)
    );
    assert!(storage.open(run.clone(), 1).await.is_err());
    let newer = storage.open(run.clone(), 2).await.unwrap();
    assert_eq!(newer.state().header().expires_at_ms, Some(13000));
    assert_eq!(newer.manifest().checkpoint, accepted.manifest().checkpoint);
}

async fn exclude_wakes(db: &SqliteStore, run: &crate::identity::RunId) -> Option<Digest> {
    use crate::store::Acquisition;
    assert!(
        db.due_runs(1000, 1, None, vec![])
            .await
            .unwrap()
            .runs
            .is_empty()
    );
    for mode in [
        Acquisition::Authority,
        Acquisition::Due,
        Acquisition::Parked,
    ] {
        assert_eq!(
            db.acquire_inner(run, "wake".into(), 1000, 2000, mode).await,
            Err(StoreError::Fenced)
        );
    }
    db.suspended_manifest(run).await.unwrap()
}

#[tokio::test]
async fn suspended_runs_exclude_ordinary_wakes_and_transfer_exactly_one_fence() {
    let storage = partition().with_checkpoint_policy(CheckpointPolicy {
        on_park: false,
        ..Default::default()
    });
    let (rt, actor, lease, wait) = waiting(&storage).await;
    let run = lease.run_id();
    let db = &rt.store;
    let before = storage.open(run.clone(), 128).await.unwrap();
    let sequence = before.manifest().through;
    assert_eq!(
        db.suspend_run(&lease, sequence - 1, 1000).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(db.suspended_manifest(run).await.unwrap(), None);
    let token = db.suspend_run(&lease, sequence, 1000).await.unwrap();
    let target =
        SqliteStore::portable(storage.clone(), Default::default(), Default::default()).unwrap();
    assert_eq!(target.suspended_manifest(run).await.unwrap(), Some(token));
    let parked = storage.open(run.clone(), 1).await.unwrap();
    assert_eq!(parked.manifest().through, sequence + 1);
    check_boundary(&storage, &parked).await;
    assert_eq!(exclude_wakes(&target, run).await, Some(token));
    let resume = |token, owner: &str| target.resume_run(run, token, owner.into(), 1000, 2000);
    assert_eq!(
        resume(parked.manifest().checkpoint.unwrap(), "copy").await,
        Err(StoreError::Fenced)
    );
    let (a, b) = tokio::join!(
        resume(token, "a"),
        db.resume_run(run, token, "b".into(), 1000, 2000)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    let new = a.or(b).unwrap();
    assert_eq!(new.fence(), lease.fence() + 1);
    assert_eq!(resume(token, "again").await, Err(StoreError::Fenced));
    assert_eq!(db.suspended_manifest(run).await.unwrap(), None);
    assert_eq!(db.renew(&lease, 1000, 11000).await, Err(StoreError::Fenced));
    let after = storage.open(run.clone(), 2).await.unwrap();
    assert!(before.state().records().eq(after.state().records()));
    assert!(before.state().commands().eq(after.state().commands()));
    assert_eq!(
        before.state().start_receipt(),
        after.state().start_receipt()
    );
    recovery::validate(&rt, &new).await.unwrap();
    accept_reply(&rt, &actor, &new, wait).await;
    assert_completed_reply(rt, actor, new, wait).await;
}

#[tokio::test]
async fn collection_reclaims_only_superseded_recovery_pages_and_keeps_full_history() {
    let storage = partition().with_checkpoint_policy(CheckpointPolicy {
        interval: std::num::NonZeroU16::new(1),
        ..Default::default()
    });
    let (rt, actor, lease, wait) = waiting(&storage).await;
    let run = lease.run_id();
    let old = storage.open(run.clone(), 1).await.unwrap();
    let root = old.manifest().checkpoint.unwrap();
    let bytes = storage.blobs().get(root, None).await.unwrap();
    let Value::Array(row) = cbor::decode(&bytes, storage.limits()).unwrap() else {
        panic!()
    };
    let chunk = crate::storage::codec::digest(&row[7]).unwrap();
    rt.store.renew(&lease, 1000, 13000).await.unwrap();
    let current = storage.open(run.clone(), 1).await.unwrap();
    assert_ne!(current.manifest().checkpoint, Some(root));
    let retained = rt.store.checkpoint_payload_bytes().await.unwrap();
    assert!(retained.0 > 0);
    assert_eq!(retained.1, 2 * retained.0);
    let mut after = None;
    loop {
        let page = storage.collect(after, 128).await.unwrap();
        after = page.next;
        if after.is_none() {
            break;
        }
    }
    for id in [root, chunk] {
        assert_eq!(
            storage.blobs().length(id).await,
            Err(crate::storage::BlobError::Missing)
        );
    }
    check_boundary(&storage, &current).await;
    assert_eq!(rt.store.checkpoint_payload_bytes().await.unwrap(), retained);
    accept_reply(&rt, &actor, &lease, wait).await;
    assert_completed_reply(rt, actor, lease, wait).await;
}

#[tokio::test]
async fn disabling_automatic_barriers_keeps_even_a_parked_run_journal_only() {
    let storage = partition().with_checkpoint_policy(CheckpointPolicy {
        interval: None,
        on_park: false,
        on_terminal: false,
    });
    let (rt, _, lease, _) = waiting(&storage).await;
    let run = lease.run_id();
    let active = storage.open(run.clone(), 128).await.unwrap();
    assert!(active.manifest().checkpoint.is_none());
    rt.store
        .park_run(&lease, 1000, active.manifest().through, 1500, false)
        .await
        .unwrap()
        .unwrap();
    let parked = storage.open(run.clone(), 128).await.unwrap();
    assert!(parked.manifest().checkpoint.is_none());
    assert_eq!(parked.state().eligible_at_ms(), 1500);
    assert!(parked.state().header().owner.is_none());
}

#[tokio::test]
async fn automatic_barriers_bound_replay_on_interval_park_and_completion() {
    let storage = partition().with_checkpoint_policy(CheckpointPolicy {
        interval: std::num::NonZeroU16::new(3),
        ..Default::default()
    });
    let (rt, actor, lease, wait) = waiting(&storage).await;
    let run = lease.run_id().clone();
    let db = &rt.store;
    let mut view = storage.open(run.clone(), 3).await.unwrap();
    for _ in 0..(3 - view.manifest().generation % 3) % 3 {
        db.renew(&lease, 1000, 12000).await.unwrap();
        view = storage.open(run.clone(), 3).await.unwrap();
    }
    check_boundary(&storage, &view).await;
    db.park_run(&lease, 1000, view.manifest().through, 1500, false)
        .await
        .unwrap()
        .unwrap();
    let parked = storage.open(run.clone(), 1).await.unwrap();
    check_boundary(&storage, &parked).await;
    assert_eq!(parked.state().eligible_at_ms(), 1500);
    assert!(parked.state().header().owner.is_none());
    let fresh = db.acquire(&run, "new".into(), 1000, 20000).await.unwrap();
    recovery::validate(&rt, &fresh).await.unwrap();
    accept_reply(&rt, &actor, &fresh, wait).await;
    assert_completed_reply(rt, actor, fresh, wait).await;
    let done = storage.open(run, 1).await.unwrap();
    check_boundary(&storage, &done).await;
    assert!(done.manifest().status.is_terminal());
}

#[tokio::test]
async fn missing_historical_evidence_blocks_a_new_owner_even_with_newer_projection_available() {
    let storage = partition();
    let (rt, actor, lease, _) = waiting(&storage).await;
    let run = lease.run_id();
    let owner = McpOwner::new(
        actor,
        McpOwnerScope::Run(run.clone()),
        lease.fence(),
        storage.limits(),
    )
    .unwrap();
    let epoch = |bytes: &[u8]| {
        rt.store
            .open_mcp_epoch(&owner, htlk_executable::digest::hash_bytes(bytes), 1000)
    };
    epoch(b"one").await.unwrap();
    let before = storage.open(run.clone(), 128).await.unwrap();
    let batch = renewal(&before, &lease);
    let (snapshot, _) = before
        .append_checkpoint(batch, Default::default())
        .await
        .unwrap();
    epoch(b"two").await.unwrap();
    let m = snapshot.manifest();
    let codec = Checkpoint::new(&m.stream, storage.blobs(), storage.limits(), 4096, 65536).unwrap();
    let deps = codec
        .restore(m.checkpoint.unwrap())
        .await
        .unwrap()
        .dependencies;
    let historical = deps.objects[&("mcp".into(), owner.key().to_string())];
    let manual = storage.clone().with_checkpoint_policy(CheckpointPolicy {
        on_park: false,
        ..Default::default()
    });
    let open =
        || SqliteStore::portable(manual.clone(), Default::default(), Default::default()).unwrap();
    open()
        .park_run(&lease, 1000, m.through, 1500, false)
        .await
        .unwrap()
        .unwrap();
    let watermark = storage.authority().watermark().await.unwrap();
    let blobs = storage.blobs();
    let bytes = blobs.get(historical, None).await.unwrap();
    blobs.remove(historical).await.unwrap();
    assert!(matches!(
        open().acquire(run, "next".into(), 1000, 20000).await,
        Err(StoreError::Missing)
    ));
    assert_eq!(storage.authority().watermark().await.unwrap(), watermark);
    blobs.put(bytes).await.unwrap();
    let fresh = open()
        .acquire(run, "next".into(), 1000, 20000)
        .await
        .unwrap();
    assert_eq!(fresh.fence(), lease.fence() + 1);
    assert_eq!(
        rt.store.renew(&lease, 1000, 22000).await,
        Err(StoreError::Fenced)
    );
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
