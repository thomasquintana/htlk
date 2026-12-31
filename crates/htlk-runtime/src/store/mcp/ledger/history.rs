//! Select protection by origin without opening any request, reply or unrelated
//! callback. Recovery instead verifies the complete two-way reservation set.
use super::super::history::merge_labels;
use super::*;
use crate::identity::{AttemptId, InvocationId};
use crate::storage::RunView;

pub(crate) fn owner(state: &ReplayState, limits: &Limits) -> Result<McpOwner> {
    let h = state.header();
    let scope = state
        .record(&RecordKey {
            family: RecordFamily::Scope,
            id: h.root_scope.to_string(),
        })
        .ok_or(StoreError::Corrupt)?;
    let name = string(field(map(&scope.payload)?, "principal")?)?;
    let host = HostContext::new(name.into(), limits).map_err(StoreError::corrupt)?;
    McpOwner::new(
        host,
        McpOwnerScope::Run(h.run_id.clone()),
        h.fence.max(1),
        limits,
    )
    .map_err(StoreError::corrupt)
}

fn domain(invocation: Option<InvocationId>, attempt: Option<AttemptId>) -> String {
    format!(
        "linked:{}:{}",
        invocation.map_or_else(String::new, |i| i.to_string()),
        attempt.map_or_else(String::new, |i| i.to_string())
    )
}

pub(in crate::store::mcp) async fn metadata(
    p: &portable::Handle,
    run: &RunId,
    invocation: Option<InvocationId>,
    attempt: Option<AttemptId>,
    size: usize,
) -> Result<(Vec<Digest>, SecurityLabels)> {
    let view = p.view(run).await?;
    let owner = owner(view.state(), p.storage.limits())?;
    let ledger = Ledger::read(p, &owner).await?;
    ledger.protection(&domain(invocation, attempt), size).await
}

pub(in crate::store::mcp) async fn validate(
    p: &portable::Handle,
    run: &RunId,
    size: usize,
) -> Result<()> {
    for _ in 0..16 {
        let view = p.view(run).await?;
        let owner = owner(view.state(), p.storage.limits())?;
        let ledger = Ledger::read(p, &owner).await?;
        // A concurrent coupled publication may have split our reads. The
        // generation comparison pins both domains at the owner read.
        if p.storage.current(run).await? == view.head() {
            return ledger.validate_history(&view, size).await;
        }
    }
    Err(StoreError::Conflict)
}

impl Ledger<'_> {
    pub(super) async fn link(
        &mut self,
        r: &McpStoredInteraction,
        protection: Digest,
    ) -> Result<()> {
        let Some(origin) = &r.origin else {
            return Ok(());
        };
        let id = r.id.to_string();
        for invocation in [None, Some(origin.invocation_id)] {
            for attempt in [None, Some(origin.attempt_id)] {
                let kind = domain(invocation, attempt);
                self.root = Some(
                    self.index()?
                        .project(self.root, &kind, &id, protection)
                        .await?,
                );
            }
        }
        Ok(())
    }

    async fn protection(&self, kind: &str, size: usize) -> Result<(Vec<Digest>, SecurityLabels)> {
        let mut ids = vec![];
        let mut labels = SecurityLabels::default();
        let Some(root) = self.root else {
            return Ok((ids, labels));
        };
        let index = self.index()?;
        let mut retained = 0;
        loop {
            let page = self.ids(kind, ids.last().copied(), size).await?;
            if page.is_empty() {
                return Ok((ids, labels));
            }
            for id in page {
                let key = IndexKey::Evidence(kind, &id.to_string());
                let target = index.get(root, key).await?.ok_or(StoreError::Corrupt)?;
                let bytes = self.store.blobs().get(target, None).await?;
                labels = merge_labels(labels, &bytes, &mut retained, self.store.limits())?;
                ids.push(id);
            }
        }
    }

    async fn validate_history(&self, view: &RunView, size: usize) -> Result<()> {
        let state = view.state();
        let mut after = None;
        let mut counts = Counts::default();
        loop {
            let page = self.ids("interaction", after, size).await?;
            if page.is_empty() {
                break;
            }
            for id in page {
                let r = self.record(id).await?;
                let reserved = self.validate_link(state, &r).await?;
                counts.add(&r, reserved);
                after = Some(id);
            }
        }
        counts.verify(self, state).await
    }

    async fn validate_link(&self, state: &ReplayState, r: &McpStoredInteraction) -> Result<bool> {
        if let Some(id) = r.parent_interaction {
            let parent = self.record(id).await?;
            run::validate_parent(&parent, r)?;
        }
        let session = self.session(r.session).await?;
        require(session.generation == r.generation)?;
        run::validate_from(
            run::Source::Pinned(state, &session),
            self.owner,
            r,
            self.store.limits(),
        )
    }
}

#[derive(Default)]
struct Counts {
    reservations: usize,
    records: u64,
    calls: u64,
    outstanding: u64,
}

impl Counts {
    fn add(&mut self, r: &McpStoredInteraction, reserved: bool) {
        self.reservations += usize::from(reserved);
        self.records += 1;
        self.calls += u64::from(r.call_charged);
        self.outstanding += u64::from(r.outstanding);
    }

    async fn verify(&self, ledger: &Ledger<'_>, state: &ReplayState) -> Result<()> {
        let reservations = state
            .records()
            .filter(|r| {
                r.key.family == RecordFamily::Reservation && r.key.id.starts_with("client:")
            })
            .count();
        require(self.reservations == reservations)?;
        if ledger.head.is_none() {
            return require(self.records == 0);
        }
        let usage = ledger.usage().await?;
        require(usage.calls_spent == self.calls && usage.outstanding == self.outstanding)?;
        let n = ledger
            .get("totals", "interactions")
            .await?
            .unwrap_or(Integer(0));
        require(n == Integer(self.records as i64))
    }
}
