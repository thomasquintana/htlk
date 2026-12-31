//! One immutable owner projection per committed operation. The owner head
//! serializes budget and claim predicates. A run owner additionally compares
//! the exact live execution head, even for operations with no run writes.
use super::*;
use crate::storage::{
    PortableStore,
    authority::{Change, Domain, Head, Key, Lease, Ownership, Publication, Request},
    codec::{
        Index, IndexKey, Stream, digest, fields, number, optional, positive, reference, require,
        string, text,
    },
};
use htlk_executable::cbor::Value::{Array, Integer, Null};
use std::collections::BTreeMap;
mod claims;
mod epochs;
mod events;
mod graph;
pub(super) mod history;
pub(crate) use history::owner as run_owner;
mod interaction;
pub(super) use interaction::{origin, origin_value};
mod late;
mod receive;
mod response;

type Result<T> = std::result::Result<T, StoreError>;

/// Only retry a rejected compare-and-publish. Preparation may read immutable
/// evidence and stage objects, but must never call a provider operation.
pub(super) async fn transact<'a, T, F: Future<Output = Result<(Ledger<'a>, T)>>>(
    mut prepare: impl FnMut() -> F,
) -> Result<T> {
    for _ in 0..16 {
        let (ledger, result) = prepare().await?;
        if ledger.root == ledger.original {
            return Ok(result);
        }
        match ledger.commit().await {
            Err(StoreError::Conflict) => continue,
            verdict => return verdict.map(|()| result),
        }
    }
    Err(StoreError::Conflict)
}

pub(super) struct Ledger<'a> {
    pub(super) store: PortableStore,
    pub(super) owner: &'a McpOwner,
    stream: Stream,
    head: Option<Head>,
    root: Option<Digest>,
    original: Option<Digest>,
    generation: i64,
    pub(super) now: i64,
    changes: BTreeMap<Key, Change>,
    ownership: Ownership,
    deadline: Option<i64>,
    view: Option<std::sync::Arc<crate::storage::RunView>>,
    entry: Option<JournalEntry>,
}

pub(crate) struct OwnerProjection {
    pub revision: i64,
    pub generation: i64,
    pub root: Digest,
}

impl OwnerProjection {
    pub(crate) fn parse(namespace: &str, key: Digest, value: &Value) -> Result<Self> {
        let [kind, ns, owner, revision, _, generation, root] = fields(value)?;
        require(kind == &text("htlk.owner/0.1") && ns == &text(namespace))?;
        require(owner == &reference(Some(key)))?;
        Ok(Self {
            revision: positive(revision)?,
            generation: positive(generation)?,
            root: digest(root)?,
        })
    }
}

fn key(owner: &McpOwner) -> Key {
    Key {
        domain: Domain::Owner,
        id: owner.key(),
    }
}

impl<'a> Ledger<'a> {
    pub(super) async fn edit<T, F: Future<Output = Result<(Self, T)>>>(
        p: &'a portable::Handle,
        owner: &'a McpOwner,
        now: i64,
        prepare: impl Fn(Self) -> F,
    ) -> Result<T> {
        // Keep the provider and publication futures off the session driver's stack.
        Box::pin(transact(|| async {
            prepare(Self::live(p, owner, now).await?).await
        }))
        .await
    }

    pub(super) async fn evidence(
        p: &'a portable::Handle,
        owner: &'a McpOwner,
        now: i64,
    ) -> Result<Self> {
        let mut ledger = Self::read(p, owner).await?;
        ledger.head.ok_or(StoreError::Missing)?;
        ledger.ownership = Ownership::TerminalEvidence;
        ledger.now = ledger.store.authority().now(now).await?;
        Ok(ledger)
    }

    pub(super) async fn read(p: &'a portable::Handle, owner: &'a McpOwner) -> Result<Self> {
        let store = p.storage.stage().await?;
        let head = store.authority().head(key(owner)).await?;
        let stream = Stream {
            namespace: store.authority().namespace().into(),
            run: RunId::new(format!("owner:{}", owner.key()), store.limits())
                .map_err(StoreError::invalid)?,
        };
        let mut ledger = Self {
            store,
            owner,
            stream,
            head,
            root: None,
            original: None,
            generation: 0,
            now: 0,
            changes: BTreeMap::new(),
            ownership: Ownership::Unowned,
            deadline: None,
            view: None,
            entry: None,
        };
        if let Some(h) = head {
            ledger.restore(h).await?;
        }
        Ok(ledger)
    }

    async fn restore(&mut self, h: Head) -> Result<()> {
        let value = self.load(h.object).await?;
        let pin = OwnerProjection::parse(&self.stream.namespace, self.owner.key(), &value)?;
        require(pin.revision == h.generation)?;
        self.generation = pin.generation;
        self.root = Some(pin.root);
        self.original = self.root;
        Ok(())
    }

    pub(super) async fn live(
        p: &'a portable::Handle,
        owner: &'a McpOwner,
        observed: i64,
    ) -> Result<Self> {
        Self::authorized(p, owner, observed, false).await
    }

    async fn authorized(
        p: &'a portable::Handle,
        owner: &'a McpOwner,
        observed: i64,
        register: bool,
    ) -> Result<Self> {
        for _ in 0..16 {
            let mut ledger = Self::read(p, owner).await?;
            ledger.authorize(p, observed, register).await?;
            // Pin both projections at the run read. Otherwise a concurrent
            // coupled commit can pair a pending owner request with an already
            // charged reservation, before the final CAS can detect the race.
            if ledger.view.is_none() || p.storage.authority().head(key(owner)).await? == ledger.head
            {
                return Ok(ledger);
            }
        }
        Err(StoreError::Conflict)
    }

    async fn authorize(
        &mut self,
        p: &portable::Handle,
        observed: i64,
        register: bool,
    ) -> Result<()> {
        self.now = self.store.authority().now(observed).await?;
        match self.owner.scope() {
            McpOwnerScope::Host(_) => {
                self.ownership = Ownership::Held(self.check_host()?);
            },
            McpOwnerScope::Run(run) => {
                self.verify_run(p, run).await?;
                if register && self.generation <= self.owner.generation() {
                    self.generation = self.owner.generation();
                }
            },
        }
        if self.generation != self.owner.generation() {
            return Err(StoreError::Fenced);
        }
        Ok(())
    }

    fn host_lease(&self) -> Lease {
        Lease {
            owner: self.owner.key(),
            fence: self.owner.generation(),
        }
    }

    fn check_host(&self) -> Result<Lease> {
        let h = self.head.ok_or(StoreError::Missing)?;
        let lease = self.host_lease();
        if h.owner != Some(lease.owner) || h.fence != lease.fence || self.now >= h.eligible_ms {
            return Err(StoreError::Fenced);
        }
        Ok(lease)
    }

    async fn verify_run(&mut self, p: &portable::Handle, run: &RunId) -> Result<()> {
        let view = p.view(run).await?;
        let state = view.state();
        let header = state.header();
        let h = view.head();
        if header.status.is_terminal()
            || self.owner.generation() != h.fence
            || self.now >= h.eligible_ms
        {
            return Err(StoreError::Fenced);
        }
        let scope = state
            .record(&RecordKey {
                family: RecordFamily::Scope,
                id: header.root_scope.to_string(),
            })
            .ok_or(StoreError::Missing)?;
        if map(&scope.payload)?.get("principal") != Some(&text(self.owner.host().principal())) {
            return Err(StoreError::Fenced);
        }
        let lease = Lease {
            owner: h.owner.ok_or(StoreError::Fenced)?,
            fence: h.fence,
        };
        let key = Key::new(Domain::Run, &text(run.as_str()), self.store.limits())?;
        self.view = Some(view);
        self.changes.insert(
            key,
            Change {
                expected: Some(h),
                object: h.object,
                ownership: Ownership::Verify(lease),
            },
        );
        Ok(())
    }

    fn index(&self) -> Result<Index<'_>> {
        Index::new(
            &self.stream,
            self.store.blobs(),
            self.store.limits(),
            64,
            32,
        )
    }

    async fn load(&self, object: Digest) -> Result<Value> {
        let bytes = self.store.blobs().get(object, None).await?;
        Ok(cbor::decode(&bytes, self.store.limits())?)
    }

    async fn put(&self, value: &Value) -> Result<Digest> {
        let bytes = cbor::encode(value, self.store.limits())?;
        Ok(self.store.blobs().put(bytes).await?)
    }

    pub(super) async fn get(&self, domain: &str, id: &str) -> Result<Option<Value>> {
        let Some(root) = self.root else {
            return Ok(None);
        };
        let Some(object) = self
            .index()?
            .get(root, IndexKey::Evidence(domain, id))
            .await?
        else {
            return Ok(None);
        };
        self.load(object).await.map(Some)
    }

    pub(super) async fn set(&mut self, domain: &str, id: &str, value: Value) -> Result<()> {
        let target = self.put(&value).await?;
        self.root = Some(self.index()?.project(self.root, domain, id, target).await?);
        Ok(())
    }

    async fn allocate(&mut self, name: &str) -> Result<i64> {
        let key = Key::new(Domain::Binding, &text(name), self.store.limits())?;
        let (expected, previous) = match self.changes.get(&key) {
            Some(change) => (change.expected, Some(change.object)),
            None => {
                let head = self.store.authority().head(key).await?;
                (head, head.map(|h| h.object))
            },
        };
        let n = match previous {
            None => 1,
            Some(d) => self
                .counter(name, d)
                .await?
                .checked_add(1)
                .ok_or(StoreError::Invalid)?,
        };
        let object = self.put(&Array(vec![text(name), Integer(n)])).await?;
        self.changes.insert(
            key,
            Change {
                expected,
                object,
                ownership: Ownership::Unowned,
            },
        );
        Ok(n)
    }

    async fn counter(&self, name: &str, d: Digest) -> Result<i64> {
        let value = self.load(d).await?;
        let [tag, n] = fields(&value)?;
        require(tag == &text(name))?;
        positive(n)
    }

    async fn proposal(mut self) -> Result<Publication> {
        self.store.blobs().flush_indexes().await?;
        let revision = self
            .head
            .map_or(0, |h| h.generation)
            .checked_add(1)
            .ok_or(StoreError::Invalid)?;
        let object = self
            .put(&Array(vec![
                text("htlk.owner/0.1"),
                text(&self.stream.namespace),
                reference(Some(self.owner.key())),
                Integer(revision),
                reference(self.head.map(|h| h.object)),
                Integer(self.generation),
                reference(Some(self.root.ok_or(StoreError::Invalid)?)),
            ]))
            .await?;
        self.changes.insert(
            key(self.owner),
            Change {
                expected: self.head,
                object,
                ownership: self.ownership,
            },
        );
        // Distinct callers must not share the authority to dispatch merely
        // because they submitted identical claims against one predecessor.
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| StoreError::Closed)?;
        let request = Request {
            id: Digest::from_bytes(bytes),
            digest: object,
        };
        let proposal = Publication {
            request,
            changes: self.changes,
            observed_ms: self.now,
            deadline_ms: self.deadline,
            processing: None,
        };
        match self.entry {
            None => Ok(proposal),
            Some(entry) => {
                let view = self.view.ok_or(StoreError::Invalid)?;
                std::sync::Arc::unwrap_or_clone(view)
                    .couple(&self.store, entry, proposal)
                    .await
            },
        }
    }

    async fn commit(self) -> Result<()> {
        let store = self.store.clone();
        let proposal = self.proposal().await?;
        store.commit_staged(proposal).await.map(|_| ())
    }
}
