//! Lease changes use the same committed prefix and fenced publication as decisions.
use super::{Handle, StoreError};
use crate::{
    identity::RunId,
    storage::{PublicationWindow, RunView},
    store::{Acquisition, JournalEntry, JournalEvent, Renewal, RunLease, check_authority},
};
use htlk_executable::cbor::Value;
use std::sync::Arc;

impl Handle {
    pub(in crate::store) async fn acquire(
        &self,
        run: &RunId,
        owner: String,
        now: i64,
        expiry: i64,
        mode: Acquisition,
    ) -> Result<RunLease, StoreError> {
        let view = self.view(run).await?;
        let h = view.state().header();
        let now = now.max(h.last_time_ms);
        if h.status.is_terminal() {
            return Err(StoreError::Terminal);
        }
        if mode == Acquisition::Parked && (h.owner.is_some() || view.state().eligible_at_ms() == 0)
        {
            return Err(StoreError::Fenced);
        }
        if mode == Acquisition::Due && view.state().eligible_at_ms() > now {
            return Err(StoreError::Fenced);
        }
        self.claim(view, owner, now, expiry).await
    }

    async fn claim(
        &self,
        view: Arc<RunView>,
        owner: String,
        now: i64,
        expiry: i64,
    ) -> Result<RunLease, StoreError> {
        let h = view.state().header();
        if h.expires_at_ms.is_some_and(|old| old > now) {
            return Err(StoreError::Fenced);
        }
        if expiry <= now {
            return Err(StoreError::Invalid);
        }
        let lease = RunLease {
            run_id: h.run_id.clone(),
            owner,
            fence: h.fence.checked_add(1).ok_or(StoreError::Invalid)?,
        };
        self.lease_event(view, &lease, JournalEvent::OwnershipAcquired, now, expiry)
            .await?;
        Ok(lease)
    }

    pub(in crate::store) async fn renew(
        &self,
        lease: &RunLease,
        now: i64,
        renewal: Renewal,
    ) -> Result<(), StoreError> {
        let view = self.view(lease.run_id()).await?;
        let h = view.state().header();
        let now = now.max(h.last_time_ms);
        check_authority(h, lease, now)?;
        if h.status.is_terminal() {
            return Err(StoreError::Terminal);
        }
        let expiry = match renewal {
            Renewal::Expiry(expiry) => expiry,
            Renewal::Duration(duration) => now.saturating_add(duration),
        };
        if expiry <= now || h.expires_at_ms.is_some_and(|old| expiry < old) {
            return Err(StoreError::Invalid);
        }
        self.lease_event(view, lease, JournalEvent::OwnershipRenewed, now, expiry)
            .await
            .map(|_| ())
    }

    pub(in crate::store) async fn lease_event(
        &self,
        view: Arc<RunView>,
        lease: &RunLease,
        event: JournalEvent,
        now: i64,
        until: i64,
    ) -> Result<i64, StoreError> {
        let entry = JournalEntry {
            run_id: lease.run_id.clone(),
            sequence: view
                .manifest()
                .through
                .checked_add(1)
                .ok_or(StoreError::Invalid)?,
            event,
            record_version: "0.1",
            actor: lease.owner.clone(),
            timestamp_ms: now,
            causation: "ownership".into(),
            command_id: None,
            payload: Value::Array(vec![
                Value::Text(lease.owner.clone()),
                Value::Integer(lease.fence),
                Value::Integer(until),
            ]),
        };
        self.append(view, vec![entry], PublicationWindow::default())
            .await
    }
}
