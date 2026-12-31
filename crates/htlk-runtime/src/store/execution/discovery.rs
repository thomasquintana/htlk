//! Stream small authority pages, retaining at most one result page. An
//! attached coordinator only resolves its selected keys.
use super::*;
use crate::storage::authority::Domain;
use std::collections::BTreeSet;

impl portable::Handle {
    pub(super) async fn parked(
        &self,
        run: &RunId,
        sequence: Option<i64>,
    ) -> Result<Option<i64>, StoreError> {
        let view = self.view(run).await?;
        let h = view.state().header();
        let at = view.state().eligible_at_ms();
        Ok((h.owner.is_none()
            && !h.status.is_terminal()
            && at > 0
            && sequence.is_none_or(|s| s == h.sequence))
        .then_some(at))
    }

    pub(super) async fn park(
        &self,
        lease: &RunLease,
        now: i64,
        sequence: i64,
        wake: i64,
        handoff: bool,
    ) -> Result<Option<i64>, StoreError> {
        let view = self.view(lease.run_id()).await?;
        let header = view.state().header();
        check_authority(header, lease, now)?;
        if header.status.is_terminal() || header.sequence != sequence {
            return Err(StoreError::Conflict);
        }
        if !handoff {
            if wake <= now {
                return Err(StoreError::Conflict);
            }
            if view
                .state()
                .records()
                .any(|r| r.key.family == RecordFamily::Attempt)
            {
                return Ok(None);
            }
        }
        self.lease_event(
            view,
            lease,
            JournalEvent::OwnershipParked,
            now,
            wake.max(now),
        )
        .await
        .map(Some)
    }

    async fn scan(&self, mut visit: impl FnMut(RunId, i64)) -> Result<(), StoreError> {
        let mut after = None;
        loop {
            let page = self.storage.authority().page(Domain::Run, after).await?;
            if page.is_empty() {
                return Ok(());
            }
            for (key, head) in page {
                after = Some(key.id);
                let manifest = self.storage.identify(key, head).await?;
                if !manifest.status.is_terminal() {
                    visit(manifest.stream.run, head.eligible_ms);
                }
            }
        }
    }

    pub(super) async fn running(
        &self,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<Vec<RunId>, StoreError> {
        let mut page = BTreeSet::new();
        self.scan(|run, _| {
            if after.is_none_or(|a| run > *a) {
                retain(&mut page, run, limit);
            }
        })
        .await?;
        let mut remaining = self.storage.limits().max_document_bytes;
        for run in &page {
            remaining = remaining
                .checked_sub(run.as_str().len() + 1)
                .ok_or(StoreError::Invalid)?;
        }
        Ok(page.into_iter().collect())
    }

    pub(super) async fn due(
        &self,
        now: i64,
        limit: usize,
        selected: Option<Vec<RunId>>,
        active: Vec<RunId>,
    ) -> Result<DueRuns, StoreError> {
        let mut page = BTreeSet::new();
        let mut visit = |run, at| {
            if !active.contains(&run) {
                retain(&mut page, (at, run), limit)
            }
        };
        if let Some(runs) = selected {
            for run in runs {
                match self.view(&run).await {
                    Ok(view) if !view.manifest().status.is_terminal() => {
                        visit(run, view.state().eligible_at_ms())
                    },
                    Ok(_) | Err(StoreError::Missing) => {},
                    Err(e) => return Err(e),
                }
            }
        } else {
            self.scan(visit).await?;
        }
        let mut result = DueRuns {
            now,
            runs: vec![],
            next_eligible: None,
        };
        let mut remaining = self.storage.limits().max_document_bytes;
        for (at, run) in page {
            if at > now {
                result.next_eligible = Some(at);
                break;
            }
            let Some(left) = remaining.checked_sub(run.as_str().len() + 1) else {
                break;
            };
            remaining = left;
            result.runs.push(run);
        }
        Ok(result)
    }
}

fn retain<T: Ord>(page: &mut BTreeSet<T>, item: T, limit: usize) {
    page.insert(item);
    if page.len() > limit {
        page.pop_last();
    }
}
