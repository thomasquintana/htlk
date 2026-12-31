//! Reopen both durable components with no shared provider or authority handles.
use super::*;
use htlk_runtime::storage::{Blobs, FileBlobs, PortableStore, authority::ExecutionAuthority};

struct Directory(PathBuf);

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Directory {
    fn new() -> Self {
        let root = Database::new().0.with_extension("portable");
        std::fs::create_dir(&root).unwrap();
        let directory = Self(root);
        std::fs::create_dir(directory.0.join("objects")).unwrap();
        directory
    }

    async fn open(&self, create: bool) -> SqliteStore {
        let clock = Arc::new(Clock(AtomicI64::new(20)));
        let path = self.0.join("control");
        let authority = if create {
            ExecutionAuthority::create_local(path, "effects", clock).await
        } else {
            ExecutionAuthority::open_local(path, "effects", clock).await
        }
        .unwrap();
        let provider = FileBlobs::open(self.0.join("objects")).await.unwrap();
        let limits = representation();
        let blobs = Blobs::new("effects", Arc::new(provider), limits.max_document_bytes).unwrap();
        let storage = PortableStore::new(authority, blobs, limits).unwrap();
        SqliteStore::portable(storage, store_config()).unwrap()
    }
}

#[actix::test]
async fn restart_preserves_dispatch_exclusion_and_replays_only_the_saved_result() {
    let directory = Directory::new();
    let db = directory.open(true).await;
    let owner = db
        .acquire_mcp_owner(&host("alice"), "restart", 20, 1000)
        .await
        .unwrap();
    let server = hash_bytes(b"server");
    let session = db.open_mcp_epoch(&owner, server, 20).await.unwrap().id;
    let source = McpReceiverSession { session, server };
    let a = McpRemoteTaskAddress {
        session,
        server,
        key: hash_bytes(b"remote"),
    };
    let inbound = request("1", "sampling/createMessage", Some("{}"));
    let ingress = || McpInteractionIngress {
        session,
        request: inbound.as_bytes().to_vec(),
        labels: Default::default(),
        deadline_ms: 900,
        now_ms: 20,
        maximum_records: 4,
    };
    let id = db
        .receive_mcp_interaction(&owner, ingress())
        .await
        .unwrap()
        .id;
    let task = db
        .create_mcp_received_task(&owner, source, id, 20, quota(2, 1))
        .await
        .unwrap();
    let descriptor = doc(r#"{"model":"test"}"#);
    assert!(matches!(
        db.begin_mcp_work(&owner, id, 20, 2, 1).await.unwrap(),
        McpWorkClaim::Started(_)
    ));
    db.claim_mcp_host_operation(&owner, id, Default::default(), descriptor.clone(), 20)
        .await
        .unwrap();
    assert!(
        db.claim_mcp_remote_task(&owner, a, intent(), 20)
            .await
            .unwrap()
    );
    db.close().await.unwrap();

    let db = directory.open(false).await;
    assert_eq!(
        db.receive_mcp_interaction(&owner, ingress())
            .await
            .unwrap()
            .id,
        id
    );
    let same = db
        .create_mcp_received_task(&owner, source, id, 20, quota(2, 1))
        .await
        .unwrap();
    assert_eq!(
        same.acceptance(&representation()).unwrap(),
        task.acceptance(&representation()).unwrap()
    );
    assert!(matches!(
        db.begin_mcp_work(&owner, id, 20, 2, 1).await.unwrap(),
        McpWorkClaim::Existing(_)
    ));
    assert_eq!(
        db.claim_mcp_host_operation(&owner, id, Default::default(), descriptor, 20)
            .await,
        Err(StoreError::Conflict)
    );
    assert!(
        !db.claim_mcp_remote_task(&owner, a, intent(), 20)
            .await
            .unwrap()
    );
    let usage = db.mcp_owner_usage(&owner).await.unwrap();
    assert_eq!((usage.calls_spent, usage.outstanding), (1, 1));
    db.accept_mcp_remote_task(&owner, a, state("remote", "working"), receipt("remote"), 20)
        .await
        .unwrap();
    let payload = result("remote", false);
    db.update_mcp_remote_task(&owner, a, None, Some((false, payload.clone())), 20)
        .await
        .unwrap();
    let cancel = control("2", "tasks/cancel", task.task_id());
    db.cancel_mcp_received_task_request(&owner, session, server, &cancel, 20)
        .await
        .unwrap();
    db.close().await.unwrap();

    let db = directory.open(false).await;
    let saved = db
        .inspect_mcp_remote_task_intent(&owner, server, a.key)
        .await
        .unwrap();
    assert_eq!(saved.acceptance, Some(receipt("remote")));
    assert_eq!(saved.final_payload, Some((false, payload)));
    assert!(
        !db.claim_mcp_remote_task(&owner, a, intent(), 20)
            .await
            .unwrap()
    );
    let cancelled = db
        .mcp_received_task_cancel_receipt(&owner, session, server, &cancel, 20)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.status(), McpReceivedTaskStatus::Cancelled);
    assert_eq!(cancelled.interaction_id(), id);
    assert_eq!(db.mcp_owner_usage(&owner).await.unwrap().outstanding, 1);
    let journal = db.mcp_journal(&owner, 0, 64).await.unwrap();
    for kind in [
        "work_intent",
        "host_operation_claim",
        "remote_task_intent",
        "receiver_task_cancel_receipt",
    ] {
        assert_eq!(
            journal.iter().filter(|e| e.kind == kind).count(),
            1,
            "{kind}"
        );
    }
    db.close().await.unwrap();
}
