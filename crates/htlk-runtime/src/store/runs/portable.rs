//! Prepare a complete creation batch and independently check aliased inputs.
use super::*;
use crate::{
    storage::{PublicationWindow, codec::Batch},
    store::portable::Handle,
};

impl Publication {
    pub(super) async fn portable(
        self,
        store: &Store,
        handle: &Handle,
        time: AdmissionTime,
        slot: Option<InitialLease>,
    ) -> Result<RunId, StoreError> {
        let (observed, deadline) = match time {
            AdmissionTime::Relative(now) => (now, None),
            AdmissionTime::Absolute {
                not_after_ms,
                observed,
                clock,
            } => (
                clock.now_ms().map_err(StoreError::invalid)?.max(observed),
                Some(not_after_ms),
            ),
        };
        let now = store.coordinator_time(observed).await?;
        if let Some(old) = handle
            .storage
            .start_receipt(&self.request, now, deadline.is_some())
            .await?
        {
            return Ok(old);
        }
        if deadline.is_some_and(|d| d <= now) {
            return Err(StoreError::Deadline(FailureCode::Timeout));
        }
        self.admit_portable(store, handle, now, deadline, slot)
            .await
    }

    async fn admit_portable(
        self,
        store: &Store,
        handle: &Handle,
        now: i64,
        deadline: Option<i64>,
        slot: Option<InitialLease>,
    ) -> Result<RunId, StoreError> {
        let mut batch = self.creation(now, deadline)?;
        self.staged(store, now).await?;
        let run = self.prepared.run_id.clone();
        let window = PublicationWindow {
            deadline_ms: deadline,
            processing: None,
        };
        let claim = slot
            .filter(|s| !s.accepted.is_closed())
            .map(|slot| slot.claim(store, &run, now, &mut batch))
            .transpose()?;
        match handle.storage.admit(run.clone(), batch, window).await {
            Ok((view, _)) => {
                handle.remember(Arc::new(view));
                if let Some((slot, lease)) = claim {
                    let inputs = self.initial_inputs(now, slot.input_budget);
                    let _ = slot.accepted.send((lease, inputs));
                }
                Ok(run)
            },
            Err(StoreError::Conflict) => handle
                .storage
                .start_receipt(&self.request, now, deadline.is_some())
                .await?
                .ok_or(StoreError::Conflict),
            Err(StoreError::Fenced) if deadline.is_some() => {
                Err(StoreError::Deadline(FailureCode::Timeout))
            },
            Err(error) => Err(error),
        }
    }

    // Only inline inputs belong to this proposal. Never resolve an alias
    // merely to prime the worker, or make admission depend on cache space.
    fn initial_inputs(self, now: i64, budget: usize) -> InitialInputs {
        let mut inputs = InitialInputs::default();
        for artifact in self.prepared.artifacts {
            let Ok(metadata) = artifact.metadata_at(now) else {
                continue;
            };
            let Ok(value) = metadata.to_value(&self.limits) else {
                continue;
            };
            let Ok(encoded) = cbor::encode(&value, &self.limits) else {
                continue;
            };
            let cost = encoded
                .len()
                .saturating_add(artifact.bytes().len())
                .saturating_add(256);
            if cost <= budget.saturating_sub(inputs.bytes) {
                inputs.bytes += cost;
                inputs
                    .values
                    .insert(metadata.artifact_id(), (metadata, artifact.into_bytes()));
            }
        }
        inputs
    }

    async fn staged(&self, store: &Store, now: i64) -> Result<(), StoreError> {
        let mut staged = std::collections::BTreeMap::new();
        for artifact in &self.prepared.artifacts {
            store.propose_artifact(artifact).await?;
            staged.insert(
                artifact.metadata().artifact_id(),
                artifact.metadata_at(now).map_err(StoreError::invalid)?,
            );
        }
        self.verify_inputs(store, staged).await
    }

    async fn verify_inputs(
        &self,
        store: &Store,
        mut staged: std::collections::BTreeMap<ArtifactId, crate::artifact::ArtifactMetadata>,
    ) -> Result<(), StoreError> {
        for (_, entry) in self.prepared.inputs.entries() {
            if let ManifestEntry::Value {
                artifact_id,
                content_digest,
                security_labels,
            } = entry
            {
                let meta = match staged.remove(artifact_id) {
                    Some(m) => m,
                    None => store.artifact_metadata(*artifact_id).await?,
                };
                if meta.content_digest() != *content_digest
                    || meta.security_labels() != security_labels
                {
                    return Err(StoreError::Corrupt);
                }
            }
        }
        Ok(())
    }

    fn creation(&self, now: i64, deadline: Option<i64>) -> Result<Batch, StoreError> {
        let r = &self.request;
        let p = &self.prepared;
        let created = Value::Array(vec![
            Value::Text(p.fingerprint.to_string()),
            Value::Text(p.root()?.to_string()),
        ]);
        let mut transition = self.initial_transition(now, deadline)?;
        let body = transitions::transition_body(&mut transition, &self.limits)?;
        let host = Value::Array(vec![
            Value::Text(r.principal.clone()),
            Value::Text(r.method.clone()),
            Value::Text(r.target.clone()),
            Value::Text(r.key.clone()),
            Value::Text(r.digest.to_string()),
            Value::Integer(self.expiry(now)?),
        ]);
        let entry = |sequence, event, command_id, payload| JournalEntry {
            run_id: p.run_id.clone(),
            sequence,
            event,
            record_version: "0.1",
            actor: r.principal.clone(),
            timestamp_ms: now,
            causation: r.method.clone(),
            command_id,
            payload,
        };
        Ok(Batch {
            id: "start".into(),
            entries: vec![
                entry(1, JournalEvent::RunCreated, None, created),
                entry(
                    2,
                    JournalEvent::RunInitialized,
                    Some(r.key.clone()),
                    Value::Array(vec![body, host]),
                ),
            ],
        })
    }
}

impl InitialLease {
    fn claim(
        self,
        store: &Store,
        run: &RunId,
        now: i64,
        batch: &mut Batch,
    ) -> Result<(Self, RunLease), StoreError> {
        let until = now.saturating_add(self.duration);
        check_lease_times(now, until)?;
        store.check_text(&self.owner)?;
        let lease = RunLease {
            run_id: run.clone(),
            owner: self.owner.clone(),
            fence: 1,
        };
        batch.entries.push(crate::store::portable::lease::ownership(
            2,
            &lease,
            JournalEvent::OwnershipAcquired,
            now,
            until,
        )?);
        Ok((self, lease))
    }
}
