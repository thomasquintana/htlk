//! Verified immutable preparation followed by fenced reference publication.
use super::{
    Blobs, Durability,
    authority::{
        Change, Domain, ExecutionAuthority, Head, Key, Ownership, Publication, Receipt, Request,
    },
    codec::{Batch, Checkpoint, Index, IndexKey, Manifest, Segment, Stream, require},
};
use crate::{
    identity::RunId,
    store::{ReplayState, StoreError},
};
use htlk_executable::{
    cbor::{Limits, Value},
    digest::{Digest, hash_bytes},
};
use std::{collections::BTreeMap, time::Instant};

mod checkpoint;
mod collection;
pub use checkpoint::CheckpointPolicy;
mod handoff;
mod inspection;
pub(crate) use handoff::Barrier;
mod late;
mod references;
mod registration;
mod retention;
mod staging;
pub(super) use staging::Stage;
mod start;
#[cfg(test)]
pub(super) mod tests;
mod validation;
use validation::Validation;
type Result<T> = std::result::Result<T, StoreError>;

/// Application-selected admission window, independently checked at publication.
#[derive(Clone, Copy, Default)]
pub struct PublicationWindow {
    /// Exclusive coordinator timestamp.
    pub deadline_ms: Option<i64>,
    /// Exclusive local processing deadline.
    pub processing: Option<Instant>,
}

/// Durable portable bytes and their unique coordination partition.
#[derive(Clone)]
pub struct PortableStore {
    authority: ExecutionAuthority,
    blobs: Blobs,
    limits: Limits,
    checkpoints: CheckpointPolicy,
    inspection: std::sync::Arc<inspection::Recent>,
    published: std::sync::Arc<staging::Published>,
}

/// A verified committed context, bound to its originating authority. Consumed
/// during publication so a rejected speculative successor cannot be reused.
#[derive(Clone)]
pub struct RunView {
    store: PortableStore,
    head: Head,
    manifest: Manifest,
    state: ReplayState,
}

impl RunView {
    /// Upgrade the exact read-only lease predicate into one fenced run write
    /// in the same publication as its owner journal. All dependencies are
    /// uploaded before either head can become visible.
    pub(crate) async fn couple(
        self,
        staged: &PortableStore,
        entry: crate::store::JournalEntry,
        mut owner: Publication,
    ) -> Result<Publication> {
        let batch = Batch {
            id: owner.request.id.to_string(),
            entries: vec![entry],
        };
        let window = PublicationWindow {
            deadline_ms: owner.deadline_ms,
            processing: owner.processing,
        };
        let stream = self.manifest.stream.clone();
        let mut run = staged
            .prepare(
                stream,
                Some((self.head, self.manifest, self.state)),
                batch,
                window,
            )
            .await?;
        let check = owner.changes.remove(&run.key).ok_or(StoreError::Invalid)?;
        require(check.expected == Some(self.head) && check.object == self.head.object)?;
        require(
            matches!((check.ownership,run.ownership),(Ownership::Verify(a),Ownership::Held(b)) if a==b),
        )?;
        let object = run.seal(staged, Some(&owner), false).await?;
        run.combine(owner, object)
    }

    pub(crate) fn head(&self) -> Head {
        self.head
    }

    /// Exact pinned history.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Accepted decision state, never a live grant.
    pub fn state(&self) -> &ReplayState {
        &self.state
    }

    /// Validate against this committed state, upload, and compare the exact
    /// predecessor again at publication. On failure reacquire a fresh view.
    ///
    /// # Errors
    /// Invalid revisions, fences, deadlines, references or uncertain durability.
    pub async fn append(self, batch: Batch, window: PublicationWindow) -> Result<(Self, Receipt)> {
        self.commit(batch, window, Barrier::Automatic).await
    }

    /// Require a checkpoint at the end of this batch, in the very same publication.
    ///
    /// # Errors
    /// As for [`Self::append`], including failure to prepare a complete snapshot.
    pub async fn append_checkpoint(
        self,
        batch: Batch,
        window: PublicationWindow,
    ) -> Result<(Self, Receipt)> {
        self.commit(batch, window, Barrier::Checkpoint).await
    }

    pub(crate) async fn commit(
        self,
        batch: Batch,
        window: PublicationWindow,
        barrier: Barrier,
    ) -> Result<(Self, Receipt)> {
        self.check_handoff(barrier).await?;
        let stream = self.manifest.stream.clone();
        self.store
            .publish(
                stream,
                Some((self.head, self.manifest, self.state)),
                batch,
                window,
                barrier,
            )
            .await
    }
}

impl PortableStore {
    pub(crate) fn joint_publication(&self) -> bool {
        self.blobs.provider.shares_log(&self.authority)
    }

    pub(crate) fn authority(&self) -> &ExecutionAuthority {
        &self.authority
    }

    pub(crate) fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Bind a durable provider to an authority. Ephemeral providers are accepted
    /// only by the explicit test constructor.
    ///
    /// # Errors
    /// Rejects namespace mismatch or insufficient persistence.
    pub fn new(authority: ExecutionAuthority, blobs: Blobs, limits: Limits) -> Result<Self> {
        if blobs.durability() != Durability::Durable || !authority.durable {
            return Err(StoreError::Invalid);
        }
        Self::bind(authority, blobs, limits)
    }

    fn bind(authority: ExecutionAuthority, blobs: Blobs, limits: Limits) -> Result<Self> {
        if *blobs.namespace != *authority.namespace() {
            return Err(StoreError::Invalid);
        }
        Ok(Self {
            authority,
            blobs,
            limits,
            checkpoints: CheckpointPolicy::default(),
            inspection: Default::default(),
            published: Default::default(),
        })
    }

    /// Isolated nonpersistent storage for conformance testing.
    ///
    /// # Errors
    /// Invalid namespace or budgets.
    pub fn ephemeral(
        namespace: &str,
        clock: std::sync::Arc<dyn crate::clock::CoordinatorClock>,
        limits: Limits,
    ) -> Result<Self> {
        let authority = ExecutionAuthority::ephemeral(namespace, clock)?;
        let blobs = Blobs::new(
            namespace,
            std::sync::Arc::new(super::MemoryBlobs::default()),
            limits.max_document_bytes,
        )?;
        Self::bind(authority, blobs, limits)
    }

    /// Object writer for verified immutable dependencies.
    pub fn blobs(&self) -> &Blobs {
        &self.blobs
    }

    fn stream(&self, run: RunId) -> Stream {
        Stream {
            namespace: self.authority.namespace().into(),
            run,
        }
    }

    /// Start an unowned run with its complete creation batch.
    ///
    /// # Errors
    /// Rejects malformed creation or conflicts with a previous run.
    pub async fn create(
        &self,
        run: RunId,
        batch: Batch,
        window: PublicationWindow,
    ) -> Result<(RunView, Receipt)> {
        require(batch.entries.len() <= 2)?;
        self.admit(run, batch, window).await
    }

    pub(crate) async fn admit(
        &self,
        run: RunId,
        batch: Batch,
        window: PublicationWindow,
    ) -> Result<(RunView, Receipt)> {
        self.publish(self.stream(run), None, batch, window, Barrier::Automatic)
            .await
    }

    /// Read an authoritative head and recover its exact state, without claiming
    /// the lease or dispatching. Limits bound the committed suffix to replay.
    ///
    /// # Errors
    /// Missing or incompatible history, damaged state or resource limits.
    pub async fn open(&self, run: RunId, max_segments: usize) -> Result<RunView> {
        let head = self.current(&run).await?;
        self.open_at(run, head, max_segments).await
    }

    pub(crate) async fn open_at(
        &self,
        run: RunId,
        head: Head,
        max_segments: usize,
    ) -> Result<RunView> {
        let stream = self.stream(run);
        let manifest = self.load(&stream, head).await?;
        let state = self.restore(&manifest, max_segments).await?;
        validation::verify_owner(head, &state)?;
        Ok(RunView {
            store: self.clone(),
            head,
            manifest,
            state,
        })
    }

    fn run_key(&self, stream: &Stream) -> Result<Key> {
        Key::new(
            Domain::Run,
            &Value::Text(stream.run.to_string()),
            &self.limits,
        )
    }

    pub(crate) async fn current(&self, run: &RunId) -> Result<Head> {
        let key = self.run_key(&self.stream(run.clone()))?;
        self.authority.head(key).await?.ok_or(StoreError::Missing)
    }

    pub(crate) async fn identify(&self, key: Key, head: Head) -> Result<Manifest> {
        let data = self.blobs.get(head.object, None).await?;
        let value = htlk_executable::cbor::decode(&data, &self.limits)?;
        let Some(Value::Text(id)) = super::codec::list(&value)?.get(3) else {
            return Err(StoreError::Corrupt);
        };
        let stream =
            self.stream(RunId::new(id.clone(), &self.limits).map_err(|_| StoreError::Corrupt)?);
        require(self.run_key(&stream)? == key)?;
        let manifest = Manifest::decode(&stream, &data, &self.limits)?;
        require(manifest.generation == head.generation)?;
        Ok(manifest)
    }

    pub(crate) async fn journal(
        &self,
        run: &RunId,
        after: i64,
        through: i64,
        size: usize,
    ) -> Result<Vec<crate::store::JournalEntry>> {
        let stream = self.stream(run.clone());
        let manifest = self.load(&stream, self.current(run).await?).await?;
        let through = through.min(manifest.through);
        if after >= through {
            return Ok(Vec::new());
        }
        let index = Index::new(&stream, &self.blobs, &self.limits, 64, 32)?;
        let segment = index.journal_segment(manifest.index, after + 1).await?;
        Ok(segment
            .batches
            .into_iter()
            .flat_map(|b| b.entries)
            .filter(|e| e.sequence > after && e.sequence <= through)
            .take(size)
            .collect())
    }

    async fn load(&self, stream: &Stream, head: Head) -> Result<Manifest> {
        let bytes = self.blobs.get(head.object, None).await?;
        let manifest = Manifest::decode(stream, &bytes, &self.limits)?;
        require(manifest.generation == head.generation)?;
        Ok(manifest)
    }

    async fn publish(
        &self,
        stream: Stream,
        base: Option<(Head, Manifest, ReplayState)>,
        batch: Batch,
        window: PublicationWindow,
        barrier: Barrier,
    ) -> Result<(RunView, Receipt)> {
        let staged = self.stage().await?;
        let mut prepared = staged.prepare(stream, base, batch, window).await?;
        prepared.check_expiry(barrier)?;
        let object = prepared.seal(&staged, None, barrier.force()).await?;
        if matches!(barrier, Barrier::Suspend) {
            prepared.suspend(self, object)?;
        }
        prepared.accept(&staged, object).await
    }

    async fn prepare(
        &self,
        stream: Stream,
        base: Option<(Head, Manifest, ReplayState)>,
        batch: Batch,
        window: PublicationWindow,
    ) -> Result<Prepared> {
        let previous = base.as_ref().map(|(_, m, _)| m.segment);
        let segment = Segment {
            stream,
            previous,
            batches: vec![batch],
        };
        let data = segment.encode(&self.limits)?;
        let mut prepared = Prepared::new(self, &segment, hash_bytes(&data), base, window)?;
        if prepared.expected.is_none() && prepared.state.start_receipt().is_some() {
            prepared.bind_start(self).await?;
        }
        self.blobs.stage_dependency(data).await?;
        prepared.index(self, &segment).await?;
        Ok(prepared)
    }
}

struct Prepared {
    manifest: Manifest,
    state: ReplayState,
    proposal: Publication,
    key: Key,
    expected: Option<Head>,
    ownership: Ownership,
}

impl Prepared {
    fn new(
        store: &PortableStore,
        segment: &Segment,
        id: Digest,
        base: Option<(Head, Manifest, ReplayState)>,
        window: PublicationWindow,
    ) -> Result<Self> {
        let key = store.run_key(&segment.stream)?;
        let batch = &segment.batches[0];
        let request = request(key, &batch.id, id, &store.limits)?;
        let (expected, prior, state) = match base {
            Some((head, m, state)) => (Some(head), Some(m), Some(state)),
            None => (None, None, None),
        };
        let claim_start = expected.is_none() && store.joint_publication();
        let validation = Validation::apply(state, batch, &store.limits, window, claim_start)?;
        let state = validation.state;
        let header = state.header();
        let manifest = Manifest {
            stream: segment.stream.clone(),
            generation: expected
                .map_or(0, |h| h.generation)
                .checked_add(1)
                .ok_or(StoreError::Invalid)?,
            previous: expected.map(|h| h.object),
            fingerprint: header.fingerprint,
            root: header.root_scope,
            status: header.status,
            timestamp_ms: header.last_time_ms,
            through: header.sequence,
            segment: id,
            checkpoint: prior.as_ref().and_then(|m| m.checkpoint),
            index: prior.map_or(id, |m| m.index),
        };
        let proposal = Publication {
            request,
            observed_ms: header.last_time_ms,
            deadline_ms: validation.window.deadline_ms,
            processing: validation.window.processing,
            changes: BTreeMap::new(),
        };
        Ok(Self {
            manifest,
            state,
            proposal,
            key,
            expected,
            ownership: validation::waking(expected, validation.ownership),
        })
    }

    async fn index(&mut self, store: &PortableStore, segment: &Segment) -> Result<()> {
        let stream = &segment.stream;
        let index = Index::new(stream, &store.blobs, &store.limits, 64, 32)?;
        let prior = self.expected.map(|_| self.manifest.index);
        let mut root = index
            .insert(
                prior,
                IndexKey::Journal(self.manifest.through),
                self.manifest.segment,
            )
            .await?;
        for entry in &segment.batches[0].entries {
            root = self.index_entry(store, &index, root, entry).await?;
        }
        let root = self.index_origin(store, segment, &index, root).await?;
        let root = self.index_terminal(&index, root).await?;
        self.manifest.index = self.index_inspection(store, &index, root, segment).await?;
        Ok(())
    }

    async fn index_origin(
        &self,
        store: &PortableStore,
        segment: &Segment,
        index: &Index<'_>,
        mut root: Digest,
    ) -> Result<Digest> {
        if self.needs_origin(segment)? {
            let fp = self.manifest.fingerprint;
            let origin = store.registered(fp).await?.envelope;
            root = index
                .insert(Some(root), IndexKey::Origin(fp), origin)
                .await?;
        }
        Ok(root)
    }

    async fn index_terminal(&self, index: &Index<'_>, mut root: Digest) -> Result<Digest> {
        if self.manifest.status.is_terminal()
            && !matches!(self.ownership, Ownership::TerminalEvidence)
        {
            root = index
                .insert(
                    Some(root),
                    IndexKey::Evidence("audit", "terminal"),
                    self.manifest.segment,
                )
                .await?;
        }
        Ok(root)
    }

    fn needs_origin(&self, segment: &Segment) -> Result<bool> {
        Ok(self.state.start_receipt().is_some()
            && (self.expected.is_none() || validation::replaces_root(&segment.batches[0])?))
    }

    fn combine(&mut self, mut owner: Publication, object: Digest) -> Result<Publication> {
        self.bind_run(object);
        for (key, change) in &self.proposal.changes {
            require(owner.changes.insert(*key, *change).is_none())?;
        }
        owner.deadline_ms = self.proposal.deadline_ms;
        let digest = format!(
            "htlk.callback/0.1:{}:{}",
            owner.request.digest, self.proposal.request.digest
        );
        owner.request.digest = hash_bytes(digest.as_bytes());
        Ok(owner)
    }

    fn bind_run(&mut self, object: Digest) {
        let change = Change {
            expected: self.expected,
            ownership: self.ownership,
            object,
        };
        self.proposal.changes.insert(self.key, change);
    }

    async fn accept(mut self, store: &PortableStore, object: Digest) -> Result<(RunView, Receipt)> {
        self.bind_run(object);
        let receipt = store.commit_staged(self.proposal).await?;
        let header = self.state.header();
        let head = Head {
            object,
            generation: self.manifest.generation,
            fence: header.fence,
            owner: header.owner.as_deref().map(validation::owner),
            eligible_ms: self.state.eligible_at_ms(),
        };
        Ok((
            RunView {
                store: store.unstaged(),
                head,
                manifest: self.manifest,
                state: self.state,
            },
            receipt,
        ))
    }
}

fn request(key: Key, id: &str, digest: Digest, limits: &Limits) -> Result<Request> {
    let identity = Value::Array(vec![
        Value::Text("run".into()),
        Value::Text(key.id.to_string()),
        Value::Text(id.into()),
    ]);
    Ok(Request {
        id: Key::new(Domain::Binding, &identity, limits)?.id,
        digest,
    })
}
