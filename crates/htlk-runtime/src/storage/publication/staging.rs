//! The deletion generation is a compare-only participant. A collector can
//! retire all older preparations atomically, even across process crashes.
//! Only successfully published dependency inventories become retention roots.
use super::*;
use crate::storage::{
    BlobError,
    codec::{reference, text},
};
use htlk_executable::cbor;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

pub(super) const PAGE: usize = 128;
pub(super) const MAX_PAGES: usize = 2048;

pub(super) fn gate() -> Key {
    Key {
        domain: Domain::Object,
        id: hash_bytes(b"htlk.collection/0.1"),
    }
}

pub(super) fn idle() -> Digest {
    hash_bytes(b"htlk.idle/0.1")
}

pub(super) fn inventory(request: Request) -> Key {
    Key {
        domain: Domain::Object,
        id: hash_bytes(format!("htlk.inventory/0.1:{}", request.id).as_bytes()),
    }
}

pub(in crate::storage) struct Stage {
    generation: Option<Head>,
    reserved: BTreeSet<Digest>,
    retained: Mutex<BTreeSet<Digest>>,
    pages: Mutex<Pages>,
    published: Arc<Published>,
}

// A hint for immutable dependencies only. Repeated record identities occur
// across runs. A full verified read avoids a doomed conditional PUT followed
// by the very same read. Never use a hint across a collection generation.
#[derive(Default)]
pub(super) struct Published(Mutex<Inventory>);

#[derive(Default)]
struct Inventory {
    generation: Option<Head>,
    ids: BTreeSet<Digest>,
}

impl Published {
    fn contains(&self, generation: Option<Head>, id: Digest) -> bool {
        self.0
            .lock()
            .is_ok_and(|cache| cache.generation == generation && cache.ids.contains(&id))
    }

    fn record(&self, generation: Option<Head>, ids: &[Digest]) {
        const CAPACITY: usize = 4096;
        if let Ok(mut cache) = self.0.lock() {
            if cache.generation != generation || cache.ids.len() + ids.len() > CAPACITY {
                cache.ids.clear();
                cache.generation = generation;
            }
            cache.ids.extend(ids.iter().take(CAPACITY).copied());
        }
    }
}

// Only the last revision of an index path can be published. Keep provisional
// pages private so a long batch need not transfer each intermediate root.
#[derive(Default)]
struct Pages {
    pending: BTreeMap<Digest, Vec<u8>>,
    bytes: usize,
    projections: BTreeMap<Digest, Vec<u8>>,
    projection_bytes: usize,
}

impl Blobs {
    // These bodies are never read during preparation. An oversized dependency
    // spills directly to the provider instead of extending the staging budget.
    pub(super) async fn stage_dependency(&self, data: Vec<u8>) -> Result<Digest> {
        if data.len() > self.limit() {
            return Err(StoreError::Invalid);
        }
        if let Some(stage) = &self.stage {
            let mut pages = stage.pages.lock().map_err(|_| StoreError::Closed)?;
            if pages.projections.len() < 4096
                && data.len() <= 4 * 1024 * 1024 - pages.projection_bytes
            {
                let id = hash_bytes(&data);
                stage.check(id)?;
                if !pages.projections.contains_key(&id) {
                    pages.projection_bytes += data.len();
                    pages.projections.insert(id, data);
                }
                return Ok(id);
            }
        }
        Ok(self.put(data).await?)
    }

    pub(in crate::storage) async fn index_page(&self, id: Digest) -> Result<Vec<u8>> {
        if let Some(stage) = &self.stage
            && let Some(data) = stage
                .pages
                .lock()
                .map_err(|_| StoreError::Closed)?
                .pending
                .get(&id)
        {
            return Ok(data.clone());
        }
        Ok(self.get(id, None).await?)
    }

    pub(in crate::storage) async fn write_index(&self, data: Vec<u8>) -> Result<Digest> {
        let Some(stage) = &self.stage else {
            return Ok(self.put(data).await?);
        };
        let id = hash_bytes(&data);
        if data.len() > self.limit() {
            return Err(StoreError::Invalid);
        }
        let mut pages = stage.pages.lock().map_err(|_| StoreError::Closed)?;
        if !pages.pending.contains_key(&id) {
            let total = pages
                .bytes
                .checked_add(data.len())
                .ok_or(StoreError::Invalid)?;
            require(total <= 64 * 1024 * 1024)?;
            pages.bytes = total;
            pages.pending.insert(id, data);
        }
        Ok(id)
    }

    pub(in crate::storage) fn supersede(&self, id: Digest) -> Result<()> {
        if let Some(stage) = &self.stage {
            let mut pages = stage.pages.lock().map_err(|_| StoreError::Closed)?;
            if let Some(old) = pages.pending.remove(&id) {
                pages.bytes -= old.len();
            }
        }
        Ok(())
    }

    async fn upload(&self, id: Digest, bytes: Vec<u8>) -> Result<()> {
        let stage = self.stage.as_ref().ok_or(StoreError::Invalid)?;
        if stage.published.contains(stage.generation, id) {
            stage.check(id)?;
            require(self.get(id, Some(bytes.len())).await? == bytes)?;
            stage.remember(id)?;
            return Ok(());
        }
        require(self.put(bytes).await? == id)
    }

    pub(crate) async fn flush_indexes(&self) -> Result<()> {
        let Some(stage) = &self.stage else {
            return Ok(());
        };
        let pages = std::mem::take(&mut *stage.pages.lock().map_err(|_| StoreError::Closed)?);
        let mut tasks = tokio::task::JoinSet::new();
        let mut bodies = pages.projections.into_iter().chain(pages.pending);
        loop {
            while tasks.len() < 8 {
                let Some((id, bytes)) = bodies.next() else {
                    break;
                };
                let blobs = self.clone();
                tasks.spawn(async move { blobs.upload(id, bytes).await });
            }
            let Some(result) = tasks.join_next().await else {
                break;
            };
            result.map_err(|_| StoreError::Closed)??;
        }
        Ok(())
    }
}

impl Stage {
    pub(in crate::storage) fn check(&self, id: Digest) -> std::result::Result<(), BlobError> {
        if self.reserved.contains(&id) {
            return Err(BlobError::Unavailable);
        }
        Ok(())
    }

    pub(in crate::storage) fn remember(&self, id: Digest) -> std::result::Result<(), BlobError> {
        let mut ids = self.retained.lock().map_err(|_| BlobError::Unavailable)?;
        ids.insert(id);
        if ids.len() > PAGE * MAX_PAGES {
            return Err(BlobError::Limit);
        }
        Ok(())
    }

    fn snapshot(&self) -> Result<Vec<Digest>> {
        let ids = self.retained.lock().map_err(|_| StoreError::Closed)?;
        require(!ids.is_empty() && ids.len() <= PAGE * MAX_PAGES)?;
        Ok(ids.iter().copied().collect())
    }
}

impl PortableStore {
    pub(super) fn unstaged(&self) -> Self {
        let mut store = self.clone();
        store.blobs.stage = None;
        store
    }

    pub(crate) async fn stage(&self) -> Result<Self> {
        let generation = self.authority.head(gate()).await?;
        let reserved = match generation {
            Some(head) if head.object != idle() => self.reservation(head.object).await?,
            _ => BTreeSet::new(),
        };
        let mut store = self.clone();
        store.blobs.stage = Some(Arc::new(Stage {
            generation,
            reserved,
            retained: Mutex::default(),
            pages: Mutex::default(),
            published: self.published.clone(),
        }));
        Ok(store)
    }

    async fn inventory_root(&self, request: Request, ids: &[Digest]) -> Result<Digest> {
        let mut link = None;
        for page in ids.chunks(PAGE) {
            let value = Value::Array(vec![
                text("htlk.inventory/0.1"),
                text(self.authority.namespace()),
                reference(Some(request.id)),
                reference(Some(request.digest)),
                reference(link),
                Value::Array(page.iter().map(|id| reference(Some(*id))).collect()),
            ]);
            link = Some(
                self.blobs
                    .put_transient(cbor::encode(&value, &self.limits)?)
                    .await?,
            );
        }
        link.ok_or(StoreError::Invalid)
    }

    pub(crate) async fn commit_staged(&self, mut proposal: Publication) -> Result<Receipt> {
        let stage = self.blobs.stage.as_ref().ok_or(StoreError::Invalid)?;
        self.blobs.flush_indexes().await?;
        let ids = stage.snapshot()?;
        let root = self.inventory_root(proposal.request, &ids).await?;
        let guard = Change {
            ownership: Ownership::Staged,
            expected: stage.generation,
            object: stage.generation.map_or_else(idle, |h| h.object),
        };
        let binding = Change {
            ownership: Ownership::Unowned,
            expected: None,
            object: root,
        };
        require(proposal.changes.insert(gate(), guard).is_none())?;
        require(
            proposal
                .changes
                .insert(inventory(proposal.request), binding)
                .is_none(),
        )?;
        if !self.blobs.provider.shares_log(&self.authority) {
            self.blobs.provider.flush().await?;
        }
        let receipt = self.authority.confirm(proposal).await?;
        self.published.record(stage.generation, &ids);
        Ok(receipt)
    }
}
