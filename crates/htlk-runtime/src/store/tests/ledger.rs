use super::*;
use crate::mcp::client::McpWorkDelivery;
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

async fn admit(db: &Store, owner: &McpOwner, session: Digest) -> Digest {
    db.receive_mcp_interaction(owner, ingress(session, "1"))
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn cancellation_and_transport_ack_do_not_release_work_until_explicit_settlement() {
    let (storage, db, owner, session) = start().await;
    let id = admit(&db, &owner, session).await;
    db.begin_mcp_work(&owner, id, 10, 1, 1).await.unwrap();
    let cancelled = db.cancel_mcp_work(&owner, id, 10).await.unwrap();
    assert!(cancelled.outstanding);
    let refusal = br#"{"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"cancelled"}}"#.to_vec();
    db.record_mcp_cancelled_reply(&owner, id, refusal.clone(), 10)
        .await
        .unwrap();
    assert_eq!(
        db.record_mcp_delivery(&owner, id, true, 10).await,
        Err(StoreError::Invalid)
    );
    db.record_mcp_delivery(&owner, id, false, 10).await.unwrap();
    db.record_mcp_delivery(&owner, id, true, 10).await.unwrap();
    db.release_mcp_owner(&owner, 10).await.unwrap();
    let next = db
        .acquire_mcp_owner(owner.host(), "client", 10, 200)
        .await
        .unwrap();
    let late = async |delivery, label: &str| {
        db.retain_mcp_late_reply(
            &owner,
            id,
            McpLateEvidence {
                reply: br#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_vec(),
                labels: SecurityLabels::new(vec![label.into()], storage.limits()).unwrap(),
                usage: Some(Value::Integer(9)),
                work_delivery: delivery,
            },
            2,
        )
        .await
        .unwrap()
    };
    let unknown = late(McpWorkDelivery::Uncertain, "model").await;
    assert_eq!(
        db.settle_mcp_work(&next, id, unknown, 10)
            .await
            .unwrap_err(),
        StoreError::Invalid
    );
    let known = late(McpWorkDelivery::Completed, "model").await;
    assert_eq!(late(McpWorkDelivery::Completed, "result").await, known);
    assert_eq!(
        db.mcp_late_replies(&next, id, None, 5).await.unwrap().len(),
        2
    );
    assert_eq!(db.mcp_owner_usage(&next).await.unwrap().outstanding, 1);
    let settled = db.settle_mcp_work(&next, id, known, 10).await.unwrap();
    assert_eq!(settled.state, McpWorkState::Cancelled);
    assert_eq!(settled.reply, Some(refusal));
    assert!(settled.transport_accepted);
    db.close().await.unwrap();
    verify_settled(&storage, &next, id, known).await;
}

async fn verify_settled(storage: &PortableStore, next: &McpOwner, id: Digest, known: Digest) {
    let recovered = open(storage);
    let (saved, evidence) = recovered.mcp_work_outcome(next, id).await.unwrap();
    assert_eq!(evidence.unwrap().usage, Some(Value::Integer(9)));
    assert_eq!(saved.settlement_digest, Some(known));
    let expected = SecurityLabels::new(
        vec!["model".into(), "request".into(), "result".into()],
        storage.limits(),
    )
    .unwrap();
    assert_eq!(saved.labels, expected);
    let usage = recovered.mcp_owner_usage(next).await.unwrap();
    assert_eq!((usage.calls_spent, usage.outstanding), (1, 0));
}

#[tokio::test]
async fn racing_handlers_and_native_claims_cannot_dispatch_twice_even_after_takeover() {
    use htlk_executable::JsonDocument;
    let (storage, db, owner, session) = start().await;
    let peer = open(&storage);
    let id = admit(&db, &owner, session).await;
    let begin = async |db: &Store| db.begin_mcp_work(&owner, id, 10, 1, 1).await.unwrap();
    let (a, b) = tokio::join!(begin(&db), begin(&peer));
    assert!(matches!(
        (a, b),
        (McpWorkClaim::Started(_), McpWorkClaim::Existing(_))
            | (McpWorkClaim::Existing(_), McpWorkClaim::Started(_))
    ));
    let labels = SecurityLabels::new(vec!["model".into()], storage.limits()).unwrap();
    let descriptor = JsonDocument::new(br#"{"model":"test"}"#, storage.limits()).unwrap();
    let claim = async || {
        db.claim_mcp_host_operation(&owner, id, labels.clone(), descriptor.clone(), 10)
            .await
    };
    let token = claim().await.unwrap();
    assert_eq!(claim().await, Err(StoreError::Conflict));
    let native = async || peer.claim_mcp_native_operation(&owner, id, token, 10).await;
    native().await.unwrap();
    assert_eq!(native().await, Err(StoreError::Conflict));
    let child = db
        .receive_mcp_child_interaction(&owner, None, Some(id), ingress(session, "2"))
        .await
        .unwrap();
    assert_eq!(child.depth, 2);
    assert_eq!(child.parent_interaction, Some(id));
    assert_eq!(
        db.begin_mcp_work(&owner, child.id, 10, 2, 1)
            .await
            .unwrap_err(),
        StoreError::Budget
    );
    db.release_mcp_owner(&owner, 10).await.unwrap();
    let next = peer
        .acquire_mcp_owner(owner.host(), "client", 10, 100)
        .await
        .unwrap();
    let payload = Value::Text("completed".into());
    db.retain_mcp_native_outcome(&owner, id, payload.clone(), labels, 10)
        .await
        .unwrap();
    let (r, claim) = open(&storage)
        .mcp_host_work_evidence(&next, id)
        .await
        .unwrap();
    assert!(r.outstanding);
    assert_eq!(r.labels, child.labels);
    let claim = claim.unwrap();
    assert_eq!(claim.claim_id, token);
    assert_eq!(&claim.descriptor, descriptor.value());
    assert_eq!(claim.native_outcome, Some(payload));
    assert_eq!(
        peer.mcp_owner_usage(&next).await.unwrap(),
        McpOwnerUsage {
            calls_spent: 1,
            outstanding: 1
        }
    );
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
