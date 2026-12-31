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
            if let Some(object) = self.reference_write(store, &key, revision, payload).await? {
                root = index
                    .insert(Some(root), IndexKey::Artifact(&key.id), object)
                    .await?;
            }
        }
        self.check_manifests(store, entry).await?;
        Ok(root)
    }

    async fn bind_origin(&mut self, store: &PortableStore, domain: &str, id: &str) -> Result<()> {
        let key = store.origin_key(domain, id)?;
        let value = Value::Array(vec![
            Value::Text(format!("htlk.{domain}/0.1")),
            Value::Text(id.into()),
            Value::Text(self.manifest.stream.run.to_string()),
        ]);
        let object = store
            .blobs
            .stage_dependency(cbor::encode(&value, &store.limits)?)
            .await?;
        let change = Change {
            expected: None,
            ownership: Ownership::Unowned,
            object,
        };
        require(self.proposal.changes.insert(key, change).is_none())
    }

    async fn check_manifests(&mut self, store: &PortableStore, entry: &JournalEntry) -> Result<()> {
        for write in validation::writes(entry)? {
            let (key, _, payload) = validation::record(write)?;
            if key.family == RecordFamily::Observation {
                self.protect_observation(store, payload).await?;
            }
            if matches!(key.family, RecordFamily::Scope | RecordFamily::Invocation)
                && let Value::Map(fields) = payload
            {
                self.protect_manifest(store, &key, fields).await?;
            }
        }
        Ok(())
    }

    async fn protect_manifest(
        &mut self,
        store: &PortableStore,
        key: &RecordKey,
        fields: &cbor::Map,
    ) -> Result<()> {
        self.validate_outputs(store, key, fields)?;
        for id in referenced(fields) {
            let _: crate::identity::ArtifactId = id.parse().map_err(|_| StoreError::Corrupt)?;
            self.protect(store, id, false).await?;
        }
        Ok(())
    }

    async fn protect_observation(&mut self, store: &PortableStore, payload: &Value) -> Result<()> {
        // Observations also name invocations, attempts and other non-artifact
        // digests. Only existing producer references take part in the CAS.
        let mut ids = std::collections::BTreeSet::new();
        observed_ids(payload, &mut ids)?;
        for id in ids {
            match self.protect(store, id, false).await {
                Err(StoreError::Missing) => continue,
                result => result?,
            }
        }
        Ok(())
    }

    fn validate_outputs(
        &self,
        store: &PortableStore,
        key: &RecordKey,
        fields: &cbor::Map,
    ) -> Result<()> {
        if key.family != RecordFamily::Invocation
            || fields.get("status") != Some(&Value::Text("succeeded".into()))
        {
            return Ok(());
        }
        let Some(Value::Map(outputs)) = fields.get("outputs") else {
            return Err(StoreError::Corrupt);
        };
        for (port, output) in outputs.iter() {
            if let Some(id) = crate::store::publication_id(output)? {
                self.validate_slot(store, key, port, id)?;
            }
        }
        Ok(())
    }

    fn validate_slot(
        &self,
        store: &PortableStore,
        key: &RecordKey,
        port: &str,
        id: &str,
    ) -> Result<()> {
        let artifact = RecordKey {
            family: RecordFamily::Artifact,
            id: id.into(),
        };
        let record = self.state.record(&artifact).ok_or(StoreError::Missing)?;
        let meta = ArtifactMetadata::from_value(&record.payload, &store.limits)
            .map_err(|_| StoreError::Corrupt)?;
        require(record.final_record && meta.artifact_id().to_string() == id)?;
        require(
            matches!(meta.producer(),ArtifactProducer::NodeOutput{invocation_id,port:output}
            if invocation_id.to_string()==key.id && output.as_str()==port),
        )
    }

    async fn reference_write(
        &mut self,
        store: &PortableStore,
        key: &RecordKey,
        revision: i64,
        payload: &Value,
    ) -> Result<Option<Digest>> {
        match key.family {
            RecordFamily::Wait if revision == 1 => self.bind_origin(store, "wait", &key.id).await?,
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
        store.verify_artifact_value(&metadata).await?;
        let object = store
            .blobs
            .stage_dependency(cbor::encode(payload, &store.limits)?)
            .await?;
        self.reserve(store, key, payload, object)?;
        self.bind_origin(store, "producer", &key.id).await?;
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

fn observed_ids<'a>(value: &'a Value, ids: &mut std::collections::BTreeSet<&'a str>) -> Result<()> {
    match value {
        Value::Text(s) if s.parse::<Digest>().is_ok() => {
            ids.insert(s);
            require(ids.len() <= 4096)?;
        },
        Value::Array(a) => {
            for item in a {
                observed_ids(item, ids)?
            }
        },
        Value::Map(m) => {
            for (_, item) in m.iter() {
                observed_ids(item, ids)?
            }
        },
        _ => {},
    }
    Ok(())
}

pub(super) fn referenced(fields: &cbor::Map) -> impl Iterator<Item = &str> {
    ["inputs", "outputs", "carried", "next"]
        .into_iter()
        .filter_map(|name| match fields.get(name) {
            Some(Value::Map(ports)) => Some(ports),
            _ => None,
        })
        .flat_map(|ports| ports.iter())
        .filter_map(|(_, entry)| {
            let Value::Map(entry) = entry else {
                return None;
            };
            let Value::Text(id) = entry.get("artifact_id")? else {
                return None;
            };
            Some(id.as_str())
        })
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

pub(super) fn reference(store: &PortableStore, id: &str) -> Result<Key> {
    Key::new(Domain::Reference, &Value::Text(id.into()), &store.limits)
}

impl PortableStore {
    async fn verify_artifact_value(&self, metadata: &ArtifactMetadata) -> Result<()> {
        if let Some(stage) = &self.blobs.stage {
            stage.check(metadata.storage_reference())?;
        }
        let bytes = self.blobs.get(metadata.storage_reference(), None).await?;
        metadata
            .verify_value(&bytes, &self.limits)
            .map_err(|_| StoreError::Corrupt)?;
        Ok(())
    }

    pub(crate) async fn verify_slot(&self, metadata: &ArtifactMetadata) -> Result<()> {
        let value = metadata
            .to_value(&self.limits)
            .map_err(|_| StoreError::Corrupt)?;
        let Value::Map(fields) = &value else {
            return Err(StoreError::Corrupt);
        };
        let producer = fields.get("producer").ok_or(StoreError::Corrupt)?;
        let key = Key::new(Domain::Reference, producer, &self.limits)?;
        let slot = self.authority.head(key).await?.ok_or(StoreError::Corrupt)?;
        require(slot.object == hash_bytes(&cbor::encode(&value, &self.limits)?))
    }

    fn origin_key(&self, domain: &str, id: &str) -> Result<Key> {
        Key::new(
            Domain::Binding,
            &Value::Array(vec![Value::Text(domain.into()), Value::Text(id.into())]),
            &self.limits,
        )
    }

    pub(crate) async fn wait_run(&self, id: &str) -> Result<super::RunId> {
        self.origin_run("wait", id).await
    }

    pub(crate) async fn producer_at(&self, id: &str, position: i64) -> Result<super::RunId> {
        let run = self.origin_run("producer", id).await?;
        let row = self.at_position(&run, position).await?;
        let m = self.identify(row.key, row.head).await?;
        let index = Index::new(&m.stream, &self.blobs, &self.limits, 64, 32)?;
        index
            .get(m.index, IndexKey::Artifact(id))
            .await?
            .ok_or(StoreError::Missing)?;
        Ok(run)
    }

    pub(super) async fn origin_run(&self, domain: &str, id: &str) -> Result<super::RunId> {
        let key = self.origin_key(domain, id)?;
        let head = self.authority.head(key).await?.ok_or(StoreError::Missing)?;
        let bytes = self.blobs.get(head.object, None).await?;
        let value = cbor::decode(&bytes, &self.limits)?;
        let [kind, wait, Value::Text(run)] = crate::storage::codec::fields(&value)? else {
            return Err(StoreError::Corrupt);
        };
        require(
            kind == &Value::Text(format!("htlk.{domain}/0.1")) && wait == &Value::Text(id.into()),
        )?;
        super::RunId::new(run.clone(), &self.limits).map_err(|_| StoreError::Corrupt)
    }
}

#[test]
fn only_the_exact_completed_port_authorizes_a_producer_slot() {
    let text = |s: &str| Value::Text(s.into());
    let map = |fields: Vec<(&str, Value)>| {
        Value::Map(
            cbor::Map::try_from_entries(fields.into_iter().map(|(k, v)| (k.to_owned(), v)))
                .unwrap(),
        )
    };
    let output = |state: &str| map(vec![("state", text(state)), ("artifact_id", text("a"))]);
    let success = |value| {
        map(vec![
            ("status", text("succeeded")),
            ("outputs", map(vec![("answer", value)])),
        ])
    };
    let valid = success(output("value"));
    assert!(verify_output(&valid, "answer", "a").is_ok());
    assert!(verify_output(&valid, "wrong", "a").is_err());
    assert!(verify_output(&valid, "answer", "b").is_err());
    for malformed in [
        Value::Null,
        map(vec![]),
        map(vec![("status", text("succeeded"))]),
        success(Value::Null),
        success(map(vec![])),
        success(output("absent")),
    ] {
        assert!(verify_output(&malformed, "answer", "a").is_err());
    }
}
