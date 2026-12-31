use super::*;
mod interruption;

#[cfg(feature = "postgres")]
async fn connect() -> tokio_postgres::Client {
    let url = std::env::var("HTLK_TEST_POSTGRES_URL").unwrap();
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(async move {
        connection.await.unwrap();
    });
    client
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_clients_observe_one_owner_and_one_winning_publication() {
    let schema = format!(
        "authority_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let first = connect().await;
    let second = connect().await;
    let set = format!("SET search_path TO {schema}");
    first
        .batch_execute(&format!("CREATE SCHEMA {schema}; {set}"))
        .await
        .unwrap();
    second.batch_execute(&set).await.unwrap();
    let clock = Arc::new(Time::default());
    let a = ExecutionAuthority::create_postgres(first, "ns", clock.clone())
        .await
        .unwrap();
    let b = ExecutionAuthority::open_postgres(second, "ns", clock.clone())
        .await
        .unwrap();
    conformance(&a, &clock).await;
    let current = b.head(run()).await.unwrap();
    assert_eq!(current, a.head(run()).await.unwrap());
    assert_eq!(
        b.page(Domain::Run, None).await.unwrap(),
        vec![(run(), current.unwrap())]
    );
    assert!(
        a.page(Domain::Run, Some(run().id))
            .await
            .unwrap()
            .is_empty()
    );
    let held = Ownership::Held(Lease { owner: id(44), fence: 2 });
    let (left, right) = tokio::join!(
        a.publish(publication(4, current, held)),
        b.publish(publication(5, current, held))
    );
    assert!(matches!(
        (left, right),
        (Ok(_), Err(StoreError::Conflict)) | (Err(StoreError::Conflict), Ok(_))
    ));
    assert_eq!(a.head(run()).await.unwrap(), b.head(run()).await.unwrap());
    feed(&a, &b).await;
    connect()
        .await
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn reopening_recovers_only_the_durable_prefix_and_rejects_damage() {
    use std::fs;
    let clock = Arc::new(Time::default());
    let root = std::env::temp_dir().join(format!("htlk-authority-{}", std::process::id()));
    let original = ExecutionAuthority::create_local(&root, "ns", clock.clone())
        .await
        .unwrap();
    assert_eq!(original.watermark().await.unwrap(), (0, 0));
    assert!(
        ExecutionAuthority::open_local(&root, "ns", clock.clone())
            .await
            .is_err()
    );
    conformance(&original, &clock).await;
    assert_eq!(original.coordinates().await.unwrap(), (3, 3, 30));
    original.offset(id(8), Some(0)).await.unwrap();
    let committed = original.head(run()).await.unwrap();
    drop(original);
    fs::write(root.join(".pending"), b"incomplete").unwrap();
    fs::write(root.join("0000000000000000004.cbor"), b"orphan").unwrap();
    assert!(
        ExecutionAuthority::open_local(&root, "other", clock.clone())
            .await
            .is_err()
    );
    let restored = ExecutionAuthority::open_local(&root, "ns", clock.clone())
        .await
        .unwrap();
    assert_eq!(restored.head(run()).await.unwrap(), committed);
    assert_eq!(restored.offset(id(8), None).await.unwrap(), 1);
    assert_eq!(restored.notification(4).await.unwrap(), None);
    let request = publication(1, None, Ownership::Unowned).request;
    assert_eq!(
        restored.reconcile(request).await.unwrap().unwrap().serial,
        1
    );
    let park = Ownership::Park(Lease { owner: id(44), fence: 2 }, 90);
    assert_eq!(
        restored
            .publish(publication(4, committed, park))
            .await
            .unwrap()
            .serial,
        4
    );
    feed(&restored, &restored).await;
    drop(restored);
    fs::write(root.join("0000000000000000002.cbor"), [0]).unwrap();
    assert!(
        ExecutionAuthority::open_local(&root, "ns", clock)
            .await
            .is_err()
    );
    fs::remove_dir_all(root).unwrap();
}

use std::sync::atomic::{AtomicI64, Ordering};

#[derive(Default)]
struct Time(AtomicI64);

impl CoordinatorClock for Time {
    fn now_ms(&self) -> std::result::Result<i64, crate::failure::RuntimeFailure> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

fn id(n: u8) -> Digest {
    Digest::from_bytes([n; 32])
}

fn run() -> Key {
    Key::new(Domain::Run, &Value::Text("r".into()), &Limits::default()).unwrap()
}

fn publication(n: u8, expected: Option<Head>, ownership: Ownership) -> Publication {
    Publication {
        request: Request { id: id(n), digest: id(n) },
        observed_ms: 0,
        deadline_ms: None,
        processing: None,
        changes: BTreeMap::from([(
            run(),
            Change {
                expected,
                ownership,
                object: id(n),
            },
        )]),
    }
}

#[tokio::test]
async fn durable_time_bounds_worker_observations_independently_of_clock_rollback() {
    let clock = Arc::new(Time(AtomicI64::new(10)));
    let authority = ExecutionAuthority::ephemeral("ns", clock.clone()).unwrap();
    authority
        .publish(publication(1, None, Ownership::Unowned))
        .await
        .unwrap();
    clock.0.store(3, Ordering::SeqCst);
    assert_eq!(authority.now(10).await, Ok(10));
    assert_eq!(authority.now(11).await, Err(StoreError::Invalid));
    assert_eq!(authority.now(-1).await, Err(StoreError::Invalid));
    clock.0.store(-1, Ordering::SeqCst);
    assert_eq!(authority.now(0).await, Err(StoreError::Invalid));
}

#[tokio::test]
async fn session_facts_require_a_current_lease_without_advancing_run_visibility() {
    let clock = Arc::new(Time::default());
    let authority = ExecutionAuthority::ephemeral("ns", clock.clone()).unwrap();
    authority
        .publish(publication(
            1,
            None,
            Ownership::Acquire {
                owner: id(7),
                until_ms: 10,
            },
        ))
        .await
        .unwrap();
    let original = authority.head(run()).await.unwrap();
    let verify = Ownership::Verify(Lease { owner: id(7), fence: 1 });
    let mut change = publication(2, original, verify);
    change.changes.get_mut(&run()).unwrap().object = id(1);
    assert_eq!(
        authority.publish(change.clone()).await,
        Err(StoreError::Invalid)
    );
    let key = Key {
        domain: Domain::Owner,
        id: id(5),
    };
    change.changes.insert(
        key,
        Change {
            expected: None,
            ownership: Ownership::Unowned,
            object: id(3),
        },
    );
    let mut invalid = change.clone();
    invalid.changes.get_mut(&run()).unwrap().object = id(4);
    assert_eq!(authority.publish(invalid).await, Err(StoreError::Invalid));
    let receipt = authority.publish(change.clone()).await.unwrap();
    assert_eq!((receipt.serial, receipt.position), (2, 1));
    assert_eq!(authority.head(run()).await.unwrap(), original);
    let session = authority.head(key).await.unwrap();
    change.changes.get_mut(&key).unwrap().expected = session;
    change.request.id = id(6);
    clock.0.store(10, Ordering::SeqCst);
    assert_eq!(authority.publish(change).await, Err(StoreError::Fenced));
    assert_eq!(authority.head(key).await.unwrap(), session);
    assert_eq!(authority.watermark().await.unwrap(), (2, 1));
}

#[tokio::test]
async fn rejected_proposals_never_consume_serials_or_leave_receipts() {
    let clock = Arc::new(Time::default());
    let authority = ExecutionAuthority::ephemeral("ns", clock.clone()).unwrap();
    let initial = publication(1, None, Ownership::Unowned);
    let mut empty = initial.clone();
    empty.changes.clear();
    assert_eq!(authority.publish(empty).await, Err(StoreError::Invalid));
    let mut excessive = initial.clone();
    for n in 0..4096i64 {
        let key = Key::new(Domain::Reference, &Value::Integer(n), &Limits::default()).unwrap();
        excessive.changes.insert(key, initial.changes[&run()]);
    }
    assert_eq!(authority.publish(excessive).await, Err(StoreError::Invalid));
    for observed in [-1, 1] {
        let mut invalid = initial.clone();
        invalid.observed_ms = observed;
        assert_eq!(authority.publish(invalid).await, Err(StoreError::Invalid));
    }
    let mut expired = initial.clone();
    expired.processing = Some(Instant::now());
    assert_eq!(authority.publish(expired).await, Err(StoreError::Fenced));
    clock.0.store(-1, Ordering::SeqCst);
    assert_eq!(
        authority.publish(initial.clone()).await,
        Err(StoreError::Invalid)
    );
    clock.0.store(1, Ordering::SeqCst);
    assert_eq!(authority.reconcile(initial.request).await.unwrap(), None);
    assert_eq!(
        authority
            .publish(publication(1, None, Ownership::TerminalEvidence))
            .await,
        Err(StoreError::Fenced)
    );
    let receipt = authority.publish(initial).await.unwrap();
    assert_eq!((receipt.serial, receipt.position), (1, 1));
    reject_invalid_coordinates(&authority).await;
    check_lease_rejections(&authority).await;
}

async fn check_lease_rejections(authority: &ExecutionAuthority) {
    let current = authority.head(run()).await.unwrap();
    let acquired = Ownership::Acquire {
        owner: id(8),
        until_ms: 8,
    };
    reject_early_release(authority, current).await;
    authority
        .publish(publication(2, current, acquired))
        .await
        .unwrap();
    let current = authority.head(run()).await.unwrap();
    let lease = Lease { owner: id(8), fence: 1 };
    let mut early = publication(3, current, Ownership::Park(lease, 0));
    early.observed_ms = 1;
    assert_eq!(authority.publish(early).await, Err(StoreError::Fenced));
    for denied in [
        acquired,
        Ownership::Wake {
            owner: id(8),
            until_ms: 9,
        },
        Ownership::Held(Lease { fence: 2, ..lease }),
        Ownership::Renew(lease, 7),
        Ownership::Unowned,
        Ownership::Held(Lease { owner: id(9), ..lease }),
    ] {
        assert_eq!(
            authority.publish(publication(3, current, denied)).await,
            Err(StoreError::Fenced)
        );
    }
    assert_eq!(authority.watermark().await.unwrap(), (2, 2));
}

async fn reject_early_release(authority: &ExecutionAuthority, current: Option<Head>) {
    let owner = id(8);
    for denied in [
        Ownership::Acquire { owner, until_ms: 1 },
        Ownership::Wake { owner, until_ms: 8 },
    ] {
        assert_eq!(
            authority.publish(publication(2, current, denied)).await,
            Err(StoreError::Fenced)
        );
    }
}

async fn reject_invalid_coordinates(authority: &ExecutionAuthority) {
    for serial in [0, -1] {
        assert_eq!(
            authority.notification(serial).await,
            Err(StoreError::Invalid)
        );
    }
    for offset in [-1, i64::MAX] {
        assert_eq!(
            authority.offset(id(9), Some(offset)).await,
            Err(StoreError::Invalid)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn corrupted_offsets_and_foreign_log_headers_cannot_skip_work() {
    use htlk_executable::cbor;
    use std::fs;
    let root = std::env::temp_dir().join(format!("htlk-offsets-{}", std::process::id()));
    let authority = ExecutionAuthority::create_local(&root, "ns", Arc::new(Time::default()))
        .await
        .unwrap();
    authority
        .publish(publication(1, None, Ownership::Unowned))
        .await
        .unwrap();
    let limits = Limits::default();
    authority.offset(id(9), Some(0)).await.unwrap();
    let path = root.join(format!("offset-{}.cbor", id(9)));
    let saved = fs::read(&path).unwrap();
    let Value::Array(fields) = cbor::decode(&saved, &limits).unwrap() else {
        unreachable!()
    };
    for (field, value) in [
        (0, Value::Text("v2".into())),
        (1, Value::Text("foreign".into())),
        (2, Value::Null),
        (3, Value::Integer(-1)),
        (3, Value::Integer(2)),
    ] {
        let mut bad = fields.clone();
        bad[field] = value;
        fs::write(&path, cbor::encode(&Value::Array(bad), &limits).unwrap()).unwrap();
        assert_eq!(
            authority.offset(id(9), None).await,
            Err(StoreError::Corrupt)
        );
    }
    fs::write(path, saved).unwrap();
    let control = fs::read(root.join("0000000000000000001.cbor")).unwrap();
    let Value::Array(fields) = cbor::decode(&control, &limits).unwrap() else {
        unreachable!()
    };
    for i in 0..4 {
        let mut bad = fields.clone();
        bad[i] = Value::Text("foreign".into());
        let bytes = cbor::encode(&Value::Array(bad), &limits).unwrap();
        assert!(format::decode("ns", None, &bytes).is_err());
    }
    assert_eq!(authority.offset(id(9), None).await.unwrap(), 1);
    assert_eq!(
        authority.offset(id(9), Some(1)).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(authority.watermark().await.unwrap(), (1, 1));
    drop(authority);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn failed_local_staging_does_not_advance_the_pointer() {
    use std::fs;
    let clock = Arc::new(Time::default());
    let root = std::env::temp_dir().join(format!("htlk-staging-{}", std::process::id()));
    assert!(
        ExecutionAuthority::create_local(&root, "../", clock.clone())
            .await
            .is_err()
    );
    let authority = ExecutionAuthority::create_local(&root, "ns", clock.clone())
        .await
        .unwrap();
    let before = fs::read(root.join("HEAD")).unwrap();
    fs::create_dir(root.join(".pending")).unwrap();
    let request = publication(1, None, Ownership::Unowned);
    assert!(authority.publish(request.clone()).await.is_err());
    assert_eq!(fs::read(root.join("HEAD")).unwrap(), before);
    assert_eq!(authority.head(run()).await.unwrap(), None);
    fs::remove_dir(root.join(".pending")).unwrap();
    assert_eq!(authority.publish(request).await.unwrap().position, 1);
    drop(authority);
    let path = root.join("0000000000000000001.cbor");
    let saved = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(root.join("HEAD"), &path).unwrap();
    assert!(
        ExecutionAuthority::open_local(&root, "ns", clock.clone())
            .await
            .is_err()
    );
    fs::remove_file(&path).unwrap();
    fs::write(&path, saved).unwrap();
    assert!(
        ExecutionAuthority::open_local(&root, "ns", clock)
            .await
            .is_ok()
    );
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn time_fences_and_original_receipts_survive_successors() {
    let clock = Arc::new(Time::default());
    assert!(ExecutionAuthority::ephemeral("../", clock.clone()).is_err());
    let authority = ExecutionAuthority::ephemeral("ns", clock.clone()).unwrap();
    conformance(&authority, &clock).await;
    feed(&authority, &authority).await;
}

async fn feed(a: &ExecutionAuthority, b: &ExecutionAuthority) {
    let (serial, position) = a.watermark().await.unwrap();
    let mut change = publication(9, None, Ownership::Unowned);
    let binding = Key {
        domain: Domain::Binding,
        id: id(9),
    };
    let other = Key {
        domain: Domain::Run,
        id: id(19),
    };
    let update = change.changes[&run()];
    change.changes.insert(binding, update);
    change.changes.insert(other, update);
    assert_eq!(a.publish(change.clone()).await, Err(StoreError::Conflict));
    assert_eq!(b.head(binding).await.unwrap(), None);
    assert_eq!(b.head(other).await.unwrap(), None);
    assert_eq!(b.notification(serial + 1).await.unwrap(), None);
    change.changes.remove(&run());
    let third = Key {
        domain: Domain::Run,
        id: id(29),
    };
    change.changes.insert(third, update);
    let receipt = a.publish(change).await.unwrap();
    let notification = b.notification(serial + 1).await.unwrap().unwrap();
    assert_eq!(notification.receipt, receipt);
    assert_eq!(receipt.position, position + 1);
    assert_eq!(notification.heads.len(), 3);
    for key in [third, other, binding] {
        assert_eq!(notification.heads[&key].object, id(9));
    }
    let mut only = publication(10, None, Ownership::Unowned);
    only.changes.clear();
    only.changes.insert(
        Key {
            domain: Domain::Owner,
            id: id(11),
        },
        update,
    );
    assert_eq!(a.publish(only).await.unwrap().position, position + 1);
    assert_eq!(b.offset(id(12), Some(1)).await, Err(StoreError::Conflict));
    assert_eq!(a.offset(id(12), Some(0)).await.unwrap(), 1);
    assert_eq!(b.offset(id(12), Some(0)).await.unwrap(), 1);
    assert_eq!(b.offset(id(12), Some(1)).await.unwrap(), 2);
    assert_eq!(a.offset(id(12), None).await.unwrap(), 2);
    assert_eq!(b.offset(id(13), None).await.unwrap(), 0);
    assert_eq!(a.offset(id(12), Some(0)).await, Err(StoreError::Conflict));
    assert_eq!(b.watermark().await.unwrap(), (serial + 2, position + 1));
    check_history(b, position, [other, third]).await;
}

async fn check_history(a: &ExecutionAuthority, prior: i64, new: [Key; 2]) {
    let pin = prior + 1;
    let original = a.history(History::Run(run()), 1).await.unwrap();
    assert_eq!(original[0].head.object, id(1));
    let first = original[0].ordinal;
    assert_eq!(
        a.history(History::Created(0), prior).await.unwrap(),
        original
    );
    assert!(
        a.history(History::Run(new[0]), prior)
            .await
            .unwrap()
            .is_empty()
    );
    let added = a.history(History::Created(first), pin).await.unwrap();
    assert_eq!(added.iter().map(|row| row.key).collect::<Vec<_>>(), new);
    assert!(added.iter().all(|row| row.position == pin));
    let changes = a.history(History::Changed(first), pin).await.unwrap();
    assert_eq!(changes[0].head.object, id(2));
    assert_eq!(&changes[changes.len() - 2..], added);
    assert_eq!(
        a.history(History::Changed(added[0].ordinal), pin)
            .await
            .unwrap(),
        &added[1..]
    );
    for (query, at) in [
        (History::Changed(-1), pin),
        (History::Created(0), pin + 1),
        (History::Run(run()), -1),
        (
            History::Run(Key {
                domain: Domain::Binding,
                id: id(9),
            }),
            pin,
        ),
    ] {
        assert_eq!(a.history(query, at).await, Err(StoreError::Invalid));
    }
}

async fn conformance(authority: &ExecutionAuthority, clock: &Time) {
    clock.0.store(10, Ordering::SeqCst);
    let first = publication(
        1,
        None,
        Ownership::Acquire {
            owner: id(42),
            until_ms: 20,
        },
    );
    let receipt = authority.publish(first.clone()).await.unwrap();
    let lease = Lease { owner: id(42), fence: 1 };
    assert_eq!(receipt.position, 1);
    let current = authority.head(run()).await.unwrap();
    let mut denied = publication(2, current, Ownership::Held(lease));
    denied.deadline_ms = Some(10);
    assert_eq!(authority.publish(denied).await, Err(StoreError::Fenced));
    clock.0.store(3, Ordering::SeqCst);
    let renewed = publication(2, current, Ownership::Renew(lease, 30));
    assert_eq!(
        authority.publish(renewed.clone()).await.unwrap().time_ms,
        10
    );
    assert_eq!(authority.publish(first.clone()).await.unwrap(), receipt);
    assert_eq!(
        authority.reconcile(first.request).await.unwrap(),
        Some(receipt)
    );
    let mut changed = renewed.request;
    changed.digest = id(4);
    assert_eq!(
        authority.reconcile(changed).await,
        Err(StoreError::IdempotencyConflict)
    );
    let current = authority.head(run()).await.unwrap();
    clock.0.store(30, Ordering::SeqCst);
    assert_eq!(
        authority
            .publish(publication(3, current, Ownership::Held(lease)))
            .await,
        Err(StoreError::Fenced)
    );
    let acquire = publication(
        3,
        current,
        Ownership::Acquire {
            owner: id(44),
            until_ms: 100,
        },
    );
    assert_eq!(authority.publish(acquire).await.unwrap().position, 3);
    let current = authority.head(run()).await.unwrap();
    assert_eq!(current.unwrap().fence, 2);
    assert_eq!(
        authority
            .publish(publication(4, current, Ownership::Held(lease)))
            .await,
        Err(StoreError::Fenced)
    );
}
