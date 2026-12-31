//! One fenced publication for a sequence of pure transitions.
use super::*;

pub(crate) struct PureBatch {
    pub sequence: i64,
    pub observed: i64,
    pub deadline: i64,
    pub steps: Vec<Transition>,
    pub blobs: Vec<PreparedArtifact>,
}

impl SqliteStore {
    pub(crate) async fn commit_pure_batch(
        &self,
        lease: &RunLease,
        batch: PureBatch,
    ) -> Result<i64, StoreError> {
        let limits = self.config.limits.clone();
        let prepared = batch.prepare(lease, &limits, self.joint_publication())?;
        if let Some(p) = self.partition()? {
            return prepared.portable(self, p, lease).await;
        }
        let lease = lease.clone();
        self.connection
            .write_run(lease.run_id().to_string(), move |db| {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let sequence = prepared.apply(&tx, &lease, &limits)?;
                tx.commit()?;
                Ok(sequence)
            })
            .await
            .map_err(StoreError::from_worker)
    }
}

struct PreparedBatch {
    sequence: i64,
    observed: i64,
    deadline: i64,
    steps: Vec<PreparedTransition>,
    blobs: Vec<PreparedArtifact>,
}

impl PureBatch {
    fn prepare(
        self,
        lease: &RunLease,
        limits: &Limits,
        joint: bool,
    ) -> Result<PreparedBatch, StoreError> {
        let Self {
            sequence,
            observed,
            deadline,
            steps,
            mut blobs,
        } = self;
        timestamp(observed)?;
        check_boundaries(&steps, joint)?;
        let prepared: Vec<_> = steps
            .into_iter()
            .map(|step| PreparedTransition::new(lease, step, limits))
            .collect::<Result<_, _>>()?;
        let observed = prepared.iter().fold(observed, |time, step| {
            time.max(step.transition.context.timestamp_ms)
        });
        artifacts::prepare_blobs(&mut blobs, limits)?;
        Ok(PreparedBatch {
            sequence,
            observed,
            deadline,
            steps: prepared,
            blobs,
        })
    }
}

// A local scope outcome is itself the end of a publication. No provisional
// successor may run past a status change, and extensions always stand alone.
fn check_boundaries(steps: &[Transition], joint: bool) -> Result<(), StoreError> {
    if !(1..=8).contains(&steps.len()) {
        return Err(StoreError::Invalid);
    }
    for (index, step) in steps.iter().enumerate() {
        if step.root.is_some() {
            return Err(StoreError::Invalid);
        }
        if let Some(status) = step.next_status
            && (!joint
                || index + 1 != steps.len()
                || !matches!(status, RunStatus::Succeeded | RunStatus::Failed))
        {
            return Err(StoreError::Invalid);
        }
    }
    Ok(())
}

impl PreparedBatch {
    async fn portable(
        &self,
        store: &Store,
        p: &portable::Handle,
        lease: &RunLease,
    ) -> Result<i64, StoreError> {
        let view = p.view(lease.run_id()).await?;
        let now = store.coordinator_time(self.observed).await?;
        let header = view.state().header();
        self.authorize(header, lease, now)?;
        self.check_predecessors(view.state())?;
        let entries = self.entries(header, now, &store.config.limits)?;
        for blob in &self.blobs {
            store.propose_artifact(blob).await?;
        }
        let window = crate::storage::PublicationWindow {
            deadline_ms: Some(self.deadline),
            processing: None,
        };
        p.append(view, entries, window).await
    }

    fn authorize(&self, header: &RunHeader, lease: &RunLease, now: i64) -> Result<(), StoreError> {
        check_authority(header, lease, now)?;
        if header.sequence != self.sequence || header.status.is_terminal() {
            return Err(StoreError::Conflict);
        }
        if now >= self.deadline {
            return Err(StoreError::Deadline(FailureCode::Timeout));
        }
        Ok(())
    }

    // Disagreements in a proposal are ordinary conflicts, not damaged history.
    // Compare dependent writes against earlier private revisions in this batch.
    fn check_predecessors(&self, state: &ReplayState) -> Result<(), StoreError> {
        let mut commands = std::collections::BTreeMap::new();
        let mut revisions = std::collections::BTreeMap::new();
        for step in &self.steps {
            let id = step.command_id();
            let prior = commands
                .insert(id, step.request_digest)
                .or_else(|| state.command(id).map(|(d, _)| d));
            if let Some(digest) = prior {
                return Err(if digest == step.request_digest {
                    StoreError::Conflict
                } else {
                    StoreError::IdempotencyConflict
                });
            }
            for write in &step.transition.writes {
                let old = revisions.get(&write.key).copied().or_else(|| {
                    state
                        .record(&write.key)
                        .map(|r| (r.revision, r.final_record))
                });
                let revision = compare_revision(old, write)?;
                revisions.insert(&write.key, (revision, write.final_record));
            }
        }
        Ok(())
    }

    fn entries(
        &self,
        header: &RunHeader,
        now: i64,
        limits: &Limits,
    ) -> Result<Vec<JournalEntry>, StoreError> {
        let mut sequence = self.sequence;
        self.steps
            .iter()
            .map(|step| {
                let entry = step.entry(header, sequence, now, limits)?;
                sequence = entry.sequence;
                Ok(entry)
            })
            .collect()
    }

    fn apply(
        &self,
        tx: &rusqlite::Transaction<'_>,
        lease: &RunLease,
        limits: &Limits,
    ) -> Result<i64, StoreError> {
        let header = load_header(tx, lease.run_id())?;
        let now = runs::observed_time(tx, self.observed)?;
        self.authorize(&header, lease, now)?;
        artifacts::stage_blobs(tx, &self.blobs)?;
        let end = self.append(tx, lease, limits, &header, now)?;
        publish(tx, lease, end, now, self.steps.len())?;
        Ok(end)
    }

    fn append(
        &self,
        tx: &rusqlite::Transaction<'_>,
        lease: &RunLease,
        limits: &Limits,
        header: &RunHeader,
        now: i64,
    ) -> Result<i64, StoreError> {
        let mut sequence = self.sequence;
        for transition in &self.steps {
            if transition.receipt(tx, lease, limits)?.is_some() {
                return Err(StoreError::Conflict);
            }
            transition.check_header(header)?;
            transition.apply_records(tx, lease, now, limits)?;
            sequence = sequence.checked_add(1).ok_or(StoreError::Invalid)?;
            append_journal(
                tx,
                (lease.run_id().as_str(), sequence),
                transition.event(now),
                &transition.event_payload,
                limits,
                true,
            )?;
        }
        Ok(sequence)
    }
}

fn publish(
    tx: &rusqlite::Transaction<'_>,
    lease: &RunLease,
    sequence: i64,
    now: i64,
    span: usize,
) -> Result<(), StoreError> {
    // Pure batches cannot change the root, status or owner. Keep the
    // final high-water marks in one run-row/index update.
    tx.execute(
        "UPDATE runs SET sequence=?2,last_time_ms=?3 WHERE run_id=?1",
        params![lease.run_id().as_str(), sequence, now],
    )?;
    if tx.execute(
        "INSERT INTO outbox(run_id,sequence,span,pending) VALUES(?1,?2,?3,?4)",
        params![lease.run_id().as_str(), sequence, span, (1_i64 << span) - 1],
    )? != 1
    {
        return Err(StoreError::Database);
    }
    Ok(())
}
