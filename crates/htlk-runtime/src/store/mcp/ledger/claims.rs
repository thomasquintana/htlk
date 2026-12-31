//! A durable intent is a spent call. A claim may authorize dispatch only
//! for the transaction which first writes it.
use super::*;
use crate::mcp::client::McpHostWorkEvidence;
use work::claims::{decode_claim, receipt};

const CLAIM: &str = "host_operation_claim";
const NATIVE: &str = "native_operation_intent";
const OUTCOME: &str = "native_operation_outcome";

impl Ledger<'_> {
    pub(super) async fn revise(&mut self, r: &mut McpStoredInteraction) -> Result<()> {
        r.revision = r.revision.checked_add(1).ok_or(StoreError::Invalid)?;
        self.update_task_slot(r).await?;
        self.save(r).await
    }

    pub(super) async fn totals(&mut self, calls: u64, outstanding: u64) -> Result<()> {
        require(outstanding <= calls && calls <= i64::MAX as u64)?;
        self.set(
            "totals",
            "work",
            Array(vec![Integer(calls as i64), Integer(outstanding as i64)]),
        )
        .await
    }

    pub(in crate::store::mcp) async fn begin(
        mut self,
        id: Digest,
        calls: u64,
        concurrency: u64,
    ) -> Result<(Self, McpWorkClaim)> {
        let mut r = self.record(id).await?;
        if r.state != McpWorkState::Pending {
            return Ok((self, McpWorkClaim::Existing(r)));
        }
        self.open_session(r.session).await?;
        self.until(r.deadline_ms)?;
        let totals = self.usage().await?;
        if totals.calls_spent >= calls || totals.outstanding >= concurrency {
            return Err(StoreError::Budget);
        }
        self.reserve(&mut r, totals).await?;
        Ok((self, McpWorkClaim::Started(r)))
    }

    async fn reserve(&mut self, r: &mut McpStoredInteraction, totals: McpOwnerUsage) -> Result<()> {
        self.accounting(r, true).await?;
        let calls = totals.calls_spent + 1;
        self.totals(calls, totals.outstanding + 1).await?;
        r.state = McpWorkState::Intent;
        r.outstanding = true;
        r.call_charged = true;
        r.work_delivery = McpWorkDelivery::Uncertain;
        self.revise(r).await?;
        self.event("work_intent", Some(r.id), Integer(calls as i64))
            .await
    }

    async fn claimable(
        &mut self,
        id: Digest,
        wrong_state: StoreError,
    ) -> Result<McpStoredInteraction> {
        let r = self.record(id).await?;
        let session = self.open_session(r.session).await?;
        if self.generation != r.generation {
            return Err(StoreError::Fenced);
        }
        if r.state != McpWorkState::Intent || !r.outstanding || !r.call_charged {
            return Err(wrong_state);
        }
        self.until(r.deadline_ms)?;
        self.check_charge().await?;
        self.check_origin(&r, &session)?;
        Ok(r)
    }

    async fn check_charge(&self) -> Result<()> {
        require(self.usage().await?.outstanding > 0)
    }

    async fn protect(
        &mut self,
        r: &mut McpStoredInteraction,
        labels: &SecurityLabels,
    ) -> Result<()> {
        r.labels = r
            .labels
            .union(labels, self.store.limits())
            .map_err(StoreError::invalid)?;
        self.revise(r).await
    }

    async fn once(&mut self, id: Digest, kind: &str, payload: Value) -> Result<()> {
        let key = id.to_string();
        if self.get(kind, &key).await?.is_some() {
            return Err(StoreError::Conflict);
        }
        self.set(kind, &key, payload.clone()).await?;
        self.event(kind, Some(id), payload).await
    }

    pub(in crate::store::mcp) async fn claim_host(
        mut self,
        id: Digest,
        labels: &SecurityLabels,
        descriptor: &JsonDocument,
    ) -> Result<(Self, Digest)> {
        let mut r = self.claimable(id, StoreError::Terminal).await?;
        let claim = receipt(&r, self.store.limits())?;
        self.protect(&mut r, labels).await?;
        self.once(
            id,
            CLAIM,
            Array(vec![reference(Some(claim)), descriptor.value().clone()]),
        )
        .await?;
        Ok((self, claim))
    }

    pub(in crate::store::mcp) async fn claim_native(
        mut self,
        id: Digest,
        claim: Digest,
    ) -> Result<(Self, ())> {
        let r = self.claimable(id, StoreError::Fenced).await?;
        let (expected, _) = self.claim(&r).await?.ok_or(StoreError::Missing)?;
        if expected != claim {
            return Err(StoreError::Fenced);
        }
        self.once(id, NATIVE, reference(Some(claim))).await?;
        Ok((self, ()))
    }

    async fn claim(&self, r: &McpStoredInteraction) -> Result<Option<(Digest, Value)>> {
        let limits = self.store.limits();
        self.get(CLAIM, &r.id.to_string())
            .await?
            .map(|value| decode_claim(&cbor::encode(&value, limits)?, r, limits))
            .transpose()
    }

    pub(in crate::store::mcp) async fn retain_native(
        mut self,
        id: Digest,
        payload: &Value,
        labels: &SecurityLabels,
    ) -> Result<(Self, ())> {
        let mut r = self.record(id).await?;
        let key = id.to_string();
        let claim = self.get(NATIVE, &key).await?.ok_or(StoreError::Missing)?;
        require(digest(&claim)? == receipt(&r, self.store.limits())?)?;
        self.protect(&mut r, labels).await?;
        self.outcome(id, payload).await?;
        Ok((self, ()))
    }

    async fn outcome(&mut self, id: Digest, payload: &Value) -> Result<()> {
        match self.get(OUTCOME, &id.to_string()).await? {
            Some(old) if old != *payload => return Err(StoreError::Conflict),
            Some(_) => {},
            None => self.once(id, OUTCOME, payload.clone()).await?,
        }
        Ok(())
    }

    pub(in crate::store::mcp) async fn host_evidence(
        &self,
        id: Digest,
    ) -> Result<(McpStoredInteraction, Option<McpHostWorkEvidence>)> {
        let r = self.record(id).await?;
        let Some((claim_id, descriptor)) = self.claim(&r).await? else {
            return Ok((r, None));
        };
        let native_outcome = self.get(OUTCOME, &id.to_string()).await?;
        Ok((
            r,
            Some(McpHostWorkEvidence {
                claim_id,
                descriptor,
                native_outcome,
            }),
        ))
    }
}
