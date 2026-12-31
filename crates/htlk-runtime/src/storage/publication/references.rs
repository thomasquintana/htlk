//! Publish producer slots, metadata references, lineage protection and index
//! versions in the same authority operation as their run.
use super::{
    Change, Domain, Index, IndexKey, Key, Ownership, PortableStore, Prepared, Result, require,
    validation,
};
use crate::{
    artifact::{ArtifactMetadata, ArtifactProducer},
    store::{JournalEntry, RecordFamily, RecordKey, StoreError},
};
use htlk_executable::{
    cbor::{self, Value},
    digest::{Digest, hash_bytes},
};

impl Prepared {
    pub(super) async fn index_entry(
        &mut self,
        store: &PortableStore,
        index: &Index<'_>,
        mut root: Digest,
        entry: &JournalEntry,
    ) -> Result<Digest> {
        for write in validation::writes(entry)? {
            let (key, revision, payload) = validation::record(write)?;
            root = index
                .insert(
                    Some(root),
                    IndexKey::Record(&key, revision),
                    self.manifest.segment,
                )
                .await?;
            if let Some(object) = self.reference_write(store, &key, payload).await? {
                root = index
                    .insert(Some(root), IndexKey::Artifact(&key.id), object)
                    .await?;
            }
        }
        Ok(root)
    }

    async fn reference_write(
        &mut self,
        store: &PortableStore,
        key: &RecordKey,
        payload: &Value,
    ) -> Result<Option<Digest>> {
        match key.family {
            RecordFamily::Artifact => return self.artifact(store, key, payload).await.map(Some),
            RecordFamily::Tombstone => self.protect(store, &key.id, true).await?,
            _ => {},
        }
        Ok(None)
    }

    async fn artifact(
        &mut self,
        store: &PortableStore,
        key: &RecordKey,
        payload: &Value,
    ) -> Result<Digest> {
        let metadata = ArtifactMetadata::from_value(payload, &store.limits)
            .map_err(|_| StoreError::Corrupt)?;
        self.verify_producer(&metadata, key)?;
        let bytes = store.blobs.get(metadata.storage_reference(), None).await?;
        metadata
            .verify_value(&bytes, &store.limits)
            .map_err(|_| StoreError::Corrupt)?;
        let object = store
            .blobs
            .put(cbor::encode(payload, &store.limits)?)
            .await?;
        self.reserve(store, key, payload, object)?;
        for parent in metadata.input_artifact_ids() {
            self.protect(store, &parent.to_string(), false).await?;
        }
        Ok(object)
    }

    fn reserve(
        &mut self,
        store: &PortableStore,
        key: &RecordKey,
        payload: &Value,
        object: Digest,
    ) -> Result<()> {
        let Value::Map(fields) = payload else {
            return Err(StoreError::Corrupt);
        };
        let producer = fields.get("producer").ok_or(StoreError::Corrupt)?;
        let slot = Key::new(Domain::Reference, producer, &store.limits)?;
        let artifact = reference(store, &key.id)?;
        let change = Change {
            expected: None,
            ownership: Ownership::Unowned,
            object,
        };
        for id in [slot, artifact] {
            require(self.proposal.changes.insert(id, change).is_none())?;
        }
        Ok(())
    }

    async fn protect(&mut self, store: &PortableStore, id: &str, expire: bool) -> Result<()> {
        let key = reference(store, id)?;
        let expired = hash_bytes(b"htlk.expired/0.1");
        if let Some(change) = self.proposal.changes.get(&key) {
            return require(!expire && change.object != expired);
        }
        let current = store
            .authority
            .head(key)
            .await?
            .ok_or(StoreError::Missing)?;
        if current.object == expired {
            return Err(StoreError::Expired);
        }
        let object = if expire {
            expired
        } else {
            current.object
        };
        self.proposal.changes.insert(
            key,
            Change {
                expected: Some(current),
                ownership: Ownership::Unowned,
                object,
            },
        );
        Ok(())
    }

    fn verify_producer(&self, meta: &ArtifactMetadata, key: &RecordKey) -> Result<()> {
        let stored = self.state.record(key).ok_or(StoreError::Corrupt)?;
        require(
            stored.final_record && stored.revision == 1 && key.id == meta.artifact_id().to_string(),
        )?;
        match meta.producer() {
            ArtifactProducer::RunInput { run_id, .. } => {
                require(run_id == &self.manifest.stream.run)
            },
            ArtifactProducer::NodeOutput { invocation_id, port } => {
                let invocation = RecordKey {
                    family: RecordFamily::Invocation,
                    id: invocation_id.to_string(),
                };
                let record = self.state.record(&invocation).ok_or(StoreError::Missing)?;
                require(record.final_record)?;
                verify_output(&record.payload, port.as_str(), &key.id)
            },
        }
    }
}

fn verify_output(value: &Value, port: &str, id: &str) -> Result<()> {
    let Value::Map(invocation) = value else {
        return Err(StoreError::Corrupt);
    };
    require(invocation.get("status") == Some(&Value::Text("succeeded".into())))?;
    let Some(Value::Map(outputs)) = invocation.get("outputs") else {
        return Err(StoreError::Corrupt);
    };
    let Some(Value::Map(output)) = outputs.get(port) else {
        return Err(StoreError::Corrupt);
    };
    require(
        output.len() == 2
            && output.get("state") == Some(&Value::Text("value".into()))
            && output.get("artifact_id") == Some(&Value::Text(id.into())),
    )
}

fn reference(store: &PortableStore, id: &str) -> Result<Key> {
    Key::new(Domain::Reference, &Value::Text(id.into()), &store.limits)
}
