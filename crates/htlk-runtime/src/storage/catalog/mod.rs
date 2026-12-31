//! Optional administrative reporting. No execution handle owns a catalog or
//! waits for projection. A host that does not start a consumer has it disabled.
//! These summaries are not an authorization source or a recovery input.
use super::{
    PortableStore,
    authority::{Domain, Notification},
};
use crate::{records::RunStatus, store::StoreError};
use htlk_executable::digest::Digest;
mod worker;
pub use worker::{CatalogWorker, Progress};
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "postgres")]
pub use postgres::PostgresCatalog;

#[cfg(test)]
mod tests;

/// Closed projection schema. Never pass raw object bytes, provider errors,
/// owner identifiers, commands or run-supplied strings to a reporting sink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Summary {
    /// Latest registered executable and number of distinct provenance objects.
    Registration {
        /// Executable fingerprint.
        fingerprint: Digest,
        /// Immutable registration inventory.
        inventory: Digest,
        /// Distinct provenance objects.
        sources: i64,
    },
    /// Committed run status and immutable navigation references.
    Run {
        /// Opaque authority key digest, not a host-supplied name.
        key: Digest,
        /// Current executable fingerprint.
        fingerprint: Digest,
        /// Current lifecycle.
        status: RunStatus,
        /// Logical journal length.
        sequence: i64,
        /// Accepted physical publication count for this run.
        generation: i64,
        /// Manifest object digest.
        manifest: Digest,
        /// Latest checkpoint object, if present.
        checkpoint: Option<Digest>,
    },
}

/// One complete publication. A publication with no reportable changes still
/// advances the cursor. Only the authority's validated partition name is text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Projection {
    /// Authority namespace.
    pub namespace: String,
    /// Contiguous outbox serial, starting at one.
    pub serial: i64,
    /// Last visible inspection position at this serial.
    pub position: i64,
    /// Committed authority time.
    pub time_ms: i64,
    /// Allowlisted updates in stable authority-key order.
    pub updates: Vec<Summary>,
}

/// Host-owned asynchronous destination. Use a distinct instance per partition.
/// A rebuild starts at zero in an empty destination.
pub trait Catalog: Send {
    /// Return the last contiguous serial committed with its summaries.
    fn through(&mut self, namespace: &str) -> impl Future<Output = Result<i64, StoreError>> + Send;

    /// Commit one projection and its cursor atomically. Replays must be
    /// idempotent and gaps and foreign partitions must be rejected.
    fn apply(
        &mut self,
        projection: &Projection,
    ) -> impl Future<Output = Result<(), StoreError>> + Send;
}

impl PortableStore {
    /// Resolve one accepted notification to its historical administrative
    /// summaries. Reads only registration inventories and manifest headers.
    ///
    /// # Errors
    /// Invalid serial, damaged committed reference or unavailable provider.
    pub async fn catalog_event(&self, serial: i64) -> Result<Option<Projection>, StoreError> {
        let Some(event) = self.authority().notification(serial).await? else {
            return Ok(None);
        };
        let updates = self.summaries(&event).await?;
        Ok(Some(Projection {
            namespace: self.authority().namespace().into(),
            serial: event.receipt.serial,
            position: event.receipt.position,
            time_ms: event.receipt.time_ms,
            updates,
        }))
    }

    async fn summaries(&self, event: &Notification) -> Result<Vec<Summary>, StoreError> {
        let mut updates = Vec::new();
        for (&key, &head) in &event.heads {
            let summary = match key.domain {
                Domain::Run => {
                    let m = self.identify(key, head).await?;
                    Summary::Run {
                        key: key.id,
                        fingerprint: m.fingerprint,
                        status: m.status,
                        sequence: m.through,
                        generation: m.generation,
                        manifest: head.object,
                        checkpoint: m.checkpoint,
                    }
                },
                Domain::Registration => {
                    let (fingerprint, sources) =
                        self.registration_summary(key, head.object).await?;
                    Summary::Registration {
                        fingerprint,
                        inventory: head.object,
                        sources,
                    }
                },
                Domain::Binding | Domain::Object | Domain::Owner | Domain::Reference => continue,
            };
            updates.push(summary);
        }
        Ok(updates)
    }
}
