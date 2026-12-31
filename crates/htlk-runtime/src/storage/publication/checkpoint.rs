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

impl RunView {
    /// Export the current committed boundary to the partition's immutable store.
    /// The returned CBOR root names a checkpoint and its dependencies. Export
    /// neither moves the execution head nor grants permission to resume.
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
        let meta = match state.record(&key) {
            Some(r) => ArtifactMetadata::from_value(&r.payload, &self.limits),
            None => {
                let object = match self
                    .artifact_reference(id.parse().map_err(|_| StoreError::Corrupt)?)
                    .await
                {
                    Err(StoreError::Expired) => return Ok(None),
                    result => result?,
                };
                let bytes = self.blobs.get(object, None).await?;
                ArtifactMetadata::from_value(&cbor::decode(&bytes, &self.limits)?, &self.limits)
            },
        }
        .map_err(|_| StoreError::Corrupt)?;
        require(meta.artifact_id().to_string() == id)?;
        Ok(Some(meta.storage_reference()))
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
