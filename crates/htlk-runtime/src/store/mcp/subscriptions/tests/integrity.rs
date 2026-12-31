use super::*;

#[tokio::test]
async fn pending_subscription_requires_an_unsettled_operation_bound_to_this_session() {
    for (index, damage) in [
        (3, Value::Text(Digest::from_bytes([42; 32]).to_string())),
        (6, Value::Text("acknowledged".into())),
    ] {
        let f = Fixture::portable().await;
        let operation = f.start(URI).await;
        let id = operation.id().to_string();
        let handle = f.store.partition().unwrap().unwrap();
        Ledger::edit(handle, &f.owner, 10, |mut tx| async {
            let Value::Array(mut fields) = tx.get("subscription-op", &id).await?.unwrap() else {
                panic!("missing operation");
            };
            fields[index] = damage.clone();
            tx.set("subscription-op", &id, Value::Array(fields)).await?;
            Ok((tx, ()))
        })
        .await
        .unwrap();
        assert_eq!(f.read().await.err(), Some(StoreError::Corrupt));
        assert_eq!(
            f.store
                .settle_mcp_subscription(&f.owner, &operation, Acknowledged, 10)
                .await
                .err(),
            Some(StoreError::Corrupt)
        );
    }
}

#[tokio::test]
async fn restoration_rejects_older_or_foreign_epochs_and_replayed_ack_cannot_clear_a_later_intent()
{
    let mut f = Fixture::portable().await;
    let open = |server| f.store.open_mcp_epoch(&f.owner, server, 10);
    let older = f.session;
    let foreign = open(Digest::from_bytes([12; 32])).await.unwrap().id;
    f.session = open(SERVER).await.unwrap().id;
    let first = f.start(URI).await;
    let settle = |result| {
        f.store
            .settle_mcp_subscription(&f.owner, &first, result, 10)
    };
    let held = settle(McpSubscriptionOutcome::Uncertain).await.unwrap();
    assert_eq!(held.operation(), Some(first.id()));
    assert!(settle(Acknowledged).await.unwrap().converged());
    let Dispatch { operation, .. } = f.set(URI, "first", false).await else {
        panic!()
    };
    assert_eq!(
        settle(Acknowledged).await.unwrap().operation(),
        Some(operation.id())
    );
    assert_eq!(
        settle(NotSent).await.err(),
        Some(StoreError::IdempotencyConflict)
    );
    f.store
        .close_mcp_epoch(&f.owner, f.session, 10)
        .await
        .unwrap();
    let gap = f.read().await.unwrap();
    for session in [foreign, older] {
        let restore = McpSubscriptionRestore {
            id: gap.id(),
            previous_session: f.session,
            session,
        };
        assert_eq!(
            f.store
                .restore_mcp_subscription(&f.owner, restore, budget(), 10)
                .await
                .err(),
            Some(StoreError::Fenced)
        );
        assert_eq!(f.read().await.unwrap().operation(), Some(operation.id()));
    }
}

#[actix::test]
async fn historical_acknowledgements_must_match_their_epoch_and_cannot_settle_a_new_claim() {
    let f = Fixture::new().await;
    let first = f.start(URI).await;
    let settle = async |operation: &McpSubscriptionOperation| {
        f.store
            .settle_mcp_subscription(&f.owner, operation, Acknowledged, 10)
            .await
    };
    assert!(settle(&first).await.unwrap().converged());
    let Dispatch { operation, record } = f.set(URI, "first", false).await else {
        panic!()
    };
    assert_eq!(
        settle(&first).await.unwrap().operation(),
        Some(operation.id())
    );
    let other = f.store.open_mcp_epoch(&f.owner, SERVER, 10).await.unwrap();
    for (session, generation, outcome, expected) in [
        (
            other.id,
            first.generation,
            "acknowledged",
            StoreError::Corrupt,
        ),
        (
            first.session,
            first.generation + 1,
            "acknowledged",
            StoreError::Corrupt,
        ),
        (
            first.session,
            first.generation,
            "uncertain",
            StoreError::Conflict,
        ),
    ] {
        let id = first.id().to_string();
        let updated = f.store.connection.call(move |db| db.execute(
            "UPDATE mcp_subscription_operations SET session_id=?1,generation=?2,outcome=?3 WHERE operation_id=?4",
            params![session.to_string(),generation,outcome,id],
        )).await.unwrap();
        assert_eq!(updated, 1);
        assert_eq!(settle(&first).await.err(), Some(expected));
        let current = f.read().await.unwrap();
        assert_eq!(current.revision(), record.revision());
        assert_eq!(current.operation(), Some(operation.id()));
    }
    let inactive = settle(&operation).await.unwrap();
    assert_eq!(inactive.state(), McpSubscriptionState::Inactive);
    assert!(inactive.converged());
}

#[actix::test]
async fn a_not_sent_receipt_cannot_manufacture_the_acknowledged_state() {
    let f = Fixture::new().await;
    let subscribe = f.start(URI).await;
    let change = async |prior: &'static str| {
        f.store.connection.call(move |db| {
            db.execute("UPDATE mcp_subscription_operations SET prior_state=?1 WHERE outcome='uncertain'",[prior])
        }).await.unwrap()
    };
    let settle = async |operation: &McpSubscriptionOperation, outcome| {
        f.store
            .settle_mcp_subscription(&f.owner, operation, outcome, 10)
            .await
    };
    let reject = async |operation: &McpSubscriptionOperation, prior| {
        let revision = f.read().await.unwrap().revision();
        assert_eq!(change(prior).await, 1);
        assert!(matches!(
            settle(operation, NotSent).await,
            Err(StoreError::Corrupt)
        ));
        let unchanged = f.read().await.unwrap();
        assert_eq!(unchanged.revision(), revision);
        assert_eq!(unchanged.operation(), Some(operation.id()));
        assert!(!unchanged.converged());
    };
    reject(&subscribe, "active").await;
    change("inactive").await;
    assert!(settle(&subscribe, Acknowledged).await.unwrap().converged());
    let Dispatch { operation, .. } = f.set(URI, "first", false).await else {
        panic!()
    };
    reject(&operation, "inactive").await;
    change("active").await;
    let retained = settle(&operation, NotSent).await.unwrap();
    assert_eq!(retained.state(), McpSubscriptionState::Active);
    assert!(!retained.converged());
}

#[actix::test]
async fn changed_claim_fields_cannot_settle_either_of_two_uncertain_operations() {
    changed_claim(Fixture::new().await).await;
    changed_claim(Fixture::portable().await).await;
}

async fn changed_claim(f: Fixture) {
    let a = f.start(URI).await;
    let b = f.start("test://b").await;
    let other = f.store.open_mcp_epoch(&f.owner, SERVER, 10).await.unwrap();
    for (altered, error) in [
        (
            McpSubscriptionOperation {
                generation: a.generation + 1,
                ..a.clone()
            },
            StoreError::Fenced,
        ),
        (
            McpSubscriptionOperation {
                session: other.id,
                ..a.clone()
            },
            StoreError::Fenced,
        ),
        (
            McpSubscriptionOperation {
                subscription: b.subscription,
                ..a.clone()
            },
            StoreError::Corrupt,
        ),
        (
            McpSubscriptionOperation {
                action: McpSubscriptionAction::Unsubscribe,
                ..a.clone()
            },
            StoreError::Corrupt,
        ),
    ] {
        assert_eq!(
            f.store
                .settle_mcp_subscription(&f.owner, &altered, Acknowledged, 10)
                .await
                .err(),
            Some(error)
        );
        assert_eq!(f.read().await.unwrap().operation(), Some(a.id()));
    }
    for operation in [a, b] {
        let record = f
            .store
            .settle_mcp_subscription(&f.owner, &operation, Acknowledged, 10)
            .await
            .unwrap();
        assert!(record.converged());
        assert_eq!(record.state(), McpSubscriptionState::Active);
    }
}

#[actix::test]
async fn inconsistent_subscription_heads_block_both_inspection_and_acknowledgement() {
    let f = Fixture::new().await;
    let operation = f.start(URI).await;
    let original = f.read().await.unwrap();
    f.start("test://b").await;
    let change = |assignment: &'static str| {
        f.store.connection.call(move |db| {
            db.execute_batch(&format!(
                "PRAGMA ignore_check_constraints=ON;
                 UPDATE mcp_resource_subscriptions SET {assignment} WHERE uri='test://a';
                 PRAGMA ignore_check_constraints=OFF"
            ))
        })
    };
    for assignment in [
        "uri='changed'",
        "revision=0",
        "generation=0",
        "generation=2",
        "state='active'",
        "operation_id=NULL",
        "operation_id=(SELECT operation_id FROM mcp_resource_subscriptions WHERE uri='test://b')",
    ] {
        change(assignment).await.unwrap();
        assert!(
            matches!(f.read().await, Err(StoreError::Corrupt)),
            "{assignment}"
        );
        assert!(matches!(
            f.store
                .settle_mcp_subscription(&f.owner, &operation, Acknowledged, 10)
                .await,
            Err(StoreError::Corrupt)
        ));
        let revision = original.revision();
        let subscription = original.id().to_string();
        let id = operation.id().to_string();
        f.store
            .connection
            .call(move |db| {
                db.execute(
                    "UPDATE mcp_resource_subscriptions SET uri=?1,revision=?2,generation=1,
                 state='uncertain',operation_id=?3 WHERE subscription_id=?4",
                    params![URI, revision, id, subscription],
                )
            })
            .await
            .unwrap();
        assert_eq!(f.read().await.unwrap().operation(), Some(operation.id()));
    }
    assert!(
        f.store
            .settle_mcp_subscription(&f.owner, &operation, Acknowledged, 10)
            .await
            .unwrap()
            .converged()
    );
}
