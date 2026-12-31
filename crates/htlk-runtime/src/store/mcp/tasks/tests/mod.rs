use super::*;
mod cancellation;
mod controls;
mod limits;
mod receiver;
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

struct Fixture {
    store: SqliteStore,
    owner: McpOwner,
    source: McpReceiverSession,
    time: Arc<Time>,
}

impl Fixture {
    async fn new() -> Self {
        let store = SqliteStore::in_memory(Default::default()).await.unwrap();
        Self::bind(store, Arc::default()).await
    }

    async fn portable() -> Self {
        let time = Arc::new(Time(AtomicI64::new(10)));
        let storage =
            crate::storage::PortableStore::ephemeral("receiver", time.clone(), Default::default())
                .unwrap();
        let store = Store::portable(storage, Default::default(), Default::default()).unwrap();
        Self::bind(store, time).await
    }

    fn advance(&self, now: i64) {
        self.time.0.fetch_max(now, Ordering::SeqCst);
    }

    async fn bind(store: Store, time: Arc<Time>) -> Self {
        let actor = HostContext::new("receiver".into(), &Limits::default()).unwrap();
        let owner = store
            .acquire_mcp_owner(&actor, "tasks", 1, 1000)
            .await
            .unwrap();
        let server = Digest::from_bytes([9; 32]);
        let session = store.open_mcp_epoch(&owner, server, 2).await.unwrap().id;
        Self {
            time,
            store,
            owner,
            source: McpReceiverSession { server, session },
        }
    }

    async fn receive(&self, id: i64, method: &str) -> Digest {
        self.until(id, method, 900).await
    }

    async fn until(&self, id: i64, method: &str, deadline_ms: i64) -> Digest {
        let request = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{"message":"Continue?","requestedSchema":{{"type":"object","properties":{{}}}},"task":{{}}}}}}"#
        );
        let ingress = McpInteractionIngress {
            session: self.source.session,
            request: request.into_bytes(),
            labels: Default::default(),
            deadline_ms,
            now_ms: 10,
            maximum_records: 8,
        };
        self.store
            .receive_mcp_interaction(&self.owner, ingress)
            .await
            .unwrap()
            .id
    }

    async fn create(&self, id: Digest) -> Result<McpReceivedTask, StoreError> {
        self.create_with_capacity(id, 2).await
    }

    async fn create_with_capacity(
        &self,
        id: Digest,
        count: usize,
    ) -> Result<McpReceivedTask, StoreError> {
        let timing = McpReceivedTaskTiming {
            default_ttl_ms: 100,
            maximum_ttl_ms: 500,
            poll_interval_ms: 10,
        };
        let bytes = self.store.config.limits.max_document_bytes / 8 + 256;
        let budget =
            McpReceivedTaskLimits::new(count, count, timing, bytes, count * (bytes + 1024))?;
        self.store
            .create_mcp_received_task(&self.owner, self.source, id, 10, budget)
            .await
    }

    async fn task(&self, id: i64) -> McpReceivedTask {
        self.create(self.receive(id, "elicitation/create").await)
            .await
            .unwrap()
    }
}

#[actix::test]
async fn rejected_augmentation_does_not_reserve_a_task_slot() {
    augmentation(Fixture::new().await).await;
    augmentation(Fixture::portable().await).await;
}

async fn augmentation(mut f: Fixture) {
    let roots = f.receive(1, "roots/list").await;
    assert!(matches!(f.create(roots).await, Err(StoreError::Invalid)));
    let id = f.receive(2, "elicitation/create").await;
    let depth = f.store.config.limits.max_depth;
    f.store.config.limits.max_depth = 3;
    assert!(matches!(f.create(id).await, Err(StoreError::Invalid)));
    f.store.config.limits.max_depth = depth;
    let first = f.create(id).await.unwrap();
    let second = f.task(3).await;
    assert_ne!(first.task_id(), second.task_id());
    assert_eq!(first.task_id(), f.create(id).await.unwrap().task_id());
}

#[test]
fn receiver_timestamps_preserve_milliseconds_and_gregorian_boundaries() {
    for (ms, expected) in [
        (0, "1970-01-01T00:00:00.000Z"),
        (951_782_400_001, "2000-02-29T00:00:00.001Z"),
        (4_107_542_400_000, "2100-03-01T00:00:00.000Z"),
        (253_402_300_799_999, "9999-12-31T23:59:59.999Z"),
    ] {
        assert_eq!(protocol_time(ms).unwrap(), expected);
    }
    for ms in [-1, 253_402_300_800_000] {
        assert_eq!(protocol_time(ms), Err(StoreError::Invalid));
    }
}
