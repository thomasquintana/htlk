//! Executable registration and detached evidence are one immutable inventory.
use super::{
    Change, Domain, Key, Ownership, PortableStore, Publication, Request, Result, StoreError,
};
use crate::storage::codec::{digest, fields, list, reference, require, text};
use htlk_executable::{
    cbor::{self, Value},
    digest::{Digest, hash_bytes},
    record_accounting::RecordAccounting,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Registration {
    pub envelope: Digest,
    sources: BTreeSet<Digest>,
}

impl PortableStore {
    pub(super) fn registration_key(&self, fp: Digest) -> Result<Key> {
        Key::new(Domain::Registration, &reference(Some(fp)), &self.limits)
    }

    pub(super) async fn registration(&self, fp: Digest, object: Digest) -> Result<Registration> {
        let (logical, graph) = self.decode_registration(object).await?;
        require(logical == fp)?;
        Ok(graph)
    }

    pub(in crate::storage) async fn registration_summary(
        &self,
        key: Key,
        object: Digest,
    ) -> Result<(Digest, i64)> {
        let (fp, graph) = self.decode_registration(object).await?;
        require(self.registration_key(fp)? == key)?;
        Ok((
            fp,
            graph
                .sources
                .len()
                .try_into()
                .map_err(StoreError::corrupt)?,
        ))
    }

    async fn decode_registration(&self, object: Digest) -> Result<(Digest, Registration)> {
        let bytes = self.blobs.get(object, None).await?;
        let data = cbor::decode(&bytes, &self.limits)?;
        let [kind, logical, origin, items] = fields(&data)?;
        require(kind == &text("htlk.registration/0.1"))?;
        let sources = Self::sources(items)?;
        Ok((
            digest(logical)?,
            Registration {
                envelope: digest(origin)?,
                sources,
            },
        ))
    }

    fn sources(items: &Value) -> Result<BTreeSet<Digest>> {
        let sources = list(items)?
            .iter()
            .map(digest)
            .collect::<Result<Vec<_>>>()?;
        require(!sources.is_empty() && sources.windows(2).all(|w| w[0] < w[1]))?;
        Ok(sources.into_iter().collect())
    }

    pub(super) async fn registered(&self, fp: Digest) -> Result<Registration> {
        let head = self
            .authority
            .head(self.registration_key(fp)?)
            .await?
            .ok_or(StoreError::Missing)?;
        self.registration(fp, head.object).await
    }

    pub(crate) async fn graph_bytes(&self, fp: Digest) -> Result<Vec<u8>> {
        let origin = self.registered(fp).await?.envelope;
        Ok(self.blobs.get(origin, None).await?)
    }

    pub(crate) async fn register(
        &self,
        fp: Digest,
        bytes: Option<Vec<u8>>,
        source: Vec<u8>,
    ) -> Result<()> {
        self.stage()
            .await?
            .stage_registration(fp, bytes, source)
            .await
    }

    async fn stage_registration(
        &self,
        fp: Digest,
        bytes: Option<Vec<u8>>,
        source: Vec<u8>,
    ) -> Result<()> {
        let key = self.registration_key(fp)?;
        let envelope = match bytes {
            Some(bytes) => Some(self.blobs.put(bytes).await?),
            None => None,
        };
        let evidence = self.blobs.put(source).await?;
        for _ in 0..16 {
            match self.merge_registration(key, fp, envelope, evidence).await {
                Err(StoreError::Conflict) => continue,
                result => return result,
            }
        }
        Err(StoreError::Conflict)
    }

    async fn merge_registration(
        &self,
        key: Key,
        fp: Digest,
        envelope: Option<Digest>,
        evidence: Digest,
    ) -> Result<()> {
        let expected = self.authority.head(key).await?;
        let mut graph = match expected {
            Some(h) => self.registration(fp, h.object).await?,
            None => Registration {
                envelope: envelope.ok_or(StoreError::Missing)?,
                sources: BTreeSet::new(),
            },
        };
        require(envelope.is_none_or(|id| id == graph.envelope))?;
        if !graph.sources.insert(evidence) {
            return Ok(());
        }
        let object = self.save_registration(fp, graph).await?;
        let change = Change {
            expected,
            object,
            ownership: Ownership::Unowned,
        };
        self.update(key, change).await
    }

    async fn save_registration(&self, fp: Digest, graph: Registration) -> Result<Digest> {
        let items = graph
            .sources
            .into_iter()
            .map(|d| reference(Some(d)))
            .collect();
        let data = Value::Array(vec![
            text("htlk.registration/0.1"),
            reference(Some(fp)),
            reference(Some(graph.envelope)),
            Value::Array(items),
        ]);
        Ok(self.blobs.put(cbor::encode(&data, &self.limits)?).await?)
    }

    pub(super) async fn update(&self, key: Key, change: Change) -> Result<()> {
        let mut bytes = key.id.to_string();
        bytes.push_str(&change.object.to_string());
        bytes.push_str(&change.expected.map_or(0, |h| h.generation).to_string());
        let request = Request {
            id: hash_bytes(bytes.as_bytes()),
            digest: change.object,
        };
        self.commit_staged(Publication {
            request,
            observed_ms: 0,
            deadline_ms: None,
            processing: None,
            changes: BTreeMap::from([(key, change)]),
        })
        .await
        .map(|_| ())
    }

    pub(crate) async fn provenance(
        &self,
        fp: Digest,
        after: Option<Digest>,
        size: usize,
    ) -> Result<Vec<(Digest, Value)>> {
        let graph = self.registered(fp).await?;
        let mut page = Vec::new();
        let mut accounting = RecordAccounting::new(&self.limits)?;
        for id in graph
            .sources
            .into_iter()
            .filter(|id| after.is_none_or(|a| *id > a))
            .take(size)
        {
            let bytes = self.blobs.get(id, None).await?;
            let value = cbor::decode(&bytes, &self.limits)?;
            if accounting
                .text(&id.to_string(), 1)
                .and_then(|()| accounting.value(&value, 1))
                .is_err()
            {
                if page.is_empty() {
                    return Err(StoreError::Invalid);
                }
                break;
            }
            page.push((id, value));
        }
        Ok(page)
    }
}
