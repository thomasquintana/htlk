use super::*;

#[actix::test]
async fn portable_owner_takeover_preserves_exact_epochs_and_independent_event_cursors() {
    use crate::storage::PortableStore;
    use std::sync::{
        Arc,
        atomic::{AtomicI64, Ordering},
    };
    struct Clock(AtomicI64);
    impl crate::clock::CoordinatorClock for Clock {
        fn now_ms(&self) -> Result<i64, crate::failure::RuntimeFailure> {
            Ok(self.0.load(Ordering::SeqCst))
        }
    }
    let clock = Arc::new(Clock(AtomicI64::new(10)));
    let storage = PortableStore::ephemeral("owners", clock.clone(), Limits::default()).unwrap();
    let open = || Store::portable(storage.clone(), Default::default(), Default::default()).unwrap();
    let db = open();
    let host = crate::HostContext::new("host".into(), &Limits::default()).unwrap();
    let owner = db
        .acquire_mcp_owner(&host, "worker", 10, 100)
        .await
        .unwrap();
    let other = db.acquire_mcp_owner(&host, "other", 10, 100).await.unwrap();
    let server = Digest::from_bytes([3; 32]);
    let first = db.open_mcp_epoch(&owner, server, 10).await.unwrap();
    let second = db.open_mcp_epoch(&other, server, 10).await.unwrap();
    assert_ne!(first.id, second.id);
    assert_eq!(first.epoch + 1, second.epoch);
    assert_eq!(
        db.mcp_session(&other, first.id).await,
        Err(StoreError::Missing)
    );
    assert_eq!(
        db.renew_mcp_owner(&owner, 10, 99).await,
        Err(StoreError::Invalid)
    );
    db.renew_mcp_owner(&owner, 10, 110).await.unwrap();
    db.close_mcp_epoch(&owner, first.id, 10).await.unwrap();
    db.close_mcp_epoch(&owner, first.id, 10).await.unwrap();
    assert!(db.mcp_session(&owner, first.id).await.unwrap().closed);
    db.release_mcp_owner(&owner, 10).await.unwrap();
    db.close().await.unwrap();
    let db = open();
    let next = db
        .acquire_mcp_owner(&host, "worker", 10, 120)
        .await
        .unwrap();
    assert_eq!(next.generation(), 2);
    assert_eq!(
        db.validate_mcp_owner(&owner, 10).await,
        Err(StoreError::Fenced)
    );
    assert_eq!(
        db.close_mcp_epoch(&next, first.id, 10).await,
        Err(StoreError::Fenced)
    );
    check_cursor(&db, &next).await;
    clock.0.store(120, Ordering::SeqCst);
    assert_eq!(
        db.open_mcp_epoch(&next, server, 10).await,
        Err(StoreError::Fenced)
    );
    assert_eq!(db.inspection_position().await.unwrap().number(), 0);
}

async fn check_cursor(db: &Store, next: &crate::mcp::client::McpOwner) {
    let page = db.mcp_journal(next, 0, 2).await.unwrap();
    assert_eq!(page[1].kind, "session_opened");
    let rest = db.mcp_journal(next, page[1].sequence, 10).await.unwrap();
    assert_eq!(
        rest.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        [
            "owner_renewed",
            "session_closed",
            "owner_released",
            "owner_acquired"
        ]
    );
}

#[actix::test]
async fn mcp_renewal_is_monotonic_and_reacquisition_fences_the_previous_generation() {
    let store = SqliteStore::in_memory(Default::default()).await.unwrap();
    let host = crate::HostContext::new("host".into(), &Limits::default()).unwrap();
    let acquire = async |now| store.acquire_mcp_owner(&host, "worker", now, 300).await;
    let owner = store
        .acquire_mcp_owner(&host, "worker", 10, 100)
        .await
        .unwrap();
    assert_eq!(owner.generation(), 1);
    store.renew_mcp_owner(&owner, 40, 100).await.unwrap();
    assert_eq!(
        store.renew_mcp_owner(&owner, 41, 99).await,
        Err(StoreError::Invalid)
    );
    store.renew_mcp_owner(&owner, 20, 200).await.unwrap();
    let facts = store.mcp_journal(&owner, 0, 10).await.unwrap();
    assert_eq!(facts.len(), 3);
    for (event, expiry) in facts[1..].iter().zip([100, 200]) {
        assert_eq!(event.kind, "owner_renewed");
        assert_eq!(event.payload, Value::Integer(expiry));
        assert_eq!(event.timestamp_ms, 40);
        assert_eq!(event.generation, 1);
    }
    assert_eq!(acquire(199).await.err(), Some(StoreError::Fenced));
    let next = acquire(200).await.unwrap();
    assert_eq!(next.generation(), 2);
    assert_eq!(next.key(), owner.key());
    assert_eq!(
        store.renew_mcp_owner(&owner, 201, 400).await,
        Err(StoreError::Fenced)
    );
    store.renew_mcp_owner(&next, 201, 400).await.unwrap();
}

#[actix::test]
async fn invalid_time_and_oversized_owner_are_rejected_before_run_lookup() {
    let mut config = StoreConfig::default();
    config.limits.max_document_bytes = 512;
    let store = SqliteStore::in_memory(config).await.unwrap();
    let mut request = seed("authority");
    let id = request.run_id.clone();
    request.timestamp_ms = -1;
    assert_eq!(store.create_run(request).await, Err(StoreError::Invalid));
    // The CBOR text header takes three bytes at this length.
    let exact = format!("{}x", "π".repeat(254));
    for (owner, time, expected) in [
        (exact.clone(), -1, StoreError::Invalid),
        (format!("{exact}x"), 0, StoreError::Invalid),
        (exact, 0, StoreError::Missing),
    ] {
        assert_eq!(
            store.acquire(&id, owner, time, 1).await.err(),
            Some(expected)
        );
    }
    assert_eq!(counts(&store).await, (0, 0, 0));
}

#[test]
fn operational_errors_preserve_actionable_codes_and_distinct_storage_diagnostics() {
    use StoreError as E;
    for (error, code) in [
        (E::Budget, FailureCode::Budget),
        (E::Expired, FailureCode::RetentionExpired),
        (E::Fenced, FailureCode::Fenced),
        (E::IdempotencyConflict, FailureCode::IdempotencyConflict),
        (E::Corrupt, FailureCode::Digest),
        (E::Invalid, FailureCode::Input),
    ] {
        assert_eq!(error.code(), code);
    }
    let mut messages = std::collections::BTreeSet::new();
    for error in [
        E::Database,
        E::CommitUnknown,
        E::Closed,
        E::Schema,
        E::Missing,
        E::Corrupt,
    ] {
        assert!(messages.insert(error.to_string()), "{error:?}");
    }
}

#[actix::test]
async fn clock_regression_cannot_expire_or_shorten_an_existing_lease() {
    let store = SqliteStore::in_memory(Default::default()).await.unwrap();
    let mut seed = seed("window");
    seed.timestamp_ms = 50;
    let run = seed.run_id.clone();
    store.create_run(seed).await.unwrap();
    assert!(matches!(
        store.acquire(&run, "a".into(), 1, 50).await,
        Err(StoreError::Invalid)
    ));
    let lease = store.acquire(&run, "a".into(), 1, 60).await.unwrap();
    let before = store.run_header(&run).await.unwrap();
    assert_eq!(before.last_time_ms, 50);
    for until in [50, 59] {
        assert_eq!(
            store.renew(&lease, 1, until).await,
            Err(StoreError::Invalid)
        );
    }
    assert!(matches!(
        store
            .acquire_inner(&run, "b".into(), 60, 70, Acquisition::Parked)
            .await,
        Err(StoreError::Fenced)
    ));
    assert_eq!(store.run_header(&run).await.unwrap(), before);
    assert_eq!(counts(&store).await, (1, 2, 2));
    store.renew(&lease, 1, 60).await.unwrap();
    let renewed = store.run_header(&run).await.unwrap();
    assert_eq!(renewed.fence, lease.fence());
    assert_eq!(renewed.last_time_ms, 50);
    assert_eq!(renewed.expires_at_ms, Some(60));
    assert_eq!(store.renew(&lease, 60, 70).await, Err(StoreError::Fenced));
    let next = store.acquire(&run, "b".into(), 60, 70).await.unwrap();
    assert_eq!(next.fence(), lease.fence() + 1);
    assert_eq!(counts(&store).await, (1, 4, 4));
}

#[actix::test]
async fn opening_a_store_enforces_page_and_busy_limits_at_the_inclusive_boundary() {
    let maximum = StoreConfig {
        max_page_size: 4096,
        busy_timeout: Duration::from_secs(60),
        ..Default::default()
    };
    for config in [
        StoreConfig {
            max_page_size: 0,
            ..maximum.clone()
        },
        StoreConfig {
            max_page_size: 4097,
            ..maximum.clone()
        },
        StoreConfig {
            busy_timeout: maximum.busy_timeout + Duration::from_millis(1),
            ..maximum.clone()
        },
    ] {
        assert!(matches!(
            SqliteStore::in_memory(config).await,
            Err(StoreError::Invalid)
        ));
    }
    let store = SqliteStore::in_memory(maximum).await.unwrap();
    assert!(store.pending_outbox(4096).await.unwrap().is_empty());
    assert_eq!(store.pending_outbox(4097).await, Err(StoreError::Invalid));
    let expanded = SqliteStore::in_memory_with_options(
        StoreConfig {
            max_page_size: 4097,
            busy_timeout: Duration::from_secs(61),
            ..Default::default()
        },
        StoreOptions {
            page_ceiling: 4097,
            max_busy_timeout: Duration::from_secs(61),
            queue_capacity: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(expanded.pending_outbox(4097).await.unwrap().is_empty());
    assert_eq!(expanded.options().queue_capacity, 1);
    assert_eq!(store.pending_outbox(4097).await, Err(StoreError::Invalid));
    assert!(matches!(
        SqliteStore::in_memory_with_options(
            StoreConfig::default(),
            StoreOptions {
                queue_capacity: 0,
                ..Default::default()
            }
        )
        .await,
        Err(StoreError::Invalid)
    ));
}

#[test]
fn deployment_limits_cannot_exceed_sqlite_representation() {
    let mut options = StoreOptions {
        max_busy_timeout: Duration::MAX,
        page_ceiling: usize::MAX,
        ..Default::default()
    };
    let mut config = StoreConfig {
        max_page_size: u16::MAX as usize,
        busy_timeout: Duration::from_millis(i32::MAX as u64),
        ..Default::default()
    };
    validate_config(&config, &options).unwrap();
    config.max_page_size += 1;
    assert!(validate_config(&config, &options).is_err());
    config.max_page_size -= 1;
    config.busy_timeout += Duration::from_millis(1);
    assert!(validate_config(&config, &options).is_err());
    config.busy_timeout = Duration::ZERO;
    for field in [
        |o: &mut StoreOptions| o.task_row_bytes = 0,
        |o: &mut StoreOptions| o.remote_task_ceiling = 0,
        |o: &mut StoreOptions| o.received_task_ceiling = 0,
        |o: &mut StoreOptions| o.inspection_page_size = 0,
        |o: &mut StoreOptions| o.checkpoint_group_size = 0,
        |o: &mut StoreOptions| o.checkpoint_group_size = 32766,
    ] {
        let mut candidate = options.clone();
        field(&mut candidate);
        assert_eq!(
            validate_config(&config, &candidate),
            Err(StoreError::Invalid)
        );
    }
    options.checkpoint_group_size = 32765;
    validate_config(&config, &options).unwrap();
}

#[actix::test]
async fn corrupt_allocator_state_does_not_publish_a_block_or_wrap_the_counter() {
    let db = TempDb::new();
    let store = SqliteStore::open(db.path(), StoreConfig::default())
        .await
        .unwrap();
    let connection = ::rusqlite::Connection::open(db.path()).unwrap();
    connection
        .pragma_update(None, "ignore_check_constraints", true)
        .unwrap();
    let namespace = "0123456789abcdef0123456789abcdef";
    let set = |name: &str, next: i64| {
        connection
            .execute(
                "UPDATE runtime_identity SET namespace=?1,next_run=?2 WHERE singleton=1",
                (name, next),
            )
            .unwrap();
    };
    for (name, next) in [
        ("abc", 0),
        ("0123456789ABCDEF0123456789ABCDEF", 0),
        (namespace, -1),
    ] {
        set(name, next);
        assert_eq!(store.reserve_run_id().await, Err(StoreError::Corrupt));
        let saved: i64 = connection
            .query_row("SELECT next_run FROM runtime_identity", [], |r| r.get(0))
            .unwrap();
        assert_eq!(saved, next);
    }
    set(namespace, i64::MAX - 2);
    for index in [i64::MAX - 1, i64::MAX] {
        let id = store.reserve_run_id().await.unwrap();
        assert_eq!(id.as_str(), format!("run:{namespace}:{index}"));
    }
    assert_eq!(store.reserve_run_id().await, Err(StoreError::Invalid));
}

#[actix::test]
async fn possession_of_a_current_fence_does_not_authorize_a_different_owner() {
    let store = SqliteStore::in_memory(Default::default()).await.unwrap();
    let run = seed("identity");
    store.create_run(run.clone()).await.unwrap();
    let lease = store
        .acquire(&run.run_id, "original".into(), 0, 50)
        .await
        .unwrap();
    let other = RunLease {
        owner: "other".into(),
        ..lease.clone()
    };
    let command = transition("publish", vec![write("result", None, true, 42)], 1);
    assert_eq!(
        store.commit(&other, command.clone()).await,
        Err(StoreError::Fenced)
    );
    assert_eq!(counts(&store).await, (1, 2, 2));
    assert_eq!(store.commit(&lease, command).await.unwrap().sequence, 3);
    let mut request = runs::HostRequest {
        principal: "original".into(),
        method: "start_run".into(),
        target: "graph".into(),
        key: String::new(),
        digest: run.fingerprint,
    };
    assert_eq!(
        store.host_receipt(&request, 2).await,
        Err(StoreError::Invalid)
    );
    request.key = "unused".into();
    assert_eq!(store.host_receipt(&request, 2).await.unwrap(), None);
}
