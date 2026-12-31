//! Run-scoped callbacks must inherit the actual live operation's authority.
use super::*;
mod accounting;
mod claims;
mod ingress;
mod journal;
mod leases;
mod release;
mod replies;
use crate::{
    HostContext,
    identity::{AttemptId, InvocationId},
    mcp::client::{McpOperationOrigin, McpOwner, McpOwnerScope},
    records::SecurityLabels,
};
use htlk_executable::{ExecutionLimits, JsonDocument, digest::hash_bytes};
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

#[derive(Default)]
struct Time(AtomicI64);

impl crate::clock::CoordinatorClock for Time {
    fn now_ms(&self) -> Result<i64, crate::failure::RuntimeFailure> {
        Ok(self.0.load(Ordering::SeqCst))
    }
}

struct Run {
    time: Arc<Time>,
    db: SqliteStore,
    owner: McpOwner,
    session: Digest,
    origin: McpOperationOrigin,
}

fn row(family: RecordFamily, id: String, fields: Vec<(&str, Value)>) -> RecordWrite {
    let entries = fields.into_iter().map(|(name, v)| (name.into(), v));
    RecordWrite {
        key: RecordKey { family, id },
        expected_revision: None,
        final_record: false,
        payload: Value::Map(cbor::Map::try_from_entries(entries).unwrap()),
    }
}

fn ancestry(seed: &RunSeed, origin: &McpOperationOrigin, server: Digest) -> Vec<RecordWrite> {
    let root = seed.root_scope.to_string();
    let node = origin.invocation_id.to_string();
    let attempt = origin.attempt_id.to_string();
    let labels = SecurityLabels::new(vec!["ancestor".into()], &Limits::default()).unwrap();
    vec![
        row(
            RecordFamily::Scope,
            root.clone(),
            vec![
                ("principal", Value::Text("principal".into())),
                ("status", Value::Text("active".into())),
                (
                    "influence_labels",
                    labels.to_value(&Limits::default()).unwrap(),
                ),
                ("deadline_ms", Value::Integer(80)),
            ],
        ),
        row(
            RecordFamily::Invocation,
            node.clone(),
            vec![
                ("status", Value::Text("active".into())),
                ("scope_instance_id", Value::Text(root)),
                ("deadline_ms", Value::Integer(70)),
            ],
        ),
        row(
            RecordFamily::Attempt,
            attempt,
            vec![
                ("dispatch_state", Value::Text("possibly_sent".into())),
                ("invocation_id", Value::Text(node)),
                ("server_digest", Value::Text(server.to_string())),
                ("number", Value::Integer(1)),
                ("owner_fence", Value::Integer(1)),
            ],
        ),
    ]
}

fn accounting(seed: &RunSeed, origin: &McpOperationOrigin) -> Vec<RecordWrite> {
    let keys = [
        "run".into(),
        format!("scope:{}", seed.root_scope),
        format!("node:{}", origin.invocation_id),
    ];
    let bounds = ExecutionLimits::new()
        .with_max_mcp_calls(3)
        .unwrap()
        .to_value(&Limits::default())
        .unwrap();
    let mut rows = vec![row(
        RecordFamily::Reservation,
        origin.attempt_id.to_string(),
        vec![
            (
                "invocation_id",
                Value::Text(origin.invocation_id.to_string()),
            ),
            (
                "usage_keys",
                Value::Array(keys.iter().cloned().map(Value::Text).collect()),
            ),
        ],
    )];
    for key in keys {
        rows.push(row(
            RecordFamily::Usage,
            key,
            vec![
                ("limits", bounds.clone()),
                ("calls_spent", Value::Integer(1)),
                ("concurrency_reserved", Value::Integer(1)),
            ],
        ));
    }
    rows
}

impl Run {
    async fn portable(change: impl FnOnce(&mut Vec<RecordWrite>)) -> Self {
        Self::configured(Limits::default(), change).await
    }

    async fn bounded() -> Self {
        Self::configured(
            Limits {
                max_document_bytes: 8192,
                ..Default::default()
            },
            |_| {},
        )
        .await
    }

    async fn configured(limits: Limits, change: impl FnOnce(&mut Vec<RecordWrite>)) -> Self {
        use crate::storage::{PortableStore, codec::Batch};
        let Self {
            db, owner, origin, time, ..
        } = Self::new(change).await;
        time.0.store(10, Ordering::SeqCst);
        let storage = PortableStore::ephemeral("callbacks", time.clone(), limits.clone()).unwrap();
        let mut entries = vec![];
        for after in 0..3 {
            entries.extend(db.journal(&origin.run_id, after, 1).await.unwrap());
        }
        let mut rows = entries.into_iter();
        let mut batch = |name: &str| Batch {
            id: name.into(),
            entries: vec![rows.next().unwrap()],
        };
        let (view, _) = storage
            .create(origin.run_id.clone(), batch("start"), Default::default())
            .await
            .unwrap();
        let (view, _) = view
            .append(batch("claim"), Default::default())
            .await
            .unwrap();
        view.append(batch("dispatch"), Default::default())
            .await
            .unwrap();
        db.close().await.unwrap();
        let config = StoreConfig {
            limits,
            max_page_size: 1,
            ..Default::default()
        };
        let db = Store::portable(storage, config, Default::default()).unwrap();
        let session = db
            .open_mcp_epoch(&owner, hash_bytes(b"server"), 3)
            .await
            .unwrap()
            .id;
        Self {
            time,
            db,
            owner,
            origin,
            session,
        }
    }

    async fn new(change: impl FnOnce(&mut Vec<RecordWrite>)) -> Self {
        Self::with_limits(Limits::default(), change).await
    }

    async fn with_limits(limits: Limits, change: impl FnOnce(&mut Vec<RecordWrite>)) -> Self {
        Self::in_scope(limits, seed("callbacks").root_scope, change).await
    }

    async fn in_scope(
        limits: Limits,
        scope: ScopeInstanceId,
        change: impl FnOnce(&mut Vec<RecordWrite>),
    ) -> Self {
        let db = SqliteStore::in_memory(StoreConfig {
            limits: limits.clone(),
            max_page_size: 1,
            ..Default::default()
        })
        .await
        .unwrap();
        let seed = seed("callbacks");
        db.create_run(seed.clone()).await.unwrap();
        let lease = db
            .acquire(&seed.run_id, "worker".into(), 1, 100)
            .await
            .unwrap();
        let invocation_id = InvocationId::new(scope, &"tool".parse().unwrap(), &limits).unwrap();
        let origin = McpOperationOrigin {
            run_id: seed.run_id.clone(),
            invocation_id,
            attempt_id: AttemptId::new(invocation_id, 1, &limits).unwrap(),
        };
        let server = hash_bytes(b"server");
        let mut rows = ancestry(&seed, &origin, server);
        rows.extend(accounting(&seed, &origin));
        change(&mut rows);
        db.commit(&lease, transition("dispatch", rows, 2))
            .await
            .unwrap();
        let owner = McpOwner::new(
            HostContext::new("principal".into(), &limits).unwrap(),
            McpOwnerScope::Run(seed.run_id),
            lease.fence(),
            &limits,
        )
        .unwrap();
        let session = db.open_mcp_epoch(&owner, server, 3).await.unwrap().id;
        Self {
            time: Arc::default(),
            db,
            owner,
            session,
            origin,
        }
    }

    fn request(&self, id: i64, method: &str) -> McpInteractionIngress {
        McpInteractionIngress {
            session: self.session,
            request: format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{}}}}"#)
                .into_bytes(),
            now_ms: 4,
            deadline_ms: 90,
            maximum_records: 8,
            labels: SecurityLabels::default(),
        }
    }

    async fn sample(&self) -> Result<McpStoredInteraction, StoreError> {
        self.db
            .receive_run_mcp_interaction(
                &self.owner,
                Some(self.origin.clone()),
                self.request(1, "sampling/createMessage"),
            )
            .await
    }
}

#[actix::test]
async fn only_roots_may_omit_origin_and_each_deadline_inherits_its_authority() {
    let r = Run::new(|_| {}).await;
    let receive = |origin, request| r.db.receive_run_mcp_interaction(&r.owner, origin, request);
    let sample = r.request(1, "sampling/createMessage");
    assert_eq!(
        receive(None, sample).await.unwrap_err(),
        StoreError::Invalid
    );
    let mut wrong = r.origin.clone();
    wrong.run_id = seed("other").run_id;
    assert_eq!(
        receive(Some(wrong), r.request(1, "sampling/createMessage"))
            .await
            .unwrap_err(),
        StoreError::Fenced
    );
    let roots = receive(None, r.request(2, "roots/list")).await.unwrap();
    assert_eq!(roots.deadline_ms, 80);
    assert_eq!(roots.labels.as_slice(), &["ancestor"]);
    let sample = r.sample().await.unwrap();
    assert_eq!(sample.deadline_ms, 70);
    assert_eq!(sample.labels, roots.labels);
    r.db.validate_run_mcp_interactions(&r.origin.run_id)
        .await
        .unwrap();
    let mut late = r.request(3, "sampling/createMessage");
    late.now_ms = 70;
    assert_eq!(
        receive(Some(r.origin.clone()), late).await.unwrap_err(),
        StoreError::Deadline(FailureCode::Timeout)
    );
    let mut late = r.request(4, "roots/list");
    late.now_ms = 80;
    assert_eq!(
        receive(None, late).await.unwrap_err(),
        StoreError::Deadline(FailureCode::Timeout)
    );
}

fn edit(row: &mut RecordWrite, key: &str, value: Value) {
    let Value::Map(map) = &row.payload else {
        panic!()
    };
    let fields = map
        .iter()
        .filter(|(k, _)| *k != key)
        .map(|(k, v)| (k.to_owned(), v.clone()));
    row.payload =
        Value::Map(cbor::Map::try_from_entries(fields.chain([(key.to_owned(), value)])).unwrap());
}

#[actix::test]
async fn stale_or_terminal_ancestors_fail_before_callback_publication() {
    let foreign = InvocationId::new(
        seed("callbacks").root_scope,
        &"other".parse().unwrap(),
        &Limits::default(),
    )
    .unwrap();
    for (index, key, value) in [
        (2, "invocation_id", Value::Text(foreign.to_string())),
        (0, "status", Value::Text("failed".into())),
        (1, "status", Value::Text("failed".into())),
        (2, "owner_fence", Value::Integer(2)),
        (2, "number", Value::Integer(2)),
        (2, "dispatch_state", Value::Text("not_sent".into())),
    ] {
        let r = Run::new(|rows| edit(&mut rows[index], key, value)).await;
        assert_eq!(r.sample().await.unwrap_err(), StoreError::Fenced);
        assert_eq!(
            r.db.run_client_metadata(&r.origin.run_id, None, None)
                .await
                .unwrap()
                .0,
            vec![]
        );
    }
    for index in 0..3 {
        let r = Run::new(|rows| rows[index].final_record = true).await;
        assert_eq!(r.sample().await.unwrap_err(), StoreError::Fenced);
    }
    for (index, key, value) in [
        (
            2,
            "server_digest",
            Value::Text(hash_bytes(b"another").to_string()),
        ),
        (1, "deadline_ms", Value::Null),
        (1, "status", Value::Integer(1)),
    ] {
        let r = Run::new(|rows| edit(&mut rows[index], key, value)).await;
        assert_eq!(r.sample().await.unwrap_err(), StoreError::Corrupt);
    }
}

#[actix::test]
async fn nested_callback_requires_a_claim_and_recovers_with_its_reservation() {
    let r = Run::new(|_| {}).await;
    let (parent, child) = nested(&r).await;
    accounting::reject_damage(&r, parent, child).await;
}

#[actix::test]
async fn run_protection_includes_linked_ingress_before_dispatch_without_reading_wire_bytes() {
    let r = Run::portable(|_| {}).await;
    let run = &r.origin.run_id;
    let mut request = r.request(1, "sampling/createMessage");
    request.labels = SecurityLabels::new(vec!["callback".into()], &Limits::default()).unwrap();
    assert_eq!(
        r.db.record_protection(run).await.unwrap().as_slice(),
        &["ancestor"]
    );
    let record =
        r.db.receive_run_mcp_interaction(&r.owner, Some(r.origin.clone()), request)
            .await
            .unwrap();
    let storage = &r.db.partition().unwrap().unwrap().storage;
    storage.blobs().remove(record.raw_digest).await.unwrap();
    assert_eq!(
        r.db.record_protection(run).await.unwrap().as_slice(),
        &["ancestor", "callback"]
    );
}

#[actix::test]
async fn callback_protection_does_not_cross_invocation_or_attempt_filters() {
    let r = Run::portable(|_| {}).await;
    let record = r.sample().await.unwrap();
    let limits = Limits::default();
    let other = InvocationId::new(
        seed("callbacks").root_scope,
        &"other".parse().unwrap(),
        &limits,
    )
    .unwrap();
    let invocation = r.origin.invocation_id;
    let attempt = r.origin.attempt_id;
    let later = AttemptId::new(invocation, 2, &limits).unwrap();
    let query = |i, a| r.db.run_client_metadata(&r.origin.run_id, i, a);
    assert_eq!(
        query(Some(invocation), Some(attempt)).await.unwrap(),
        (vec![record.id], record.labels)
    );
    for (i, a) in [
        (Some(other), None),
        (None, Some(later)),
        (Some(other), Some(attempt)),
        (Some(invocation), Some(later)),
    ] {
        assert_eq!(
            query(i, a).await.unwrap(),
            (vec![], SecurityLabels::default())
        );
    }
}

#[actix::test]
async fn nested_portable_history_checks_orphans_and_authorizes_without_opening_wire_values() {
    let r = Run::portable(|_| {}).await;
    let (parent, child) = nested(&r).await;
    let p = r.db.partition().unwrap().unwrap();
    let storage = p.storage.clone();
    let record = r.db.mcp_interaction(&r.owner, child).await.unwrap();
    r.db.close().await.unwrap();
    let db = Store::portable(
        storage.clone(),
        StoreConfig {
            max_page_size: 1,
            ..Default::default()
        },
        Default::default(),
    )
    .unwrap();
    let run = &r.origin.run_id;
    db.validate_run_mcp_interactions(run).await.unwrap();
    storage.blobs().remove(record.raw_digest).await.unwrap();
    let (ids, labels) = db
        .run_client_metadata(run, Some(r.origin.invocation_id), None)
        .await
        .unwrap();
    let mut expected = [parent, child];
    expected.sort();
    assert_eq!(ids, expected);
    assert_eq!(labels, record.labels);
    assert!(db.validate_run_mcp_interactions(run).await.is_err());
    let orphan = Run::portable(|rows| {
        rows.push(row(
            RecordFamily::Reservation,
            format!("client:{}", hash_bytes(b"orphan")),
            vec![],
        ))
    })
    .await;
    assert_eq!(
        orphan
            .db
            .validate_run_mcp_interactions(&orphan.origin.run_id)
            .await,
        Err(StoreError::Corrupt)
    );
}

async fn nested(r: &Run) -> (Digest, Digest) {
    let parent = r.sample().await.unwrap();
    let child = || {
        r.db.receive_mcp_child_interaction(
            &r.owner,
            Some(r.origin.clone()),
            Some(parent.id),
            r.request(2, "sampling/createMessage"),
        )
    };
    assert_eq!(child().await.unwrap_err(), StoreError::Fenced);
    r.db.begin_mcp_work(&r.owner, parent.id, 5, 8, 8)
        .await
        .unwrap();
    r.db.claim_mcp_host_operation(
        &r.owner,
        parent.id,
        parent.labels.clone(),
        JsonDocument::new(b"{}", &Limits::default()).unwrap(),
        6,
    )
    .await
    .unwrap();
    let nested = child().await.unwrap();
    assert_eq!(nested.depth, 2);
    assert_eq!(nested.parent_interaction, Some(parent.id));
    assert_eq!(nested.deadline_ms, parent.deadline_ms);
    r.db.begin_mcp_work(&r.owner, nested.id, 7, 8, 8)
        .await
        .unwrap();
    r.db.validate_run_mcp_interactions(&r.origin.run_id)
        .await
        .unwrap();
    let (ids, labels) =
        r.db.run_client_metadata(&r.origin.run_id, None, Some(r.origin.attempt_id))
            .await
            .unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(labels, parent.labels);
    (parent.id, nested.id)
}
