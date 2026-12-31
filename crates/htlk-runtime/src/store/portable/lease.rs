//! Lease changes use the same committed prefix and fenced publication as decisions.
use super::{Handle, Store, StoreError};
use crate::{
    identity::RunId,
    storage::{Barrier, PublicationWindow, RunView},
    store::{
        Acquisition, JournalEntry, JournalEvent, Renewal, RunLease, check_authority,
        check_lease_times,
    },
};
use htlk_executable::cbor::Value;
use htlk_executable::digest::Digest;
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
        self.claim(view, owner, now, expiry, Barrier::Automatic)
            .await
    }

    async fn claim(
        &self,
        view: Arc<RunView>,
        owner: String,
        now: i64,
        expiry: i64,
        barrier: Barrier,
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
        let entry = ownership(
            view.manifest().through,
            &lease,
            JournalEvent::OwnershipAcquired,
            now,
            expiry,
        )?;
        self.publish(view, vec![entry], Default::default(), barrier)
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
        let entry = ownership(view.manifest().through, lease, event, now, until)?;
        self.append(view, vec![entry], PublicationWindow::default())
            .await
    }
}

pub(in crate::store) fn ownership(
    through: i64,
    lease: &RunLease,
    event: JournalEvent,
    now: i64,
    until: i64,
) -> Result<JournalEntry, StoreError> {
    Ok(JournalEntry {
        run_id: lease.run_id.clone(),
        sequence: through.checked_add(1).ok_or(StoreError::Invalid)?,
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
    })
}

impl Store {
    /// Checkpoint and release an exact committed run for a trusted coordinator
    /// handoff. Stop local work first. Transfer the returned manifest digest and
    /// run ID, never the lease. The destination must use the same authority.
    ///
    /// # Errors
    /// Unsupported store, changed sequence, terminal state, expired lease, or
    /// unconfirmed publication. Reconcile with [`Self::suspended_manifest`].
    pub async fn suspend_run(
        &self,
        lease: &RunLease,
        sequence: i64,
        observed: i64,
    ) -> Result<Digest, StoreError> {
        let p = self.partition()?.ok_or(StoreError::Invalid)?;
        let view = p.view(lease.run_id()).await?;
        let h = view.state().header();
        let now = p
            .storage
            .authority()
            .now(observed)
            .await?
            .max(h.last_time_ms);
        check_authority(h, lease, now)?;
        if h.status.is_terminal() || h.sequence != sequence {
            return Err(StoreError::Conflict);
        }
        let entry = ownership(
            view.manifest().through,
            lease,
            JournalEvent::OwnershipParked,
            now,
            i64::MAX,
        )?;
        let accepted = p
            .publish(view, vec![entry], Default::default(), Barrier::Suspend)
            .await?;
        Ok(accepted.head().object)
    }

    /// Find the current suspended boundary, including after a lost acknowledgment.
    ///
    /// # Errors
    /// Not portable, unavailable authority, missing or damaged run.
    pub async fn suspended_manifest(&self, run: &RunId) -> Result<Option<Digest>, StoreError> {
        let p = self.partition()?.ok_or(StoreError::Invalid)?;
        p.view(run).await?.suspension().await
    }

    /// Claim an exact suspended manifest under a new fence. The manifest digest
    /// is a comparison value, not a grant. Ordinary runtime recovery and current
    /// policy checks still precede execution. Existing deadlines are absolute.
    ///
    /// # Errors
    /// Unsupported store, stale handoff, invalid lease, damaged history or race.
    pub async fn resume_run(
        &self,
        run: &RunId,
        manifest: Digest,
        owner: String,
        observed: i64,
        expiry: i64,
    ) -> Result<RunLease, StoreError> {
        self.check_text(&owner)?;
        let p = self.partition()?.ok_or(StoreError::Invalid)?;
        let now = p.storage.authority().now(observed).await?;
        check_lease_times(now, expiry)?;
        let view = Arc::new(p.storage.suspended_view(run, manifest).await?);
        p.claim(view, owner, now, expiry, Barrier::Resume(manifest))
            .await
    }
}
