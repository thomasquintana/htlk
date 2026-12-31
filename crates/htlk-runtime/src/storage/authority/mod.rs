//! Transactional publication of immutable references. This is a trusted
//! coordination primitive, not a host command API. No value bytes enter it.
use super::valid_namespace;
use crate::{clock::CoordinatorClock, store::StoreError};
use htlk_executable::{
    cbor::{self, Limits, Value},
    digest::{Digest, hash_bytes},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Instant,
};

mod decision;
mod format;
mod history;
pub use history::{Boundary, History};
mod outbox;
pub use outbox::Notification;
pub(crate) use outbox::Offset;
#[cfg(unix)]
mod local;
#[cfg(feature = "postgres")]
mod postgres;
use decision::prepare;
use outbox::{Feed, Notification as Commit};

type Result<T> = std::result::Result<T, StoreError>;

/// Disjoint arbitration domains. Identities are opaque digests of canonical keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Domain {
    /// Execution history, advancing the inspection clock.
    Run,
    /// Separately fenced external interaction owner.
    Owner,
    /// Executable or provenance reference.
    Registration,
    /// Cross-run producer and retention arbitration.
    Reference,
    /// Staging or deletion reservation.
    Object,
    /// Host command, accounting or other compound coordination reference.
    Binding,
}

/// A scoped authority key, never the original protected identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// Kind of mutable fact.
    pub domain: Domain,
    /// Exact opaque identity within the domain.
    pub id: Digest,
}

impl Key {
    /// Derive a key from the canonical identity encoding.
    ///
    /// # Errors
    /// Returns codec errors for invalid identities or budgets.
    pub fn new(domain: Domain, identity: &Value, limits: &Limits) -> Result<Self> {
        Ok(Self {
            domain,
            id: hash_bytes(&cbor::encode(identity, limits)?),
        })
    }
}

/// Current lease credentials. The authoritative time excludes the expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lease {
    /// Opaque owner identity.
    pub owner: Digest,
    /// Monotonically increasing ownership generation.
    pub fence: i64,
}

/// Committed immutable pointer and compact coordination state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    /// Monotonic compare-and-swap revision.
    pub generation: i64,
    /// Exact immutable object digest.
    pub object: Digest,
    /// Last assigned ownership generation, retained on release.
    pub fence: i64,
    /// Current owner if any.
    pub owner: Option<Digest>,
    /// Expiry of an owned lease or next eligible time when unowned.
    pub eligible_ms: i64,
}

/// Ownership requirement applied inside the acceptance transaction.
/// Callers should reject unknown requirements rather than assume an unowned head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Ownership {
    /// Only for a fact without an active lease or a first publication.
    Unowned,
    /// Replace an unowned retention reference only if no run advanced
    /// since the consumer inventory was pinned.
    Expire(i64),
    /// Compare the deletion generation without changing it.
    Staged,
    /// Reserve unreachable objects only at the exact scanned serial.
    Collect(i64),
    /// Append only terminal evidence to an already final, pinned run.
    TerminalEvidence,
    /// Claim eligible work and increment the fence.
    Acquire {
        /// New owner.
        owner: Digest,
        /// Exclusive expiry.
        until_ms: i64,
    },
    /// An explicit host command can wake an unowned, parked run early.
    Wake {
        /// New owner.
        owner: Digest,
        /// Exclusive expiry.
        until_ms: i64,
    },
    /// Require the live lease.
    Held(Lease),
    /// Check an exact run head and live lease as a read-only participant of
    /// another publication. This never issues a run inspection position.
    Verify(Lease),
    /// Extend an unexpired lease.
    Renew(Lease, i64),
    /// Release and set a trusted wake time.
    Park(Lease, i64),
}

/// One independently versioned publication participant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    /// Current selected head, or absence on creation.
    pub expected: Option<Head>,
    /// Lease predicate.
    pub ownership: Ownership,
    /// Exact verified replacement reference.
    pub object: Digest,
}

/// Stable retry identity and digest of the complete semantic request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    /// Scoped idempotency identity.
    pub id: Digest,
    /// Request digest, independent of reconnection and transport retries.
    pub digest: Digest,
}

/// Bounded all-or-nothing set of prepared reference changes.
#[derive(Clone)]
pub struct Publication {
    /// Original request identity.
    pub request: Request,
    /// Minimum accepted time from validated immutable events.
    pub observed_ms: i64,
    /// Exclusive acceptance deadline.
    pub deadline_ms: Option<i64>,
    /// Process-local processing deadline, never serialized.
    pub processing: Option<Instant>,
    /// Distinct participants.
    pub changes: BTreeMap<Key, Change>,
}

/// Evidence of acceptance, returned unchanged on identical retries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Receipt {
    /// Request identity as accepted.
    pub request: Request,
    /// Partition-local total publication order.
    pub serial: i64,
    /// Inspection position after this publication.
    pub position: i64,
    /// Nondecreasing acceptance time.
    pub time_ms: i64,
}

#[derive(Default, Clone, Copy)]
struct Clock {
    serial: i64,
    position: i64,
    time_ms: i64,
}

#[derive(Default)]
struct View {
    history: history::Timeline,
    memory_log: Vec<Commit>,
    offsets: BTreeMap<Offset, i64>,
    clock: Clock,
    heads: BTreeMap<Key, Head>,
    receipts: BTreeMap<Digest, Receipt>,
}

impl View {
    fn page(&self, domain: Domain, after: Option<Digest>) -> Vec<(Key, Head)> {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let start = match after {
            Some(id) => Excluded(Key { domain, id }),
            None => Included(Key {
                domain,
                id: Digest::from_bytes([0; 32]),
            }),
        };
        self.heads
            .range((start, Unbounded))
            .take_while(|(key, _)| key.domain == domain)
            .take(128)
            .map(|(k, h)| (*k, *h))
            .collect()
    }

    fn apply(&mut self, commit: Commit) {
        if commit.heads.is_empty() {
            return;
        }
        let receipt = commit.receipt;
        self.clock = Clock {
            serial: receipt.serial,
            position: receipt.position,
            time_ms: receipt.time_ms,
        };
        self.history.record(&commit);
        self.heads.extend(commit.heads);
        self.receipts.insert(receipt.request.id, receipt);
    }
}

trait Backend: Send + Sync + Feed {
    fn history(&self, query: History, position: i64) -> Result<Vec<Boundary>>;

    fn page(&self, domain: Domain, after: Option<Digest>) -> Result<Vec<(Key, Head)>>;

    fn head(&self, key: Key) -> Result<Option<Head>>;

    fn receipt(&self, id: Digest) -> Result<Option<Receipt>>;

    fn publish(&self, proposal: Publication, clock: &dyn CoordinatorClock) -> Result<Receipt>;
}

/// Trusted authority for one atomic workload partition. Blocking storage calls
/// run off the async worker. A cancelled publication may still commit.
#[derive(Clone)]
pub struct ExecutionAuthority {
    pub(super) durable: bool,
    namespace: Arc<str>,
    backend: Arc<dyn Backend>,
    clock: Arc<dyn CoordinatorClock>,
}

impl ExecutionAuthority {
    pub(crate) async fn now(&self, observed: i64) -> Result<i64> {
        let (_, _, last) = self.coordinates().await?;
        let now = self.clock.now_ms().map_err(|_| StoreError::Closed)?;
        if now < 0 || observed < 0 || observed > now.max(last) {
            return Err(StoreError::Invalid);
        }
        Ok(last.max(now))
    }

    pub(crate) async fn page(
        &self,
        domain: Domain,
        after: Option<Digest>,
    ) -> Result<Vec<(Key, Head)>> {
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || backend.page(domain, after))
            .await
            .map_err(|_| StoreError::Closed)?
    }

    /// Create an ephemeral coordination domain for tests.
    ///
    /// # Errors
    /// Returns invalid for a nonportable namespace.
    pub fn ephemeral(namespace: &str, clock: Arc<dyn CoordinatorClock>) -> Result<Self> {
        let mut result = Self::bind(namespace, Arc::new(Mutex::<View>::default()), clock)?;
        result.durable = false;
        Ok(result)
    }

    fn bind(
        namespace: &str,
        backend: Arc<dyn Backend>,
        clock: Arc<dyn CoordinatorClock>,
    ) -> Result<Self> {
        if !valid_namespace(namespace) {
            return Err(StoreError::Invalid);
        }
        Ok(Self {
            durable: true,
            namespace: namespace.into(),
            backend,
            clock,
        })
    }

    /// Persistent partition name.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Read the current committed pointer.
    ///
    /// # Errors
    /// Returns provider and integrity failures.
    pub async fn head(&self, key: Key) -> Result<Option<Head>> {
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || backend.head(key))
            .await
            .map_err(|_| StoreError::Closed)?
    }

    /// Look up a potentially ambiguous publication without dispatching effects.
    ///
    /// # Errors
    /// Rejects changed semantics under an existing request identity.
    pub async fn reconcile(&self, request: Request) -> Result<Option<Receipt>> {
        decision::reconcile(self.receipt(request.id).await?, request)
    }

    pub(crate) async fn receipt(&self, id: Digest) -> Result<Option<Receipt>> {
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || backend.receipt(id))
            .await
            .map_err(|_| StoreError::Closed)?
    }

    /// Submit exactly once. On transport ambiguity only the original durable
    /// receipt permits the caller to continue, including after a lost dispatch claim.
    pub(crate) async fn confirm(&self, proposal: Publication) -> Result<Receipt> {
        let request = proposal.request;
        match self.publish(proposal).await {
            Err(StoreError::CommitUnknown) => self
                .reconcile(request)
                .await
                .map_err(|_| StoreError::CommitUnknown)?
                .ok_or(StoreError::CommitUnknown),
            result => result,
        }
    }

    /// Compare and publish verified references, never raw payloads. Callers
    /// must preserve staging protection through reconciliation on uncertainty.
    ///
    /// # Errors
    /// Invalid, raced, fenced, expired or ambiguous publications fail closed.
    pub async fn publish(&self, proposal: Publication) -> Result<Receipt> {
        if proposal.changes.is_empty() || proposal.changes.len() > 4096 || proposal.observed_ms < 0
        {
            return Err(StoreError::Invalid);
        }
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.backend.publish(proposal, &*this.clock))
            .await
            .map_err(|_| StoreError::CommitUnknown)?
    }
}

impl Backend for Mutex<View> {
    fn history(&self, query: History, position: i64) -> Result<Vec<Boundary>> {
        Ok(self
            .lock()
            .map_err(|_| StoreError::Closed)?
            .history
            .select(query, position))
    }

    fn page(&self, domain: Domain, after: Option<Digest>) -> Result<Vec<(Key, Head)>> {
        Ok(self
            .lock()
            .map_err(|_| StoreError::Closed)?
            .page(domain, after))
    }

    fn head(&self, key: Key) -> Result<Option<Head>> {
        Ok(self
            .lock()
            .map_err(|_| StoreError::Closed)?
            .heads
            .get(&key)
            .copied())
    }

    fn receipt(&self, id: Digest) -> Result<Option<Receipt>> {
        Ok(self
            .lock()
            .map_err(|_| StoreError::Closed)?
            .receipts
            .get(&id)
            .copied())
    }

    fn publish(&self, proposal: Publication, clock: &dyn CoordinatorClock) -> Result<Receipt> {
        let mut view = self.lock().map_err(|_| StoreError::Closed)?;
        let commit = prepare(&view, &proposal, clock)?;
        let receipt = commit.receipt;
        if !commit.heads.is_empty() {
            view.memory_log.push(commit.clone());
        }
        view.apply(commit);
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests;
