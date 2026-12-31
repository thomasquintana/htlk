//! Publish the final header and the first occurrence of each changed identity
//! alongside the journal. A change reader never needs to decode payloads.
use super::*;
use crate::{
    storage::{
        authority::{Boundary, History},
        codec::{
            checkpoint::{decode_header, encode_header},
            fields, list, string, text,
        },
    },
    store::{RecordFamily, RecordKey, RunHeader},
};
use htlk_executable::cbor::{
    self,
    Value::{Array, Integer},
};
use std::{
    collections::{BTreeSet, VecDeque},
    sync::Mutex,
};

// Re-reading the last change page or scanning a completed run must not require
// another download. Only cache derived metadata under the full authority tuple.
// Recovery and collection always check their own dependencies.
#[derive(Default)]
pub(super) struct Recent {
    runs: Mutex<BTreeMap<Key, (Head, RunId, bool)>>,
    pages: Mutex<VecDeque<Revision>>,
}

struct Revision {
    key: Key,
    head: Head,
    header: RunHeader,
    keys: Vec<RecordKey>,
}

impl Recent {
    fn lookup(&self, key: Key, head: Head) -> Option<(RunHeader, Vec<RecordKey>)> {
        let pages = self.pages.lock().ok()?;
        let saved = pages.iter().find(|p| p.key == key && p.head == head)?;
        Some((saved.header.clone(), saved.keys.clone()))
    }

    fn remember(&self, key: Key, head: Head, bytes: usize, header: &RunHeader, keys: &[RecordKey]) {
        if bytes <= 65536
            && keys.len() <= 256
            && let Ok(mut pages) = self.pages.lock()
        {
            if pages.len() >= 16 {
                pages.pop_front();
            }
            pages.push_back(Revision {
                key,
                head,
                header: header.clone(),
                keys: keys.to_vec(),
            });
        }
    }
}

impl Prepared {
    pub(super) async fn index_inspection(
        &self,
        store: &PortableStore,
        index: &Index<'_>,
        root: Digest,
        segment: &Segment,
    ) -> Result<Digest> {
        let changed = changed_keys(segment)?;
        let root = self.index_records(store, index, root, &changed).await?;
        let keys = changed.iter().map(|(key, _)| identity(key)).collect();
        let data = Array(vec![
            text("htlk.inspection/0.1"),
            text(&segment.stream.namespace),
            text(segment.stream.run.as_str()),
            Integer(self.manifest.through),
            encode_header(&self.state),
            Array(keys),
        ]);
        let object = store
            .blobs
            .stage_dependency(cbor::encode(&data, &store.limits)?)
            .await?;
        index
            .project(Some(root), "inspection", "boundary", object)
            .await
    }
}

fn changed_keys(segment: &Segment) -> Result<Vec<(RecordKey, bool)>> {
    let mut seen = BTreeSet::new();
    let mut keys = Vec::new();
    for entry in &segment.batches[0].entries {
        for write in validation::writes(entry)? {
            let (key, revision, _) = validation::record(write)?;
            if seen.insert(key.clone()) {
                keys.push((key, revision == 1));
            }
        }
    }
    require(keys.len() < 1 << 24)?;
    Ok(keys)
}

fn identity(key: &RecordKey) -> Value {
    Array(vec![text(key.family.as_str()), text(&key.id)])
}

mod records;
#[cfg(test)]
mod tests;

impl PortableStore {
    pub(crate) async fn discover(&self, key: Key, head: Head) -> Result<Option<RunId>> {
        if let Ok(runs) = self.inspection.runs.lock()
            && let Some((saved, id, running)) = runs.get(&key)
            && *saved == head
        {
            return Ok(running.then(|| id.clone()));
        }
        let m = self.identify(key, head).await?;
        let running = !m.status.is_terminal();
        let id = m.stream.run;
        if id.as_str().len() <= 512
            && let Ok(mut runs) = self.inspection.runs.lock()
        {
            if runs.len() >= 512 && !runs.contains_key(&key) {
                runs.pop_first();
            }
            runs.insert(key, (head, id.clone(), running));
        }
        Ok(running.then_some(id))
    }

    pub(crate) async fn current_header(&self, run: &RunId) -> Result<RunHeader> {
        let key = self.run_key(&self.stream(run.clone()))?;
        let head = self.authority.head(key).await?.ok_or(StoreError::Missing)?;
        let (header, _) = self.read_revision(key, head).await?;
        require(header.run_id == *run)?;
        Ok(header)
    }

    pub(crate) async fn at_position(&self, run: &RunId, position: i64) -> Result<Boundary> {
        let key = self.run_key(&self.stream(run.clone()))?;
        self.historical(key, position).await
    }

    pub(crate) async fn historical(&self, key: Key, position: i64) -> Result<Boundary> {
        self.authority
            .history(History::Run(key), position)
            .await?
            .pop()
            .ok_or(StoreError::Missing)
    }

    pub(crate) async fn inspect_boundary(
        &self,
        row: Boundary,
    ) -> Result<(RunHeader, Vec<RecordKey>)> {
        self.read_revision(row.key, row.head).await
    }

    async fn read_revision(&self, key: Key, head: Head) -> Result<(RunHeader, Vec<RecordKey>)> {
        if let Some(saved) = self.inspection.lookup(key, head) {
            return Ok(saved);
        }
        let m = self.identify(key, head).await?;
        let index = Index::new(&m.stream, &self.blobs, &self.limits, 64, 32)?;
        let object = index
            .get(m.index, IndexKey::Evidence("inspection", "boundary"))
            .await?
            .ok_or(StoreError::Corrupt)?;
        let bytes = self.blobs.get(object, None).await?;
        let data = cbor::decode(&bytes, &self.limits)?;
        let (header, keys) = decode_boundary(head, &m, &data)?;
        self.inspection
            .remember(key, head, bytes.len(), &header, &keys);
        Ok((header, keys))
    }
}

fn decode_boundary(head: Head, m: &Manifest, data: &Value) -> Result<(RunHeader, Vec<RecordKey>)> {
    let [kind, ns, run, through, header, keys] = fields(data)?;
    require(kind == &text("htlk.inspection/0.1") && ns == &text(&m.stream.namespace))?;
    require(run == &text(m.stream.run.as_str()) && through == &Integer(m.through))?;
    let state = decode_header(&m.stream, m.through, header)?;
    validation::verify_owner(head, &state)?;
    let header = checked_header(m, &state)?;
    Ok((header, decode_keys(keys)?))
}

fn checked_header(m: &Manifest, state: &ReplayState) -> Result<RunHeader> {
    let header = state.header();
    require(header.status == m.status && header.last_time_ms == m.timestamp_ms)?;
    require(header.fingerprint == m.fingerprint && header.root_scope == m.root)?;
    Ok(header.clone())
}

fn decode_keys(keys: &Value) -> Result<Vec<RecordKey>> {
    let keys = list(keys)?;
    require(keys.len() < 1 << 24)?;
    keys.iter()
        .map(|value| {
            let [family, id] = fields(value)?;
            Ok(RecordKey {
                family: RecordFamily::parse(string(family)?)?,
                id: string(id)?.into(),
            })
        })
        .collect()
}
