//! Durable host receipt and initial run publication transactions.
mod portable;
mod publication;
use super::*;
use crate::{identity::ArtifactId, records::ManifestEntry, run::PreparedRun};
use publication::Publication;
use std::sync::Arc;

pub(crate) struct HostRequest {
    pub principal: String,
    pub method: String,
    pub target: String,
    pub key: String,
    pub digest: Digest,
}

pub(crate) struct InitialLease {
    pub owner: String,
    pub duration: i64,
    pub input_budget: usize,
    pub accepted: tokio::sync::oneshot::Sender<(RunLease, InitialInputs)>,
}

#[derive(Default)]
pub(crate) struct InitialInputs {
    pub values:
        std::collections::BTreeMap<ArtifactId, (crate::artifact::ArtifactMetadata, Vec<u8>)>,
    pub bytes: usize,
}

pub(crate) enum AdmissionTime {
    Relative(i64),
    Absolute {
        not_after_ms: i64,
        observed: i64,
        clock: Arc<dyn crate::clock::CoordinatorClock>,
    },
}

pub(crate) struct RunIdBlock {
    namespace: String,
    remaining: std::ops::RangeInclusive<i64>,
}

impl RunIdBlock {
    fn allocate(db: &mut rusqlite::Connection) -> Result<Self, StoreError> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (namespace, previous) = tx.query_row(
            "SELECT namespace,next_run FROM runtime_identity WHERE singleton=1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )?;
        Self::validate(&namespace, previous)?;
        let next = previous.checked_add(1).ok_or(StoreError::Invalid)?;
        let end = previous.saturating_add(64);
        tx.execute(
            "UPDATE runtime_identity SET next_run=?1 WHERE singleton=1",
            [end],
        )?;
        tx.commit()?;
        Ok(RunIdBlock {
            namespace,
            remaining: next..=end,
        })
    }

    fn validate(namespace: &str, previous: i64) -> Result<(), StoreError> {
        if namespace.len() != 32
            || !namespace
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || previous < 0
        {
            return Err(StoreError::Corrupt);
        }
        Ok(())
    }
}

impl SqliteStore {
    fn check_home(&self, request: &HostRequest) -> Result<(), StoreError> {
        request.check(&self.config.limits)?;
        if let Some(expected) = self.execution_key
            && expected
                != execution_key(
                    &request.principal,
                    &request.target,
                    &request.key,
                    &self.config.limits,
                )?
        {
            return Err(StoreError::IdempotencyConflict);
        }
        Ok(())
    }

    pub(crate) async fn coordinator_time(&self, observed: i64) -> Result<i64, StoreError> {
        timestamp(observed)?;
        if let Some(p) = self.partition()? {
            return Ok(observed.max(p.storage.authority().coordinates().await?.2));
        }
        self.connection
            .read(move |db| observed_time(db, observed))
            .await
            .map_err(StoreError::from_worker)
    }

    pub(crate) async fn reserve_run_id(&self) -> Result<RunId, StoreError> {
        if let Some(p) = self.partition()? {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).map_err(|_| StoreError::Closed)?;
            return RunId::new(
                format!(
                    "run:{}:{}",
                    p.storage.authority().namespace(),
                    &Digest::from_bytes(bytes).to_string()[7..]
                ),
                &self.config.limits,
            )
            .map_err(StoreError::invalid);
        }
        let mut block = self.run_ids.lock().await;
        if block
            .as_ref()
            .is_none_or(|block| block.remaining.is_empty())
        {
            *block = Some(
                self.connection
                    .call(RunIdBlock::allocate)
                    .await
                    .map_err(StoreError::from_worker)?,
            );
        }
        let block = block.as_mut().ok_or(StoreError::Corrupt)?;
        let next = block.remaining.next().ok_or(StoreError::Corrupt)?;
        RunId::new(
            format!("run:{}:{next}", block.namespace),
            &self.config.limits,
        )
        .map_err(StoreError::invalid)
    }

    pub(crate) async fn host_receipt(
        &self,
        request: &HostRequest,
        observed: i64,
    ) -> Result<Option<RunId>, StoreError> {
        self.check_home(request)?;
        if let Some(p) = self.partition()? {
            return p
                .storage
                .start_receipt(request, self.coordinator_time(observed).await?, false)
                .await;
        }
        let request = request.owned();
        let limits = self.config.limits.clone();
        let single = self.execution_key.is_some();
        self.connection
            .read(move |db| -> Result<Option<RunId>, StoreError> {
                let tx = db.transaction()?;
                let now = observed_time(&tx, observed)?;
                let receipt = receipt(&tx, &request, now, &limits, single)?;
                tx.commit()?;
                Ok(receipt)
            })
            .await
            .map_err(StoreError::from_worker)
    }

    pub(crate) async fn initialize_run(
        &self,
        prepared: PreparedRun,
        request: HostRequest,
        time: AdmissionTime,
        retention: i64,
    ) -> Result<RunId, StoreError> {
        self.initialize_scheduled(prepared, request, time, retention, None)
            .await
    }

    pub(crate) async fn initialize_scheduled(
        &self,
        mut prepared: PreparedRun,
        request: HostRequest,
        time: AdmissionTime,
        retention: i64,
        slot: Option<InitialLease>,
    ) -> Result<RunId, StoreError> {
        self.check_home(&request)?;
        let limits = self.config.limits.clone();
        artifacts::prepare_blobs(&mut prepared.artifacts, &limits)?;
        let publication = Publication {
            prepared,
            request,
            limits,
            retention,
        };
        if let Some(p) = self.partition()? {
            return publication.portable(self, p, time, slot).await;
        }
        let single = self.execution_key.is_some();
        self.connection
            .call(move |db| publication.apply(db, time, single))
            .await
            .map_err(StoreError::from_worker)
    }
}

pub(super) fn execution_key(
    principal: &str,
    target: &str,
    key: &str,
    limits: &Limits,
) -> Result<Digest, StoreError> {
    if key.is_empty() {
        return Err(StoreError::Invalid);
    }
    crate::identity::hash(
        "execution_file",
        &[
            &Value::Text(principal.into()),
            &Value::Text("start_run".into()),
            &Value::Text(target.into()),
            &Value::Text(key.into()),
        ],
        limits,
    )
    .map_err(StoreError::invalid)
}

impl HostRequest {
    fn owned(&self) -> Self {
        Self {
            principal: self.principal.clone(),
            method: self.method.clone(),
            target: self.target.clone(),
            key: self.key.clone(),
            digest: self.digest,
        }
    }

    pub(crate) fn check(&self, limits: &Limits) -> Result<(), StoreError> {
        let mut accounting = htlk_executable::record_accounting::RecordAccounting::new(limits)?;
        accounting.collection(5, 0).map_err(StoreError::invalid)?;
        for text in [
            &self.principal,
            &self.method,
            &self.target,
            &self.key,
            &self.digest.to_string(),
        ] {
            accounting.text(text, 1).map_err(StoreError::invalid)?;
        }
        if self.key.is_empty() {
            return Err(StoreError::Invalid);
        }
        Ok(())
    }
}

pub(super) fn observed_time(db: &rusqlite::Connection, observed: i64) -> Result<i64, StoreError> {
    timestamp(observed)?;
    let (watermark, committed): (i64, i64) = db.query_row(
        "SELECT last_time_ms,(SELECT coalesce(max(last_time_ms),0) FROM runs) FROM runtime_identity WHERE singleton=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(observed.max(watermark).max(committed))
}

fn receipt(
    tx: &rusqlite::Transaction<'_>,
    request: &HostRequest,
    now: i64,
    limits: &Limits,
    refuse_reuse: bool,
) -> Result<Option<RunId>, StoreError> {
    let old=tx.query_row("SELECT request_digest,run_id,expires_at_ms FROM host_receipts WHERE principal=?1 AND method=?2 AND target=?3 AND idempotency_key=?4",params![request.principal,request.method,request.target,request.key],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?))).optional()?;
    let Some((digest, run, expiry)) = old else {
        return Ok(None);
    };
    if now >= expiry && !refuse_reuse {
        return Ok(None);
    }
    if digest != request.digest.to_string() {
        return Err(StoreError::IdempotencyConflict);
    }
    if now >= expiry {
        return Err(StoreError::Expired);
    }
    Ok(Some(RunId::new(run, limits).map_err(StoreError::corrupt)?))
}

#[cfg(all(test, feature = "sqlite"))]
mod tests {
    mod directory;
    use super::*;
    use crate::records::InputManifest;
    use htlk_executable::PortTable;

    async fn setup() -> (SqliteStore, PreparedRun, HostRequest) {
        let store = SqliteStore::in_memory(StoreConfig::default())
            .await
            .unwrap();
        prepare(store).await
    }

    async fn prepare(store: Store) -> (Store, PreparedRun, HostRequest) {
        let (admitted, bytes) = registration::tests::executable();
        store
            .store_graph(&admitted, &bytes, &Value::Null)
            .await
            .unwrap();
        let run = store.reserve_run_id().await.unwrap();
        let request = HostRequest {
            principal: "host".into(),
            method: "start_run".into(),
            target: admitted.fingerprint().to_string(),
            key: "request".into(),
            digest: Digest::from_bytes([7; 32]),
        };
        let prepared = PreparedRun {
            audit_retention_ms: 1000,
            run_id: run,
            fingerprint: admitted.fingerprint(),
            definition: admitted.document().fields().root_scope,
            principal: "host".into(),
            inputs: InputManifest::freeze(
                &PortTable::default(),
                vec![],
                crate::records::SecurityLabels::default(),
                &Limits::default(),
            )
            .unwrap(),
            artifacts: vec![],
            failure: None,
            run_limits: admitted.policy().fields().defaults.clone(),
            scope_limits: admitted.policy().fields().defaults.clone(),
            requested_limits: Default::default(),
            limits: Limits::default(),
        };
        (store, prepared, request)
    }

    #[tokio::test]
    async fn only_relative_starts_may_reuse_an_expired_host_binding() {
        use std::sync::atomic::{AtomicI64, Ordering};
        struct At(AtomicI64);
        impl crate::clock::CoordinatorClock for At {
            fn now_ms(&self) -> Result<i64, crate::failure::RuntimeFailure> {
                Ok(self.0.load(Ordering::SeqCst))
            }
        }
        let clock = Arc::new(At(10.into()));
        let partition =
            crate::storage::PortableStore::ephemeral("starts", clock.clone(), Limits::default())
                .unwrap();
        let open =
            || Store::portable(partition.clone(), Default::default(), Default::default()).unwrap();
        let absolute = |now: i64, end| AdmissionTime::Absolute {
            clock: Arc::new(At(now.into())),
            observed: 0,
            not_after_ms: end,
        };
        let start = async |time| {
            let (store, run, request) = prepare(open()).await;
            store.initialize_run(run, request, time, 10).await
        };
        assert_eq!(
            start(absolute(10, 10)).await,
            Err(StoreError::Deadline(FailureCode::Timeout))
        );
        assert_eq!(partition.authority().watermark().await.unwrap().1, 0);
        let id = start(absolute(10, 100)).await.unwrap();
        assert_eq!(start(absolute(19, 19)).await.unwrap(), id);
        assert_eq!(start(absolute(20, 100)).await, Err(StoreError::Expired));
        assert_eq!(partition.authority().watermark().await.unwrap().1, 1);
        clock.0.store(20, Ordering::SeqCst);
        let replacement = start(AdmissionTime::Relative(20)).await.unwrap();
        assert_ne!(replacement, id);
        assert_eq!(partition.authority().watermark().await.unwrap().1, 2);
    }

    #[tokio::test]
    async fn admitted_context_yields_to_a_lease_from_another_handle() {
        let partition = crate::storage::PortableStore::ephemeral(
            "admitted",
            Arc::new(crate::clock::SystemClock),
            Limits::default(),
        )
        .unwrap();
        let open =
            || Store::portable(partition.clone(), Default::default(), Default::default()).unwrap();
        let (store, prepared, request) = prepare(open()).await;
        let now = crate::clock::CoordinatorClock::now_ms(&crate::clock::SystemClock).unwrap();
        let run = store
            .initialize_run(prepared, request, AdmissionTime::Relative(now), 60000)
            .await
            .unwrap();
        assert_eq!(store.run_header(&run).await.unwrap().owner, None);
        open()
            .acquire(&run, "other".into(), now, now + 60000)
            .await
            .unwrap();
        let header = store.run_header(&run).await.unwrap();
        assert_eq!(header.owner.as_deref(), Some("other"));
        assert_eq!(header.sequence, 3);
        assert!(matches!(
            store.acquire(&run, "stale".into(), now, now + 60000).await,
            Err(StoreError::Fenced)
        ));
    }

    #[tokio::test]
    async fn concurrent_portable_starts_bind_one_run_with_one_visible_initial_boundary() {
        let partition = crate::storage::PortableStore::ephemeral(
            "ns",
            Arc::new(crate::clock::SystemClock),
            Limits::default(),
        )
        .unwrap();
        let open = || {
            Store::portable(
                partition.clone(),
                StoreConfig::default(),
                StoreOptions::default(),
            )
            .unwrap()
        };
        let (a, first, r) = prepare(open()).await;
        let (b, second, _) = prepare(open()).await;
        let first_id = first.run_id.clone();
        let second_id = second.run_id.clone();
        assert_ne!(first_id, second_id);
        let now = a.coordinator_time(0).await.unwrap();
        let (x, y) = tokio::join!(
            a.initialize_run(first, r.owned(), AdmissionTime::Relative(now), 60000),
            b.initialize_run(second, r.owned(), AdmissionTime::Relative(now), 60000)
        );
        let run = x.unwrap();
        assert_eq!(y.unwrap(), run);
        let other = if run == first_id {
            second_id
        } else {
            first_id
        };
        assert!(matches!(
            partition.open(other, 1).await,
            Err(StoreError::Missing)
        ));
        let view = partition.open(run.clone(), 1).await.unwrap();
        assert_eq!(view.manifest().through, 2);
        assert_eq!(
            view.state().start_receipt().unwrap().request_digest,
            r.digest
        );
        assert_eq!(partition.authority().watermark().await.unwrap().1, 1);
        assert_eq!(open().host_receipt(&r, now).await.unwrap(), Some(run));
        let mut altered = r.owned();
        altered.digest = Digest::from_bytes([9; 32]);
        assert_eq!(
            a.host_receipt(&altered, now).await,
            Err(StoreError::IdempotencyConflict)
        );
        assert_eq!(b.host_receipt(&r, now + 60000).await.unwrap(), None);
    }

    #[test]
    fn failed_host_receipt_commit_rolls_back_run_scope_timers_and_all_notices() {
        actix::System::new().block_on(async{
            let (store,prepared,request)=setup().await;
            let run=prepared.run_id.clone();
            store.connection.call(|db|db.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON host_receipts BEGIN SELECT RAISE(ABORT,'injected'); END;")).await.unwrap();
            assert_eq!(store.initialize_run(prepared,request.owned(),AdmissionTime::Relative(1000),100).await,Err(StoreError::Database));
            assert_eq!(store.run_header(&run).await,Err(StoreError::Missing));
            assert!(store.pending_outbox(100).await.unwrap().is_empty());
            assert!(store.host_receipt(&request,1000).await.unwrap().is_none());
            let counts=store.connection.call(|db|->Result<_,StoreError>{Ok((db.query_row("SELECT count(*) FROM records",[],|r|r.get::<_,i64>(0))?,db.query_row("SELECT count(*) FROM journal",[],|r|r.get::<_,i64>(0))?))}).await.unwrap();
            assert_eq!(counts,(0,0));
        });
    }

    #[test]
    fn allocator_is_unique_and_clock_includes_known_committed_run_timestamps() {
        actix::System::new().block_on(async {
            let (store, prepared, request) = setup().await;
            let original = prepared.run_id.clone();
            store
                .initialize_run(prepared, request, AdmissionTime::Relative(1000), 100)
                .await
                .unwrap();
            let a = store.clone();
            let b = store.clone();
            let before = store.write_metrics();
            let a = actix::spawn(async move { a.reserve_run_id().await });
            let b = actix::spawn(async move { b.reserve_run_id().await });
            let a = a.await.unwrap().unwrap();
            let b = b.await.unwrap().unwrap();
            assert_ne!(a, b);
            assert_ne!(a, original);
            assert_ne!(b, original);
            assert_eq!(store.write_metrics(), before);
            assert_eq!(store.coordinator_time(2100).await.unwrap(), 2100);
            assert_eq!(store.write_metrics(), before);
            assert_eq!(store.coordinator_time(500).await.unwrap(), 1000);
            store
                .acquire(&original, "owner".into(), 2000, 3000)
                .await
                .unwrap();
            assert_eq!(store.coordinator_time(500).await.unwrap(), 2000);
        });
    }

    #[test]
    fn replay_initialization_matches_authority_root_and_host_retention_receipt() {
        actix::System::new().block_on(async {
            let (store, prepared, request) = setup().await;
            let expected = request.digest;
            let run = store
                .initialize_run(prepared, request, AdmissionTime::Relative(1000), 100)
                .await
                .unwrap();
            let events = store.journal(&run, 0, 100).await.unwrap();
            let mut replay = ReplayState::begin(&events[0], &Limits::default()).unwrap();
            replay.apply(&events[1], &Limits::default()).unwrap();
            assert_eq!(replay.header(), &store.run_header(&run).await.unwrap());
            let receipt = replay.start_receipt().unwrap();
            assert_eq!(receipt.request_digest, expected);
            assert_eq!(receipt.expires_at_ms, 1100);
            let key = RecordKey {
                family: RecordFamily::Scope,
                id: replay.header().root_scope.to_string(),
            };
            assert_eq!(
                replay.record(&key).unwrap(),
                &store.record(&run, &key).await.unwrap()
            );
            let mut invalid = events[1].clone();
            invalid.actor = "other".into();
            let mut replay = ReplayState::begin(&events[0], &Limits::default()).unwrap();
            assert_eq!(
                replay.apply(&invalid, &Limits::default()),
                Err(StoreError::Corrupt)
            );
        });
    }

    #[tokio::test]
    async fn exported_initialization_preserves_host_retry_identity_after_checkpoint_restore() {
        use crate::storage::{
            Blobs, MemoryBlobs,
            codec::{Checkpoint, Dependencies, export_journal},
        };
        let (store, prepared, request) = setup().await;
        let fp = prepared.fingerprint;
        let run = store
            .initialize_run(
                prepared,
                request.owned(),
                AdmissionTime::Relative(1000),
                100,
            )
            .await
            .unwrap();
        let lease = store
            .acquire(&run, "worker".into(), 1010, 2000)
            .await
            .unwrap();
        store.renew(&lease, 1020, 3000).await.unwrap();
        let header = store.run_header(&run).await.unwrap();
        store
            .park_run(&lease, 1030, header.sequence, 1500, false)
            .await
            .unwrap();
        let pin = store.open_inspection_snapshot(&run, None).await.unwrap();
        let blobs = Blobs::new("archive", Arc::new(MemoryBlobs::default()), 65536).unwrap();
        let manifest = export_journal(&store, &pin, &blobs).await.unwrap();
        let codec =
            Checkpoint::new(&manifest.stream, &blobs, &store.config().limits, 1, 32).unwrap();
        let state = codec.replay(&manifest, 8).await.unwrap();
        let mut deps = Dependencies::default();
        deps.origins.insert(
            fp,
            blobs
                .put(store.graph_bytes(fp).await.unwrap())
                .await
                .unwrap(),
        );
        let root = codec.write(&state, manifest.segment, &deps).await.unwrap();
        let recovered = codec.restore(root).await.unwrap().state;
        assert_eq!(recovered.header(), pin.header());
        assert_eq!(recovered.eligible_at_ms(), 1500);
        let receipt = recovered.start_receipt().unwrap();
        assert_eq!(receipt.principal, request.principal);
        assert_eq!(receipt.fingerprint, fp);
        assert_eq!(receipt.idempotency_key, request.key);
        assert_eq!(receipt.request_digest, request.digest);
        for t in [1099, 1100] {
            assert_eq!(
                store.host_receipt(&request, t).await.unwrap().is_some(),
                t < receipt.expires_at_ms
            );
        }
    }
}
