use super::*;
use crate::storage::{
    codec::{reference, text},
    publication::tests::Fixed,
};
use std::sync::Arc;

fn store() -> PortableStore {
    PortableStore::ephemeral("pins", Arc::new(Fixed), Limits::default()).unwrap()
}

async fn publish(store: &PortableStore, key: Key, object: Digest) {
    let change = Change {
        expected: store.authority.head(key).await.unwrap(),
        ownership: Ownership::Unowned,
        object,
    };
    store
        .authority
        .publish(Publication {
            request: Request {
                id: object,
                digest: object,
            },
            observed_ms: 0,
            deadline_ms: None,
            processing: None,
            changes: BTreeMap::from([(key, change)]),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn checkpoint_pins_exclude_foreign_envelopes_and_uncommitted_owner_revisions() {
    let store = store();
    let owner = hash_bytes(b"owner");
    let key = Key {
        domain: Domain::Owner,
        id: owner,
    };
    let stream = store.stream(RunId::new(format!("owner:{owner}"), store.limits()).unwrap());
    let index = Index::new(&stream, store.blobs(), store.limits(), 64, 32).unwrap();
    let root = index
        .project(None, "epoch", "first", hash_bytes(b"item"))
        .await
        .unwrap();
    let fields = vec![
        text("htlk.owner/0.1"),
        text("pins"),
        reference(Some(owner)),
        Value::Integer(1),
        Value::Null,
        Value::Integer(2),
        reference(Some(root)),
    ];
    let write = async |fields| {
        store
            .blobs()
            .put(cbor::encode(&Value::Array(fields), store.limits()).unwrap())
            .await
            .unwrap()
    };
    let first = write(fields.clone()).await;
    let verify = |object, fence| store.verify_owner_pin(owner, object, fence);
    assert_eq!(verify(first, 2).await, Err(StoreError::Corrupt));
    publish(&store, key, first).await;
    assert_eq!(verify(first, 1).await, Err(StoreError::Corrupt));
    verify(first, 2).await.unwrap();
    let mut second = fields.clone();
    second[3] = Value::Integer(2);
    second[4] = reference(Some(first));
    let next = write(second).await;
    assert_eq!(verify(next, 2).await, Err(StoreError::Corrupt));
    let mut fork = fields.clone();
    fork[5] = Value::Integer(1);
    assert_eq!(verify(write(fork).await, 2).await, Err(StoreError::Corrupt));
    publish(&store, key, next).await;
    verify(first, 2).await.unwrap();
    verify(next, 2).await.unwrap();
    // A newer head cannot mask an invalid historical projection.
    for (slot, wrong) in [
        (0, text("htlk.owner/0.2")),
        (1, text("other")),
        (2, reference(Some(hash_bytes(b"other")))),
        (3, Value::Integer(0)),
        (5, Value::Integer(0)),
        (6, Value::Null),
    ] {
        let mut altered = fields.clone();
        altered[slot] = wrong;
        assert_eq!(
            verify(write(altered).await, 2).await,
            Err(StoreError::Corrupt)
        );
    }
}
