//! An ordinary indefinite park can wake on a host command. A suspended run
//! additionally has a one-generation authority binding to its exact manifest.
use super::*;

#[derive(Clone, Copy)]
pub(crate) enum Barrier {
    Automatic,
    Expire(i64),
    Checkpoint,
    Suspend,
    Resume(Digest),
}

impl Barrier {
    pub(super) fn force(self) -> bool {
        matches!(self, Self::Suspend | Self::Checkpoint)
    }
}

fn binding(store: &PortableStore, run: Key, generation: i64) -> Result<Key> {
    let value = Value::Array(vec![
        Value::Text("htlk.suspension/0.1".into()),
        Value::Text(run.id.to_string()),
        Value::Integer(generation),
    ]);
    Key::new(Domain::Binding, &value, &store.limits)
}

impl Prepared {
    pub(super) fn suspend(&mut self, store: &PortableStore, object: Digest) -> Result<()> {
        require(matches!(self.ownership, Ownership::Park(_, i64::MAX)))?;
        require(self.manifest.checkpoint.is_some())?;
        let key = binding(store, self.key, self.manifest.generation)?;
        let change = Change {
            object,
            expected: None,
            ownership: Ownership::Unowned,
        };
        require(self.proposal.changes.insert(key, change).is_none())
    }
}

impl PortableStore {
    pub(crate) async fn suspended_view(&self, run: &RunId, manifest: Digest) -> Result<RunView> {
        let head = self.current(run).await?;
        if self.marker(&self.stream(run.clone()), head).await? != Some(manifest) {
            return Err(StoreError::Fenced);
        }
        self.open_at(run.clone(), head, 1).await
    }

    async fn marker(&self, stream: &Stream, head: Head) -> Result<Option<Digest>> {
        if head.owner.is_some() || head.eligible_ms != i64::MAX {
            return Ok(None);
        }
        let key = binding(self, self.run_key(stream)?, head.generation)?;
        let Some(marker) = self.authority.head(key).await? else {
            return Ok(None);
        };
        require(marker.object == head.object)?;
        Ok(Some(marker.object))
    }
}

impl RunView {
    pub(crate) async fn suspension(&self) -> Result<Option<Digest>> {
        let marker = self.store.marker(&self.manifest.stream, self.head).await?;
        require(marker.is_none() || self.manifest.checkpoint.is_some())?;
        Ok(marker)
    }

    pub(super) async fn check_handoff(&self, barrier: Barrier) -> Result<()> {
        let expected = match barrier {
            Barrier::Resume(object) => Some(object),
            _ => None,
        };
        if self.suspension().await? != expected {
            return Err(StoreError::Fenced);
        }
        Ok(())
    }
}
