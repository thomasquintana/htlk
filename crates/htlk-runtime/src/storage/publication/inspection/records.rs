//! Insertion order and current versions share the manifest's immutable root.
//! Ordinals point to identities; a revision never rewrites the ordering.
use super::*;
use crate::{storage::codec::positive, store::StoredRecord};

impl Prepared {
    pub(super) async fn index_records(
        &self,
        store: &PortableStore,
        index: &Index<'_>,
        mut root: Digest,
        changed: &[(RecordKey, bool)],
    ) -> Result<Digest> {
        let inserted = changed.iter().filter(|(_, new)| *new).count();
        let mut cursor = self
            .state
            .records()
            .len()
            .checked_sub(inserted)
            .ok_or(StoreError::Corrupt)?;
        for (key, new) in changed {
            let name = cbor::encode(&identity(key), &store.limits)?;
            let id = hash_bytes(&name);
            if *new {
                cursor += 1;
                store.blobs.stage_dependency(name).await?;
                let ordinal = format!("{cursor:019}");
                let order = IndexKey::Evidence(key.family.as_str(), &ordinal);
                root = index.insert(Some(root), order, id).await?;
            }
            let record = self.state.record(key).ok_or(StoreError::Corrupt)?;
            let target = store.put_record(record).await?;
            root = index
                .project(Some(root), "current", &id.to_string(), target)
                .await?;
        }
        Ok(root)
    }
}

impl PortableStore {
    async fn put_record(&self, record: &StoredRecord) -> Result<Digest> {
        let data = Array(vec![
            text("htlk.record/0.1"),
            identity(&record.key),
            Integer(record.revision),
            Value::Bool(record.final_record),
            record.payload.clone(),
        ]);
        self.blobs
            .stage_dependency(cbor::encode(&data, &self.limits)?)
            .await
    }

    pub(crate) async fn selected_record(
        &self,
        m: &Manifest,
        key: &RecordKey,
    ) -> Result<StoredRecord> {
        let id = hash_bytes(&cbor::encode(&identity(key), &self.limits)?);
        let record = self.version(m, id).await?;
        require(record.key == *key)?;
        Ok(record)
    }

    pub(crate) async fn version(&self, m: &Manifest, id: Digest) -> Result<StoredRecord> {
        let index = Index::new(&m.stream, &self.blobs, &self.limits, 64, 32)?;
        let key = IndexKey::Evidence("current", &id.to_string());
        let target = index.get(m.index, key).await?.ok_or(StoreError::Missing)?;
        let bytes = self.blobs.get(target, None).await?;
        let value = cbor::decode(&bytes, &self.limits)?;
        self.decode_record(id, value)
    }

    pub(in crate::storage::publication) fn decode_record(
        &self,
        id: Digest,
        value: Value,
    ) -> Result<StoredRecord> {
        let [kind, name, revision, Value::Bool(final_record), payload] = fields(&value)? else {
            return Err(StoreError::Corrupt);
        };
        require(kind == &text("htlk.record/0.1"))?;
        require(hash_bytes(&cbor::encode(name, &self.limits)?) == id)?;
        let [family, record_id] = fields(name)?;
        let key = RecordKey {
            family: RecordFamily::parse(string(family)?)?,
            id: string(record_id)?.into(),
        };
        Ok(StoredRecord {
            key,
            revision: positive(revision)?,
            final_record: *final_record,
            payload: payload.clone(),
        })
    }

    pub(crate) async fn ordinals(
        &self,
        m: &Manifest,
        family: RecordFamily,
        after: i64,
        count: usize,
    ) -> Result<Vec<(i64, Digest)>> {
        let Some(first) = after.checked_add(1) else {
            return Ok(vec![]);
        };
        let index = Index::new(&m.stream, &self.blobs, &self.limits, 64, 32)?;
        let rows = index
            .evidence(
                m.index,
                family.as_str(),
                &format!("{first:019}"),
                &i64::MAX.to_string(),
                count,
            )
            .await?;
        rows.into_iter()
            .map(|(n, id)| Ok((n.parse().map_err(StoreError::corrupt)?, id)))
            .collect()
    }
}
