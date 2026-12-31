//! Build the dependency inventory from the same validated state as the pages.
//! Projections refer to protected object identities; collecting them must never
//! fetch values from branches that the run did not select.
use super::*;
use crate::{
    artifact::ArtifactMetadata,
    storage::codec::{Dependencies, digest},
    store::{RecordFamily, RecordKey, run_owner},
};
use htlk_executable::cbor;
use std::collections::BTreeSet;
use std::num::NonZeroU16;
mod restore;

/// Automatic checkpoints for initialized runs. The default checkpoints every
/// 256 committed batches, on parking and at the transition to terminal status.
/// All triggers are evaluated only at publication boundaries.
#[derive(Clone, Copy, Debug)]
pub struct CheckpointPolicy {
    /// Period in manifest generations. `None` disables periodic checkpoints.
    pub interval: Option<NonZeroU16>,
    /// Checkpoint the released state before yielding ownership.
    pub on_park: bool,
    /// Checkpoint the first terminal publication.
    pub on_terminal: bool,
}

impl Default for CheckpointPolicy {
    fn default() -> Self {
        Self {
            interval: NonZeroU16::new(256),
            on_park: true,
            on_terminal: true,
        }
    }
}

impl CheckpointPolicy {
    fn due(self, run: &Prepared) -> bool {
        if run.state.start_receipt().is_none() {
            return false;
        }
        let periodic = self
            .interval
            .is_some_and(|n| run.manifest.generation % i64::from(n.get()) == 0);
        let parking = self.on_park && matches!(run.ownership, Ownership::Park(..));
        let terminal = self.on_terminal
            && run.manifest.status.is_terminal()
            && !matches!(run.ownership, Ownership::TerminalEvidence);
        periodic || parking || terminal
    }
}

impl Prepared {
    pub(super) async fn seal(
        &mut self,
        store: &PortableStore,
        owner: Option<&Publication>,
        force: bool,
    ) -> Result<Digest> {
        let m = &self.manifest;
        if force || store.checkpoints.due(self) {
            let root = store.snapshot(m, &self.state, owner).await?;
            let index = Index::new(&m.stream, &store.blobs, &store.limits, 64, 32)?;
            self.manifest.index = index
                .insert(Some(m.index), IndexKey::Checkpoint(m.through), root)
                .await?;
            self.manifest.checkpoint = Some(root);
        }
        store.blobs.flush_indexes().await?;
        let object = store
            .blobs
            .put(self.manifest.encode(&store.limits)?)
            .await?;
        // A retry with a different policy or newer evidence must not receive
        // the original receipt for a different, uncommitted manifest.
        self.proposal.request.digest = object;
        Ok(object)
    }
}

impl RunView {
    /// Export the current committed boundary to the partition's immutable store.
    /// The returned CBOR root names a checkpoint and its dependencies. Export
    /// neither moves the execution head nor grants permission to resume. Exclude
    /// collection while transferring a standalone export: only an attached
    /// checkpoint has an authoritative retention pin.
    ///
    /// # Errors
    /// Stale view, missing registration, invalid dependencies or storage failure.
    pub async fn export_checkpoint(&self) -> Result<Digest> {
        let root = self
            .store
            .snapshot(&self.manifest, &self.state, None)
            .await?;
        if self.store.current(&self.manifest.stream.run).await? != self.head {
            return Err(StoreError::Conflict);
        }
        Ok(root)
    }
}

#[derive(Default)]
struct Inventory {
    origins: BTreeSet<Digest>,
    artifacts: BTreeSet<String>,
}

impl Inventory {
    fn collect(state: &ReplayState) -> Result<Self> {
        let mut inventory = Self::default();
        inventory.origins.insert(state.header().fingerprint);
        if let Some(start) = state.start_receipt() {
            inventory.origins.insert(start.fingerprint);
        }
        for record in state.records() {
            match record.key.family {
                RecordFamily::Artifact => {
                    inventory.artifacts.insert(record.key.id.clone());
                },
                RecordFamily::Invocation | RecordFamily::Scope => {
                    inventory.references(&record.payload)?
                },
                _ => {},
            }
        }
        Ok(inventory)
    }

    fn references(&mut self, value: &Value) -> Result<()> {
        let Value::Map(fields) = value else {
            return Err(StoreError::Corrupt);
        };
        let fp = fields.get("origin_executable").ok_or(StoreError::Corrupt)?;
        self.origins.insert(digest(fp)?);
        self.artifacts
            .extend(references::referenced(fields).map(str::to_owned));
        Ok(())
    }
}

impl PortableStore {
    pub(crate) async fn checkpoint_bytes(&self) -> Result<(u64, u64)> {
        use crate::storage::authority::History;
        let position = self.authority.watermark().await?.1;
        let mut after = 0;
        let mut totals = Sizes::default();
        loop {
            let rows = self
                .authority
                .history(History::Created(after), position)
                .await?;
            if rows.is_empty() {
                return Ok((totals.stored, totals.referenced));
            }
            for row in rows {
                let current = self.historical(row.key, position).await?;
                let m = self.identify(row.key, current.head).await?;
                totals.add(self, m).await?;
                after = row.ordinal;
            }
        }
    }

    /// Select automatic checkpoint barriers for new views of this partition.
    #[must_use]
    pub fn with_checkpoint_policy(mut self, policy: CheckpointPolicy) -> Self {
        self.checkpoints = policy;
        self
    }

    pub(super) async fn snapshot(
        &self,
        manifest: &Manifest,
        state: &ReplayState,
        owner: Option<&Publication>,
    ) -> Result<Digest> {
        manifest.verify(state.header(), manifest.segment)?;
        let inventory = Inventory::collect(state)?;
        let mut deps = Dependencies::default();
        for fp in inventory.origins {
            self.pin_origin(manifest, fp, &mut deps).await?;
        }
        for id in inventory.artifacts {
            if let Some(object) = self.pin_artifact(state, &id).await? {
                deps.objects.insert(("artifact".into(), id), object);
            }
        }
        self.pin_evidence(state, owner, &mut deps).await?;
        let codec = Checkpoint::new(&manifest.stream, &self.blobs, &self.limits, 4096, 65536)?;
        codec.write(state, manifest.segment, &deps).await
    }

    async fn pin_origin(
        &self,
        manifest: &Manifest,
        fp: Digest,
        deps: &mut Dependencies,
    ) -> Result<()> {
        let key = self.registration_key(fp)?;
        let head = self.authority.head(key).await?.ok_or(StoreError::Missing)?;
        let registration = self.registration(fp, head.object).await?;
        let index = Index::new(&manifest.stream, &self.blobs, &self.limits, 64, 32)?;
        let pinned = index.get(manifest.index, IndexKey::Origin(fp)).await?;
        require(pinned == Some(registration.envelope))?;
        deps.origins.insert(fp, registration.envelope);
        deps.objects
            .insert(("provenance".into(), fp.to_string()), head.object);
        Ok(())
    }

    async fn pin_artifact(&self, state: &ReplayState, id: &str) -> Result<Option<Digest>> {
        let mut key = RecordKey {
            family: RecordFamily::Tombstone,
            id: id.into(),
        };
        if state.record(&key).is_some() {
            return Ok(None);
        }
        key.family = RecordFamily::Artifact;
        let external;
        let value = match state.record(&key) {
            Some(r) => &r.payload,
            None => {
                external = match self.external_artifact(id).await {
                    Err(StoreError::Expired) => return Ok(None),
                    result => result?,
                };
                &external
            },
        };
        let meta =
            ArtifactMetadata::from_value(value, &self.limits).map_err(|_| StoreError::Corrupt)?;
        require(meta.artifact_id().to_string() == id)?;
        Ok(Some(meta.storage_reference()))
    }

    async fn external_artifact(&self, id: &str) -> Result<Value> {
        let object = self
            .artifact_reference(id.parse().map_err(|_| StoreError::Corrupt)?)
            .await?;
        let bytes = self.blobs.get(object, None).await?;
        Ok(cbor::decode(&bytes, &self.limits)?)
    }

    async fn pin_evidence(
        &self,
        state: &ReplayState,
        owner: Option<&Publication>,
        deps: &mut Dependencies,
    ) -> Result<()> {
        let key = Key {
            domain: Domain::Owner,
            id: run_owner(state, &self.limits)?.key(),
        };
        let late = self.late_key(&state.header().run_id)?;
        for (kind, key) in [("mcp", key), ("late", late)] {
            let object = match owner.and_then(|p| p.changes.get(&key)) {
                Some(change) => Some(change.object),
                None => self.authority.head(key).await?.map(|h| h.object),
            };
            if let Some(object) = object {
                deps.objects
                    .insert((kind.into(), key.id.to_string()), object);
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Sizes {
    stored: u64,
    referenced: u64,
}

impl Sizes {
    // Stream identity and ordinal distinguish chunks across runs and within
    // a chain. Only the latest chain has a retention pin; earlier manifests
    // can still name it until the preceding checkpoint boundary.
    async fn add(&mut self, store: &PortableStore, m: Manifest) -> Result<()> {
        let Some(root) = m.checkpoint else {
            return Ok(());
        };
        let mut bytes = 0u64;
        Checkpoint::new(&m.stream, &store.blobs, &store.limits, 4096, 65536)?
            .visit_chain(root, |_, len| {
                bytes = bytes.checked_add(len as u64).ok_or(StoreError::Invalid)?;
                Ok(())
            })
            .await?;
        self.stored = self.stored.checked_add(bytes).ok_or(StoreError::Invalid)?;
        self.reference(bytes)?;
        self.manifests(store, m, root, bytes).await
    }

    async fn manifests(
        &mut self,
        store: &PortableStore,
        mut m: Manifest,
        root: Digest,
        bytes: u64,
    ) -> Result<()> {
        while m.checkpoint == Some(root) {
            self.reference(bytes)?;
            let Some(id) = m.previous else {
                break;
            };
            let data = store.blobs.get(id, None).await?;
            let prior = Manifest::decode(&m.stream, &data, &store.limits)?;
            require(prior.generation == m.generation - 1)?;
            m = prior;
        }
        Ok(())
    }

    fn reference(&mut self, bytes: u64) -> Result<()> {
        self.referenced = self
            .referenced
            .checked_add(bytes)
            .ok_or(StoreError::Invalid)?;
        Ok(())
    }
}
