//! Exact-head read-through contexts. Eviction or a rejected proposal never
//! changes the authoritative history.
use super::Handle;
use crate::{
    identity::RunId,
    storage::{Barrier, PublicationWindow, RunView, authority::Head, codec::Batch},
    store::{JournalEntry, RecordFamily, RunHeader, StoreError, StoredRecord},
};
use htlk_executable::digest::Digest;
use std::{collections::BTreeSet, sync::Arc};

impl Handle {
    fn batch(entries: Vec<JournalEntry>) -> Result<Batch, StoreError> {
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| StoreError::Closed)?;
        Ok(Batch {
            id: Digest::from_bytes(nonce).to_string(),
            entries,
        })
    }

    pub(in crate::store) async fn create(
        &self,
        seed: crate::store::RunSeed,
        payload: htlk_executable::cbor::Value,
    ) -> Result<(), StoreError> {
        let entry = JournalEntry {
            run_id: seed.run_id.clone(),
            sequence: 1,
            event: crate::store::JournalEvent::RunCreated,
            record_version: "0.1",
            actor: seed.actor,
            timestamp_ms: seed.timestamp_ms,
            causation: seed.causation,
            command_id: None,
            payload,
        };
        let (view, _) = self
            .storage
            .create(seed.run_id, Self::batch(vec![entry])?, Default::default())
            .await?;
        self.remember(Arc::new(view));
        Ok(())
    }

    fn cached(&self, run: &RunId, head: Head) -> Result<Option<Arc<RunView>>, StoreError> {
        Ok(self
            .resident
            .lock()
            .map_err(|_| StoreError::Closed)?
            .iter()
            .find(|v| v.manifest().stream.run == *run && v.head() == head)
            .cloned())
    }

    pub(in crate::store) async fn header(&self, run: &RunId) -> Result<RunHeader, StoreError> {
        let head = self.storage.current(run).await?;
        if let Some(hit) = self.cached(run, head)? {
            return Ok(hit.state().header().clone());
        }
        self.storage.header_at(run, head).await
    }

    pub async fn view(&self, run: &RunId) -> Result<Arc<RunView>, StoreError> {
        let head = self.storage.current(run).await?;
        if let Some(hit) = self.cached(run, head)? {
            return Ok(hit);
        }
        let view = Arc::new(self.storage.open_at(run.clone(), head, 65536).await?);
        self.remember(view.clone());
        Ok(view)
    }

    pub(in crate::store) fn remember(&self, view: Arc<RunView>) {
        if let Ok(mut cache) = self.resident.lock() {
            cache.retain(|old| old.manifest().stream.run != view.manifest().stream.run);
            // Each replay state has its own codec ceiling, including receipts.
            if cache.len() >= 8 {
                cache.pop_front();
            }
            cache.push_back(view);
        }
    }

    pub async fn append(
        &self,
        view: Arc<RunView>,
        entries: Vec<JournalEntry>,
        window: PublicationWindow,
    ) -> Result<i64, StoreError> {
        let head = self
            .publish(view, entries, window, Barrier::Automatic)
            .await?;
        Ok(head.manifest().through)
    }

    pub(in crate::store) async fn publish(
        &self,
        view: Arc<RunView>,
        entries: Vec<JournalEntry>,
        window: PublicationWindow,
        barrier: Barrier,
    ) -> Result<Arc<RunView>, StoreError> {
        let batch = Self::batch(entries)?;
        if let Ok(mut cache) = self.resident.lock() {
            cache.retain(|old| !Arc::ptr_eq(old, &view));
        }
        let (accepted, _) = Arc::unwrap_or_clone(view)
            .commit(batch, window, barrier)
            .await?;
        let accepted = Arc::new(accepted);
        self.remember(accepted.clone());
        Ok(accepted)
    }

    pub async fn guards(
        &self,
        run: &RunId,
        budget: usize,
    ) -> Result<Option<BTreeSet<String>>, StoreError> {
        let view = self.view(run).await?;
        let mut remaining = budget;
        let mut keys = BTreeSet::new();
        for record in view.state().family_after(RecordFamily::Guard, None) {
            let Some(next) = remaining.checked_sub(record.key.id.len().saturating_add(96)) else {
                return Ok(None);
            };
            remaining = next;
            keys.insert(record.key.id.clone());
        }
        Ok(Some(keys))
    }

    pub fn page(
        &self,
        view: &RunView,
        family: RecordFamily,
        after: Option<&str>,
        count: usize,
    ) -> Result<Vec<StoredRecord>, StoreError> {
        let records = view.state().family_after(family, after).take(count);
        self.bounded(records, false)?.ok_or(StoreError::Invalid)
    }

    pub fn bounded<'a>(
        &self,
        records: impl Iterator<Item = &'a StoredRecord>,
        group: bool,
    ) -> Result<Option<Vec<StoredRecord>>, StoreError> {
        let limits = self.storage.limits();
        let mut remaining = limits.max_document_bytes;
        let mut page = Vec::new();
        for record in records {
            let size = htlk_executable::cbor::encode(&record.payload, limits)?
                .len()
                .saturating_add(record.key.id.len());
            let Some(left) = remaining.checked_sub(size) else {
                if group || page.is_empty() {
                    return Ok(None);
                }
                break;
            };
            remaining = left;
            page.push(record.clone());
        }
        Ok(Some(page))
    }
}
