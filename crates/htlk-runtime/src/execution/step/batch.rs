//! Speculate only local decisions and flush before external work.
use super::schedule::Tick;
use super::*;
use crate::execution::control;

impl Tick<'_> {
    pub(super) async fn batch_local(
        &self,
        scope: &ScopeState,
        first: usize,
    ) -> Result<Option<bool>, RuntimeError> {
        let budget = self
            .runtime
            .options
            .max_draft_bytes
            .min(self.runtime.config.limits.max_document_bytes);
        let Some(guards) = self
            .runtime
            .store
            .guard_keys(self.lease.run_id(), budget / 4)
            .await?
        else {
            return Ok(None);
        };
        let index_bytes = guards.iter().map(|id| id.len() + 96).sum::<usize>();
        let mut plan = std::pin::pin!(
            PURE_DRAFT.scope(
                PureDraft {
                    observed: self.now,
                    guards,
                    max_bytes: budget - index_bytes,
                    ..Default::default()
                }
                .into(),
                // Keep the planner out of the enclosing wake future's layout.
                Box::pin(self.plan(scope, first)),
            )
        );
        let result = plan.as_mut().await;
        let draft = plan.as_mut().take_value().ok_or_else(err)?.into_inner();
        if draft.oversize {
            return Ok(None);
        }
        if !draft.barrier {
            result?;
        }
        if draft.steps.is_empty() {
            return Ok(Some(false));
        }
        self.publish(scope, draft).await?;
        Ok(Some(true))
    }

    async fn publish(&self, scope: &ScopeState, draft: PureDraft) -> Result<(), RuntimeError> {
        let Self {
            runtime, lease, sequence, ..
        } = *self;
        let observed = runtime.clock.now_ms()?.max(draft.observed);
        let delta = working::with(|_| draft.steps.iter().map(working::scheduling_writes).collect());
        let deadline = number(&scope.record.payload, "deadline_ms")?;
        let hint = draft
            .steps
            .iter()
            .filter_map(|step| control::earliest(&step.writes))
            .min();
        processing::check()?;
        let end = runtime
            .store
            .commit_pure_batch(
                lease,
                crate::store::PureBatch {
                    sequence,
                    observed,
                    deadline,
                    steps: draft.steps,
                    blobs: draft.blobs,
                },
            )
            .await?;
        if let Some(delta) = delta {
            working::with(|set| {
                set.accepted(sequence, end, delta, &runtime.config.limits);
                set.note_deadline(hint);
            });
        }
        Ok(())
    }

    pub(super) async fn plan(
        &self,
        original: &ScopeState,
        first: usize,
    ) -> Result<(), RuntimeError> {
        let nodes = &original.definition.fields().nodes;
        let mut scope = original.clone();
        for step in 0..self.pure_batch_steps {
            // The unbatched reducer starts its scan again after each decision.
            // Later guards must observe an earlier sibling's proposed disposition.
            let candidates = if step == 0 {
                &nodes[first..=first]
            } else {
                nodes
            };
            if !self.draft_one(&mut scope, candidates).await? {
                break;
            }
        }
        Ok(())
    }

    async fn draft_one(
        &self,
        scope: &mut ScopeState,
        candidates: &[Node],
    ) -> Result<bool, RuntimeError> {
        for node in candidates {
            let record = scope.nodes.get(node.id()).ok_or_else(err)?;
            if record.final_record {
                continue;
            }
            if due(&record.payload, self.now)? {
                return Ok(false);
            }
            // A draft can change dependencies, so use the committed waiting
            // index only before the first decision (checked by the caller).
            let pending =
                InvocationCheckpoint::parse(record, &self.runtime.config.limits)?.is_pending();
            if !pending {
                return self.flush_active(scope, node, record).await;
            }
            if admit(self.runtime, self.lease, scope, node, record).await? {
                let proposed = PURE_DRAFT.with(|draft| draft.borrow().record(&record.key));
                scope
                    .nodes
                    .extend(proposed.map(|record| (node.id().clone(), record)));
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn flush_active(
        &self,
        scope: &ScopeState,
        node: &Node,
        record: &StoredRecord,
    ) -> Result<bool, RuntimeError> {
        // Flush before any external/control operation and before
        // another decision could read newly produced artifact bytes.
        if matches!(node.fields().operation, Operation::Eval(_)) {
            operate(self.runtime, self.lease, scope, node, record).await?;
        }
        Ok(false)
    }
}
