use super::*;
use crate::{HostContext, mcp::client::McpOwner, records::SecurityLabels, storage::PortableStore};
use std::sync::Arc;

struct Clock;

impl crate::clock::CoordinatorClock for Clock {
    fn now_ms(&self) -> Result<i64, crate::failure::RuntimeFailure> {
        Ok(10)
    }
}

fn open(storage: &PortableStore) -> Store {
    Store::portable(storage.clone(), Default::default(), Default::default()).unwrap()
}

async fn start() -> (PortableStore, Store, McpOwner, Digest) {
    let storage = PortableStore::ephemeral("owners", Arc::new(Clock), Limits::default()).unwrap();
    let db = open(&storage);
    let host = HostContext::new("host".into(), storage.limits()).unwrap();
    let owner = db
        .acquire_mcp_owner(&host, "client", 10, 100)
        .await
        .unwrap();
    let epoch = db
        .open_mcp_epoch(&owner, Digest::from_bytes([1; 32]), 10)
        .await
        .unwrap();
    (storage, db, owner, epoch.id)
}

fn ingress(session: Digest, id: &str) -> McpInteractionIngress {
    McpInteractionIngress {
        session,
        request: format!(r#"{{"jsonrpc":"2.0","id":{id}, "method":"roots/list"}}"#).into_bytes(),
        labels: SecurityLabels::new(vec!["request".into()], &Limits::default()).unwrap(),
        deadline_ms: 90,
        now_ms: 10,
        maximum_records: 2,
    }
}

#[tokio::test]
async fn typed_requests_are_unique_and_control_reads_never_open_wire_values() {
    let (storage, db, owner, session) = start().await;
    let receive = async |i| db.receive_mcp_interaction(&owner, i).await;
    let numeric = receive(ingress(session, "7")).await.unwrap();
    let string = receive(ingress(session, r#""7""#)).await.unwrap();
    assert_ne!(numeric.id, string.id);
    let mut same = ingress(session, "7");
    same.request.push(b' ');
    assert_eq!(receive(same).await.unwrap().request, numeric.request);
    let mut different = ingress(session, "7");
    different.request = br#"{"jsonrpc":"2.0","id":7,"method":"new"}"#.to_vec();
    assert_eq!(
        receive(different).await.unwrap_err(),
        StoreError::IdempotencyConflict
    );
    assert_eq!(
        receive(ingress(session, "8")).await.unwrap_err(),
        StoreError::Invalid
    );
    db.close().await.unwrap();
    let db = open(&storage);
    let saved = db.mcp_interaction(&owner, numeric.id).await.unwrap();
    assert_eq!(saved.labels, numeric.labels);
    assert_eq!(saved.raw_digest, numeric.raw_digest);
    assert_eq!(
        db.mcp_owner_usage(&owner).await.unwrap(),
        McpOwnerUsage {
            calls_spent: 0,
            outstanding: 0
        }
    );
    storage.blobs().remove(saved.raw_digest).await.unwrap();
    let mut ids = [numeric.id, string.id];
    ids.sort();
    assert_eq!(
        db.mcp_interaction_ids(&owner, None, 1).await.unwrap(),
        ids[..1]
    );
    assert_eq!(
        db.mcp_interaction_ids(&owner, Some(ids[0]), 2)
            .await
            .unwrap(),
        ids[1..]
    );
    assert_eq!(
        db.mcp_interaction_state(&owner, numeric.id).await.unwrap(),
        Some(McpWorkState::Pending)
    );
    assert!(db.mcp_interaction(&owner, numeric.id).await.is_err());
    assert_eq!(
        db.mcp_interaction(&owner, string.id).await.unwrap().request,
        string.request
    );
}
