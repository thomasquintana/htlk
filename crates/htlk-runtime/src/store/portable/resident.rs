//! Exact-head read-through contexts. Eviction or a rejected proposal never
//! changes the authoritative history.
use super::Handle;
use crate::{
    identity::RunId,
    storage::{PublicationWindow, RunView, codec::Batch},
    store::{JournalEntry, RecordFamily, StoreError, StoredRecord},
};
use htlk_executable::digest::Digest;
use std::{collections::BTreeSet, sync::Arc};

impl Handle {
    pub async fn check_no_callbacks(&self, run: &RunId) -> Result<(), StoreError> {
        if self
            .view(run)
            .await?
            .state()
            .records()
            .any(|r| r.key.family == RecordFamily::Reservation && r.key.id.starts_with("client:"))
        {
            return Err(StoreError::Corrupt);
        }
        Ok(())
    }

    pub async fn view(&self, run: &RunId) -> Result<Arc<RunView>, StoreError> {
        let head = self.storage.current(run).await?;
        if let Some(hit) = self
            .resident
            .lock()
            .map_err(|_| StoreError::Closed)?
            .iter()
            .find(|v| v.manifest().stream.run == *run && v.head() == head)
            .cloned()
        {
            return Ok(hit);
        }
        let view = Arc::new(self.storage.open(run.clone(), 65536).await?);
        self.remember(view.clone());
        Ok(view)
    }

    fn remember(&self, view: Arc<RunView>) {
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
        let mut nonce = [0; 32];
        getrandom::fill(&mut nonce).map_err(|_| StoreError::Closed)?;
        let batch = Batch {
            id: Digest::from_bytes(nonce).to_string(),
            entries,
        };
        if let Ok(mut cache) = self.resident.lock() {
            cache.retain(|old| !Arc::ptr_eq(old, &view));
        }
        let (accepted, _) = Arc::unwrap_or_clone(view).append(batch, window).await?;
        let through = accepted.manifest().through;
        self.remember(Arc::new(accepted));
        Ok(through)
    }

    pub async fn guards(
        &self,
        run: &RunId,
        budget: usize,
    ) -> Result<Option<BTreeSet<String>>, StoreError> {
        let view = self.view(run).await?;
        let mut remaining = budget;
        let mut keys = BTreeSet::new();
        for record in view
            .state()
            .records()
            .filter(|r| r.key.family == RecordFamily::Guard)
        {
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
        let records = view
            .state()
            .records()
            .filter(|r| r.key.family == family && after.is_none_or(|id| r.key.id.as_str() > id))
            .take(count);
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
