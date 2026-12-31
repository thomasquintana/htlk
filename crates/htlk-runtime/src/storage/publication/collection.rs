//! Subtract retained addresses from a single bounded candidate page. No
//! accumulated partition-wide mark set, payload reads or SQL execution scan.
use super::*;
use crate::{
    artifact::ArtifactMetadata,
    retention::GarbageCollection,
    storage::codec::{digest, fields, list, optional, reference, text},
};
use htlk_executable::cbor;
use staging::{gate, idle, inventory};
use std::collections::BTreeSet;

type Candidates = BTreeSet<Digest>;

impl PortableStore {
    pub(crate) async fn collect(
        &self,
        after: Option<Digest>,
        size: usize,
    ) -> Result<GarbageCollection> {
        let serial = self.authority.watermark().await?.0;
        let expected = self.authority.head(gate()).await?;
        if expected.is_some_and(|h| h.object != idle()) {
            return Err(StoreError::Conflict);
        }
        let page = self.blobs.candidates(after, size).await?;
        let scanned = page.len();
        let next = if scanned == size {
            page.last().copied()
        } else {
            None
        };
        let mut candidates = Candidates::from_iter(page);
        self.exclude_history(serial, &mut candidates).await?;
        self.exclude_live(&mut candidates).await?;
        let removed = candidates.len();
        if removed > 0 {
            self.reclaim(expected, serial, candidates).await?;
        }
        Ok(GarbageCollection { scanned, removed, next })
    }

    async fn exclude_history(&self, through: i64, candidates: &mut Candidates) -> Result<()> {
        for serial in 1..=through {
            if candidates.is_empty() {
                break;
            }
            let event = self
                .authority
                .notification(serial)
                .await?
                .ok_or(StoreError::Corrupt)?;
            require(event.receipt.serial == serial)?;
            if event.heads.contains_key(&gate()) {
                require(event.heads.keys().all(|key| key.domain == Domain::Object))?;
                continue;
            }
            let request = event.receipt.request;
            let root = event
                .heads
                .get(&inventory(request))
                .ok_or(StoreError::Corrupt)?;
            self.trace_inventory(request, root.object, candidates)
                .await?;
        }
        Ok(())
    }

    async fn trace_inventory(
        &self,
        request: Request,
        root: Digest,
        candidates: &mut Candidates,
    ) -> Result<()> {
        let mut link = Some(root);
        let mut ceiling = None;
        for _ in 0..staging::MAX_PAGES {
            let Some(id) = link else {
                return Ok(());
            };
            candidates.remove(&id);
            let data = self.blobs.get(id, None).await?;
            let value = cbor::decode(&data, &self.limits)?;
            let (prior, items) = self.inventory_page(&value, request)?;
            for item in items.iter().rev() {
                let address = digest(item)?;
                require(ceiling.is_none_or(|upper| address < upper))?;
                ceiling = Some(address);
                candidates.remove(&address);
            }
            link = prior;
        }
        require(link.is_none())
    }

    fn inventory_page<'a>(
        &self,
        value: &'a Value,
        request: Request,
    ) -> Result<(Option<Digest>, &'a [Value])> {
        let [kind, namespace, id, semantics, prior, items] = fields(value)?;
        require(
            kind == &text("htlk.inventory/0.1") && namespace == &text(self.authority.namespace()),
        )?;
        require((digest(id)?, digest(semantics)?) == (request.id, request.digest))?;
        let items = list(items)?;
        require((1..=staging::PAGE).contains(&items.len()))?;
        Ok((optional(prior, digest)?, items))
    }

    async fn exclude_live(&self, candidates: &mut Candidates) -> Result<()> {
        for domain in [Domain::Reference, Domain::Run] {
            let mut after = None;
            while !candidates.is_empty() {
                let page = self.authority.page(domain, after).await?;
                if page.is_empty() {
                    break;
                }
                for (key, head) in page {
                    after = Some(key.id);
                    if domain == Domain::Run {
                        self.retain_checkpoint(key, head, candidates).await?;
                    } else {
                        self.retain_value(key, head, candidates).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn retain_checkpoint(
        &self,
        key: Key,
        head: Head,
        candidates: &mut Candidates,
    ) -> Result<()> {
        let m = self.identify(key, head).await?;
        if let Some(root) = m.checkpoint {
            Checkpoint::new(&m.stream, &self.blobs, &self.limits, 4096, 65536)?
                .visit_chain(root, |id, _| {
                    candidates.remove(&id);
                    Ok(())
                })
                .await?;
        }
        Ok(())
    }

    async fn retain_value(&self, key: Key, head: Head, candidates: &mut Candidates) -> Result<()> {
        if head.object == hash_bytes(b"htlk.expired/0.1") {
            return Ok(());
        }
        let data = self.blobs.get(head.object, None).await?;
        let value = cbor::decode(&data, &self.limits)?;
        let meta =
            ArtifactMetadata::from_value(&value, &self.limits).map_err(StoreError::corrupt)?;
        let artifact = references::reference(self, &meta.artifact_id().to_string())?;
        // The immutable producer slot remains after expiry. Only the live
        // per-artifact reference retains value bytes.
        if artifact == key {
            candidates.remove(&meta.storage_reference());
        } else {
            self.verify_slot(&meta).await?;
            self.check_producer(artifact, head.object).await?;
        }
        Ok(())
    }

    async fn check_producer(&self, key: Key, object: Digest) -> Result<()> {
        let actual = self.authority.head(key).await?.ok_or(StoreError::Corrupt)?;
        require(actual.object == object || actual.object == hash_bytes(b"htlk.expired/0.1"))
    }

    async fn reclaim(
        &self,
        expected: Option<Head>,
        serial: i64,
        candidates: Candidates,
    ) -> Result<()> {
        let object = nonce()?;
        let request = Request {
            id: object,
            digest: self.deletion_digest(&candidates)?,
        };
        let ownership = Ownership::Collect(serial);
        let mut changes = BTreeMap::from([(
            gate(),
            Change {
                expected,
                ownership: Ownership::Unowned,
                object,
            },
        )]);
        for (i, id) in candidates.iter().enumerate() {
            changes.insert(
                slot(i),
                Change {
                    expected: None,
                    ownership,
                    object: *id,
                },
            );
        }
        let generation = expected
            .map_or(0, |h| h.generation)
            .checked_add(1)
            .ok_or(StoreError::Invalid)?;
        self.publish_control(request, changes).await?;
        let reservation = Head {
            generation,
            object,
            fence: 0,
            owner: None,
            eligible_ms: 0,
        };
        for id in candidates {
            self.blobs.remove(id).await?;
        }
        self.release(reservation).await
    }

    fn deletion_digest(&self, candidates: &Candidates) -> Result<Digest> {
        let value = Value::Array(vec![
            text("htlk.delete/0.1"),
            text(self.authority.namespace()),
            Value::Array(candidates.iter().map(|id| reference(Some(*id))).collect()),
        ]);
        Ok(hash_bytes(&cbor::encode(&value, &self.limits)?))
    }

    // Resolve the exact notification, not current slots, which are reusable
    // once a reservation ends. The gate CAS detects concurrent release.
    pub(super) async fn reservation(&self, id: Digest) -> Result<Candidates> {
        let r = self
            .authority
            .receipt(id)
            .await?
            .ok_or(StoreError::Corrupt)?;
        let event = self
            .authority
            .notification(r.serial)
            .await?
            .ok_or(StoreError::Corrupt)?;
        require(event.receipt == r && event.heads.get(&gate()).is_some_and(|h| h.object == id))?;
        let ids = reserved(&event.heads)?;
        require(self.deletion_digest(&ids)? == r.request.digest)?;
        Ok(ids)
    }

    async fn release(&self, reservation: Head) -> Result<()> {
        let change = Change {
            expected: Some(reservation),
            object: idle(),
            ownership: Ownership::Unowned,
        };
        let request = Request {
            id: nonce()?,
            digest: reservation.object,
        };
        self.publish_control(request, BTreeMap::from([(gate(), change)]))
            .await
    }

    async fn publish_control(
        &self,
        request: Request,
        changes: BTreeMap<Key, Change>,
    ) -> Result<()> {
        self.authority
            .confirm(Publication {
                request,
                observed_ms: 0,
                deadline_ms: None,
                processing: None,
                changes,
            })
            .await?;
        Ok(())
    }

    /// Identify an interrupted or still active collection. A reservation has
    /// no timeout: a delayed provider delete could otherwise remove a new copy.
    ///
    /// # Errors
    /// Authority unavailable.
    pub async fn pending_collection(&self) -> Result<Option<Head>> {
        Ok(self
            .authority
            .head(gate())
            .await?
            .filter(|h| h.object != idle()))
    }

    /// Retire a specific interrupted collection after the host has stopped
    /// its collector and drained all provider deletion requests. Remaining
    /// objects are reconsidered on a subsequent pass, never blindly deleted.
    ///
    /// # Errors
    /// Stale reservation, damaged evidence or authority unavailable.
    pub async fn reconcile_collection(&self, reservation: Head) -> Result<()> {
        if self.pending_collection().await? != Some(reservation) {
            return Err(StoreError::Conflict);
        }
        self.reservation(reservation.object).await?;
        self.release(reservation).await
    }
}

fn reserved(heads: &BTreeMap<Key, Head>) -> Result<Candidates> {
    require((2..=1001).contains(&heads.len()))?;
    let mut ids = Candidates::new();
    for i in 0..heads.len() - 1 {
        let id = heads.get(&slot(i)).ok_or(StoreError::Corrupt)?.object;
        require(ids.insert(id))?;
    }
    Ok(ids)
}

fn slot(i: usize) -> Key {
    Key {
        domain: Domain::Object,
        id: hash_bytes(format!("htlk.delete/0.1:{i}").as_bytes()),
    }
}

// Independent collectors observing the same page are distinct callers.
// Only the winner may receive permission to issue physical deletes.
fn nonce() -> Result<Digest> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Closed)?;
    let id = Digest::from_bytes(bytes);
    require(id != idle())?;
    Ok(id)
}
