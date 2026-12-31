use super::*;

#[cfg(unix)]
#[tokio::test]
async fn reopening_recovers_only_the_durable_prefix_and_rejects_damage() {
    use std::fs;
    let clock = Arc::new(Time::default());
    let root = std::env::temp_dir().join(format!("htlk-authority-{}", std::process::id()));
    let original = ExecutionAuthority::create_local(&root, "ns", clock.clone())
        .await
        .unwrap();
    assert!(
        ExecutionAuthority::open_local(&root, "ns", clock.clone())
            .await
            .is_err()
    );
    conformance(&original, &clock).await;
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
async fn time_fences_and_original_receipts_survive_successors() {
    let clock = Arc::new(Time::default());
    assert!(ExecutionAuthority::ephemeral("../", clock.clone()).is_err());
    let authority = ExecutionAuthority::ephemeral("ns", clock.clone()).unwrap();
    conformance(&authority, &clock).await;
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
