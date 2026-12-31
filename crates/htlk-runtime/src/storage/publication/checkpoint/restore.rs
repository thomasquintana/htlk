//! Check the historical inventory before replay. Mutable authorization, current
//! retention, provider sessions and work accounting are rechecked on acquisition.
use super::*;
use crate::{storage::codec::Snapshot, store::OwnerProjection};
#[cfg(test)]
mod tests;

impl PortableStore {
    pub(in crate::storage::publication) async fn restore(
        &self,
        m: &Manifest,
        max: usize,
    ) -> Result<ReplayState> {
        let codec = Checkpoint::new(&m.stream, &self.blobs, &self.limits, 4096, 65536)?;
        let base = codec.base(m).await?;
        if let Some(saved) = &base {
            let index = Index::new(&m.stream, &self.blobs, &self.limits, 64, 32)?;
            boundary(m, &index, saved).await?;
            self.verify_pins(m, &index, saved).await?;
        }
        codec.suffix(m, max, base).await
    }

    async fn verify_pins(&self, m: &Manifest, index: &Index<'_>, saved: &Snapshot) -> Result<()> {
        let inventory = Inventory::collect(&saved.state)?;
        let deps = &saved.dependencies;
        require(inventory.origins.iter().eq(deps.origins.keys()))?;
        self.verify_origins(m, index, deps).await?;
        let count = self
            .verify_artifact_pins(&saved.state, deps, inventory.artifacts)
            .await?;
        let evidence = self.verify_evidence(index, saved).await?;
        require(deps.objects.len() == count + evidence + deps.origins.len())
    }

    async fn verify_origins(
        &self,
        m: &Manifest,
        index: &Index<'_>,
        deps: &Dependencies,
    ) -> Result<()> {
        for (fp, object) in &deps.origins {
            let registration = deps
                .objects
                .get(&("provenance".into(), fp.to_string()))
                .ok_or(StoreError::Corrupt)?;
            let historical = self.registration(*fp, *registration).await?;
            require(historical.envelope == *object)?;
            require(index.get(m.index, IndexKey::Origin(*fp)).await? == Some(*object))?;
        }
        Ok(())
    }

    async fn verify_artifact_pins(
        &self,
        state: &ReplayState,
        deps: &Dependencies,
        ids: BTreeSet<String>,
    ) -> Result<usize> {
        let mut count = 0;
        for id in ids {
            let pinned = deps.objects.get(&("artifact".into(), id.clone()));
            // A foreign producer can have expired since this checkpoint. Its
            // historical reference never overrides current retention.
            if let Some(actual) = self.pin_artifact(state, &id).await? {
                require(pinned == Some(&actual))?;
            } else if state
                .record(&RecordKey {
                    family: RecordFamily::Tombstone,
                    id,
                })
                .is_some()
            {
                require(pinned.is_none())?;
            }
            count += usize::from(pinned.is_some());
        }
        Ok(count)
    }

    async fn verify_evidence(&self, index: &Index<'_>, saved: &Snapshot) -> Result<usize> {
        let state = &saved.state;
        let owner = run_owner(state, &self.limits)?.key();
        let late = self.late_key(&state.header().run_id)?;
        let mut count = 0;
        let objects = &saved.dependencies.objects;
        if let Some(root) = objects.get(&("late".into(), late.id.to_string())) {
            index.check_root(*root).await?;
            count += 1;
        }
        if let Some(object) = objects.get(&("mcp".into(), owner.to_string())) {
            self.verify_owner_pin(owner, *object, state.header().fence)
                .await?;
            count += 1;
        }
        Ok(count)
    }

    async fn verify_owner_pin(&self, owner: Digest, object: Digest, fence: i64) -> Result<()> {
        let bytes = self.blobs.get(object, None).await?;
        let value = cbor::decode(&bytes, &self.limits)?;
        let pin = OwnerProjection::parse(self.authority.namespace(), owner, &value)?;
        require(pin.generation <= fence)?;
        self.check_owner_revision(owner, object, pin.revision)
            .await?;
        let stream = self.stream(
            RunId::new(format!("owner:{owner}"), &self.limits).map_err(StoreError::corrupt)?,
        );
        Index::new(&stream, &self.blobs, &self.limits, 64, 32)?
            .check_root(pin.root)
            .await
    }

    async fn check_owner_revision(
        &self,
        owner: Digest,
        object: Digest,
        revision: i64,
    ) -> Result<()> {
        let current = self
            .authority
            .head(Key {
                domain: Domain::Owner,
                id: owner,
            })
            .await?
            .ok_or(StoreError::Corrupt)?;
        require(
            current.generation > revision
                || (current.generation == revision && current.object == object),
        )
    }
}

async fn boundary(m: &Manifest, index: &Index<'_>, saved: &Snapshot) -> Result<()> {
    let sequence = saved.state.header().sequence;
    require(sequence <= m.through)?;
    require(index.get(m.index, IndexKey::Checkpoint(sequence)).await? == m.checkpoint)?;
    require(index.get(m.index, IndexKey::Journal(sequence)).await? == Some(saved.segment))
}
