use super::*;
use crate::failure::FailureCode;
use crate::{
    failure::RuntimeFailure,
    mcp::client::{
        McpAwaitReply, McpClientAuthorization, McpClientAuthorizer, McpClientConfig,
        McpClientHandler, McpClientPersistence, McpClientService, McpInteractionHost,
        McpInteractionResponse, McpUrlAddress,
    },
};
use std::sync::Arc;
mod disclosure;
mod integrity;

struct Host;

impl crate::clock::CoordinatorClock for Host {
    fn now_ms(&self) -> Result<i64, RuntimeFailure> {
        Ok(6)
    }
}

impl McpClientAuthorizer for Host {
    fn authorize(
        &self,
        _: &HostContext,
        _: McpClientAuthorization<'_>,
    ) -> Result<(), RuntimeFailure> {
        Ok(())
    }
}

async fn consent(f: &Fixture, id: Digest, params: Digest, callback: Digest) {
    let persistence = McpClientPersistence::new(f.store.clone(), Arc::new(Host));
    let handler: Arc<dyn McpClientHandler> = Arc::new(McpAwaitReply::new(persistence.clone()));
    let config = McpClientConfig::new(
        Default::default(),
        [(McpClientService::ElicitationUrl, handler)].into(),
        None,
    )
    .unwrap()
    .with_persistence(persistence)
    .with_authorizer(Arc::new(Host));
    let host = McpInteractionHost::new(config).unwrap();
    let address = McpUrlAddress {
        interaction_id: id,
        server: SERVER,
        session: f.session,
    };
    let submit = |request_digest| {
        host.respond_url(
            f.owner.host(),
            &f.owner,
            address,
            McpInteractionResponse {
                request_digest,
                idempotency_key: "consent",
                result: JsonDocument::new(br#"{"action":"accept"}"#, &Limits::default()).unwrap(),
            },
        )
    };
    assert_eq!(
        submit(callback).await.unwrap_err().code(),
        FailureCode::Digest
    );
    assert_eq!(f.inspect(id).await.consent, McpUrlConsent::Pending);
    let receipt = submit(params).await.unwrap();
    assert_eq!(receipt.interaction_id, id);
    assert_eq!(
        submit(params).await.unwrap().reply_digest,
        receipt.reply_digest
    );
    assert_eq!(f.inspect(id).await.consent, McpUrlConsent::Accepted);
}

const SERVER: Digest = Digest::from_bytes([3; 32]);
const PARAMS: &str = r#"{"mode":"url","url":"https://example.invalid/visit","message":"Confirm","elicitationId":"visit"}"#;

struct Fixture {
    store: SqliteStore,
    owner: McpOwner,
    session: Digest,
    clock: Arc<Time>,
}

#[derive(Default)]
struct Time(std::sync::atomic::AtomicI64);

impl crate::clock::CoordinatorClock for Time {
    fn now_ms(&self) -> Result<i64, RuntimeFailure> {
        Ok(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
}

impl Fixture {
    async fn new() -> Self {
        let store = SqliteStore::in_memory(Default::default()).await.unwrap();
        Self::bind(store, Arc::default()).await
    }

    async fn portable() -> Self {
        let clock = Arc::new(Time::default());
        clock.0.store(10, std::sync::atomic::Ordering::SeqCst);
        let storage =
            crate::storage::PortableStore::ephemeral("url", clock.clone(), Default::default())
                .unwrap();
        let store = Store::portable(storage, Default::default(), Default::default()).unwrap();
        Self::bind(store, clock).await
    }

    fn advance(&self, now: i64) {
        self.clock
            .0
            .fetch_max(now, std::sync::atomic::Ordering::SeqCst);
    }

    async fn bind(store: Store, clock: Arc<Time>) -> Self {
        let actor = HostContext::new("alice".into(), &Limits::default()).unwrap();
        let owner = store
            .acquire_mcp_owner(&actor, "url", 1, 1000)
            .await
            .unwrap();
        let session = store.open_mcp_epoch(&owner, SERVER, 2).await.unwrap().id;
        Self {
            store,
            owner,
            session,
            clock,
        }
    }

    async fn require(&self, deadline_ms: i64) -> Result<Digest, StoreError> {
        self.require_for(1, PARAMS, deadline_ms).await
    }

    async fn require_for(
        &self,
        rpc: i64,
        params: &str,
        deadline_ms: i64,
    ) -> Result<Digest, StoreError> {
        let raw = format!(
            r#"{{"code":-32042,"message":"required","data":{{"elicitations":[{params}]}}}}"#
        );
        let failure = McpUrlFailure {
            server: SERVER,
            session: self.session,
            request_id: McpRequestId::Integer(rpc),
            error: McpRpcError::from_bytes(raw.as_bytes(), &Limits::default()).unwrap(),
            origin: None,
            labels: Default::default(),
            deadline_ms,
        };
        let ids = self
            .store
            .record_mcp_url_required_error(&self.owner, failure, 10, 4)
            .await?;
        assert_eq!(ids.len(), 1);
        Ok(ids[0])
    }

    async fn submit(
        &self,
        id: Digest,
        request_digest: Digest,
        key: &str,
        action: &str,
        now: i64,
    ) -> Result<Digest, StoreError> {
        self.advance(now);
        let result = JsonDocument::new(
            format!(r#"{{"action":"{action}"}}"#).as_bytes(),
            &Limits::default(),
        )
        .unwrap();
        let address = McpUrlAddress {
            server: SERVER,
            session: self.session,
            interaction_id: id,
        };
        let submission = McpUrlSubmission {
            responder: self.owner.host(),
            request_digest,
            idempotency_key: key,
            result,
            labels: Default::default(),
        };
        self.store
            .submit_mcp_url_consent(&self.owner, address, submission, now)
            .await
    }

    async fn inspect(&self, id: Digest) -> McpStoredUrlInteraction {
        self.store
            .mcp_url_interaction(&self.owner, SERVER, self.session, id)
            .await
            .unwrap()
    }
}

#[actix::test]
async fn only_the_exact_saved_consent_can_be_retrieved_after_the_epoch_closes() {
    for f in [Fixture::new().await, Fixture::portable().await] {
        let id = receipts(&f).await;
        let stored = f.inspect(id).await;
        assert_eq!(stored.consent, McpUrlConsent::Accepted);
        assert_eq!(stored.completed_ms, None);
    }
}

async fn receipts(f: &Fixture) -> Digest {
    let id = f.require(50).await.unwrap();
    let digest = f.inspect(id).await.request.params().digest();
    assert_eq!(
        f.submit(id, digest, "", "accept", 11).await,
        Err(StoreError::Invalid)
    );
    assert_eq!(
        f.submit(id, SERVER, "key", "accept", 12).await,
        Err(StoreError::IdempotencyConflict)
    );
    assert_eq!(f.inspect(id).await.consent, McpUrlConsent::Pending);
    let saved = f.submit(id, digest, "key", "accept", 49).await.unwrap();
    f.advance(50);
    f.store
        .close_mcp_epoch(&f.owner, f.session, 50)
        .await
        .unwrap();
    assert_eq!(
        f.submit(id, digest, "key", "accept", 51).await.unwrap(),
        saved
    );
    for (request, action) in [(SERVER, "accept"), (digest, "decline")] {
        assert_eq!(
            f.submit(id, request, "key", action, 52).await,
            Err(StoreError::IdempotencyConflict)
        );
    }
    id
}

#[actix::test]
async fn deadline_prevents_both_new_requirements_and_new_consent() {
    deadlines(Fixture::new().await).await;
    deadlines(Fixture::portable().await).await;
}

async fn deadlines(f: Fixture) {
    let expired = Err(StoreError::Deadline(FailureCode::Timeout));
    assert_eq!(f.require(10).await, Err(StoreError::Invalid));
    // Advance durable owner time past the submitting worker's observation.
    f.advance(15);
    f.store.open_mcp_epoch(&f.owner, SERVER, 15).await.unwrap();
    assert_eq!(f.require(15).await, expired);
    let id = f.require(20).await.unwrap();
    let digest = f.inspect(id).await.request.params().digest();
    assert_eq!(f.submit(id, digest, "key", "accept", 20).await, expired);
    assert_eq!(f.inspect(id).await.consent, McpUrlConsent::Pending);
}

#[actix::test]
async fn a_callback_is_bound_to_the_original_method_and_live_session() {
    callbacks(Fixture::new().await).await;
    callbacks(Fixture::portable().await).await;
}

async fn callbacks(f: Fixture) {
    let other = f
        .store
        .open_mcp_epoch(&f.owner, SERVER, 3)
        .await
        .unwrap()
        .id;
    for (rpc, method, params) in [(1, "roots/list", "{}"), (2, "elicitation/create", PARAMS)] {
        let raw =
            format!(r#"{{"jsonrpc":"2.0","id":{rpc},"method":"{method}","params":{params}}}"#);
        let ingress = McpInteractionIngress {
            session: f.session,
            request: raw.into_bytes(),
            labels: Default::default(),
            deadline_ms: 100,
            now_ms: 5,
            maximum_records: 8,
        };
        let record = f
            .store
            .receive_mcp_interaction(&f.owner, ingress)
            .await
            .unwrap();
        let track = |session| {
            f.store.track_mcp_url_callback(
                &f.owner,
                McpUrlCallback {
                    server: SERVER,
                    session,
                    callback: record.id,
                },
                5,
                8,
            )
        };
        assert_eq!(track(other).await, Err(StoreError::Fenced));
        let result = track(f.session).await;
        if rpc == 1 {
            assert_eq!(result, Err(StoreError::Invalid));
            continue;
        }
        let id = result.unwrap();
        assert_eq!(track(f.session).await.unwrap(), id);
        let saved = f.inspect(id).await;
        let params = saved.request.params().digest();
        assert_eq!(
            f.submit(id, params, "direct", "accept", 5).await,
            Err(StoreError::Invalid)
        );
        assert_eq!(saved.callback_id, Some(record.id));
        f.store
            .begin_mcp_work(&f.owner, record.id, 5, 8, 1)
            .await
            .unwrap();
        assert_eq!(saved.consent, McpUrlConsent::Pending);
        assert_eq!(
            saved.request.params().digest(),
            JsonDocument::new(PARAMS.as_bytes(), &Limits::default())
                .unwrap()
                .digest()
        );
        consent(&f, id, params, record.request_digest).await;
    }
}

#[tokio::test]
async fn concurrent_completion_cannot_supply_consent_or_rewrite_an_error() {
    let f = Fixture::portable().await;
    let id = f.require(30).await.unwrap();
    let read = || {
        f.store
            .mcp_url_required_error(&f.owner, SERVER, f.session, McpRequestId::Integer(1))
    };
    let original = read().await.unwrap();
    f.advance(31);
    let complete = |key| {
        f.store
            .complete_mcp_url_interaction(&f.owner, SERVER, f.session, key, 31)
    };
    assert!(matches!(complete("unknown").await.unwrap(), Ignored));
    let (a, b) = tokio::join!(complete("visit"), complete("visit"));
    use McpUrlCompletion::{Ignored, Recorded};
    assert!(
        matches!((a.unwrap(),b.unwrap()),(Recorded{interaction_id},Ignored)|(Ignored,Recorded{interaction_id}) if interaction_id==id)
    );
    let saved = f.inspect(id).await;
    assert_eq!(saved.completed_ms, Some(31));
    assert_eq!(saved.consent, McpUrlConsent::Pending);
    let current = read().await.unwrap();
    assert_eq!(current.error.as_bytes(), original.error.as_bytes());
    assert_eq!(current.interactions, [id]);
    let journal = f.store.mcp_journal(&f.owner, 0, 32).await.unwrap();
    assert_eq!(
        journal
            .iter()
            .filter(|e| e.kind == "url_interaction_completed")
            .count(),
        1
    );
}

#[actix::test]
async fn required_error_reads_verify_original_bytes_typed_rpc_identity_and_ordered_links() {
    let f = Fixture::new().await;
    let id = f.require(100).await.unwrap();
    let read = || {
        f.store
            .mcp_url_required_error(&f.owner, SERVER, f.session, McpRequestId::Integer(1))
    };
    let sql = |query: &'static str| f.store.connection.call(move |db| db.execute_batch(query));
    sql(
        "CREATE TEMP TABLE saved_error AS SELECT * FROM mcp_url_required_errors;
         CREATE TEMP TABLE saved_link AS SELECT * FROM mcp_url_required_links",
    )
    .await
    .unwrap();
    for changed in [
        "UPDATE mcp_url_required_errors SET error_digest='wrong'",
        "UPDATE mcp_url_required_errors SET request_id=x'6131'",
        "UPDATE mcp_url_required_links SET ordinal=1",
        "DELETE FROM mcp_url_required_links",
    ] {
        sql(changed).await.unwrap();
        assert!(
            matches!(read().await, Err(StoreError::Corrupt)),
            "{changed}"
        );
        sql(
            "DELETE FROM mcp_url_required_links; DELETE FROM mcp_url_required_errors;
             INSERT INTO mcp_url_required_errors SELECT * FROM saved_error;
             INSERT INTO mcp_url_required_links SELECT * FROM saved_link",
        )
        .await
        .unwrap();
        assert_eq!(read().await.unwrap().interactions, [id]);
    }
}
