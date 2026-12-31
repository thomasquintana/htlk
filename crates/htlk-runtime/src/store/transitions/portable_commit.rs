//! Store-independent transition preparation is shared by single and batched
//! portable decisions. Replay validates each preceding revision before CAS.
use super::*;
use crate::storage::PublicationWindow;

impl PreparedTransition {
    pub(super) async fn portable(
        &self,
        store: &Store,
        p: &portable::Handle,
        lease: &RunLease,
        execution: Option<ExecutionCommit>,
    ) -> Result<CommitReceipt, StoreError> {
        let view = p.view(lease.run_id()).await?;
        let now = store
            .coordinator_time(self.transition.context.timestamp_ms)
            .await?;
        let header = view.state().header();
        if let Some(receipt) = self.check_portable(view.state(), lease, now, execution.as_ref())? {
            return Ok(receipt);
        }
        let processing = execution.and_then(|e| e.deadline);
        check_processing(processing)?;
        let entry = self.entry(header, header.sequence, now, &store.config.limits)?;
        for blob in &self.blobs {
            store.stage_artifact(blob).await?;
        }
        let window = PublicationWindow {
            deadline_ms: self.mount_deadline()?,
            processing,
        };
        p.append(view, vec![entry], window)
            .await
            .map(|sequence| CommitReceipt { sequence })
    }

    fn mount_deadline(&self) -> Result<Option<i64>, StoreError> {
        let Some(root) = &self.transition.root else {
            return Ok(None);
        };
        let id = root.root_scope.to_string();
        let scope = self
            .transition
            .writes
            .iter()
            .find(|w| w.key.family == RecordFamily::Scope && w.key.id == id)
            .ok_or(StoreError::Invalid)?;
        let Value::Map(map) = &scope.payload else {
            return Err(StoreError::Invalid);
        };
        match map.get("deadline_ms") {
            Some(Value::Integer(at)) => Ok(Some(*at)),
            _ => Err(StoreError::Invalid),
        }
    }

    fn check_portable(
        &self,
        state: &ReplayState,
        lease: &RunLease,
        now: i64,
        execution: Option<&ExecutionCommit>,
    ) -> Result<Option<CommitReceipt>, StoreError> {
        let header = state.header();
        check_authority(header, lease, now)?;
        if execution
            .as_ref()
            .and_then(|e| e.sequence)
            .is_some_and(|s| s != header.sequence)
        {
            return Err(StoreError::Conflict);
        }
        if let Some((digest, receipt)) = state.command(self.command_id()) {
            return if digest == self.request_digest {
                Ok(Some(receipt))
            } else {
                Err(StoreError::IdempotencyConflict)
            };
        }
        self.check_header(header)?;
        for write in &self.transition.writes {
            let prior = state.record(&write.key);
            if prior.is_some_and(|r| r.final_record) {
                return Err(StoreError::Terminal);
            }
            if prior.map(|r| r.revision) != write.expected_revision {
                return Err(StoreError::Conflict);
            }
        }
        Ok(None)
    }

    pub(in crate::store) fn entry(
        &self,
        header: &RunHeader,
        after: i64,
        now: i64,
        limits: &Limits,
    ) -> Result<JournalEntry, StoreError> {
        self.check_header(header)?;
        for write in &self.transition.writes {
            check_acceptance_deadline(write, now)?;
        }
        let context = &self.transition.context;
        Ok(JournalEntry {
            run_id: header.run_id.clone(),
            sequence: after.checked_add(1).ok_or(StoreError::Invalid)?,
            event: JournalEvent::RecordsCommitted,
            record_version: "0.1",
            actor: context.actor.clone(),
            timestamp_ms: now,
            causation: context.causation.clone(),
            command_id: Some(context.command_id.clone()),
            payload: cbor::decode(&self.event_payload, limits)?,
        })
    }
}
