//! Receipt comparison precedes delivery and preserves the original delivery
//! classification across subsequent reconciliation of uncertain work.
use super::*;
use replies::Reply;

fn receipt_key(input: &Reply, r: &McpStoredInteraction, limits: &Limits) -> Result<String> {
    validate_reply(&r.request, &input.reply, limits)?;
    validate_work_reply(&input.reply, input.work_delivery, limits)?;
    Ok(identity(
        "receipt",
        vec![
            text(input.responder.principal()),
            text(&input.idempotency_key),
        ],
        limits,
    )?
    .to_string())
}

impl Ledger<'_> {
    pub(super) async fn release_charge(&mut self, r: &McpStoredInteraction) -> Result<()> {
        if !r.outstanding {
            return Ok(());
        }
        self.accounting(r, false).await?;
        let usage = self.usage().await?;
        let remaining = usage
            .outstanding
            .checked_sub(1)
            .ok_or(StoreError::Corrupt)?;
        self.totals(usage.calls_spent, remaining).await
    }

    pub(in crate::store::mcp) async fn reply(
        mut self,
        input: &Reply,
    ) -> Result<(Self, McpStoredInteraction)> {
        let mut r = self.record(input.id).await?;
        let key = receipt_key(input, &r, self.store.limits())?;
        let receipt = Array(vec![
            reference(Some(r.id)),
            reference(Some(input.digest)),
            text(input.work_delivery.as_str()),
        ]);
        if let Some(old) = self.get("receipt", &key).await? {
            if old != receipt {
                return Err(StoreError::IdempotencyConflict);
            }
            require(r.reply_digest == Some(input.digest))?;
            return Ok((self, r));
        }
        self.accept(&mut r, input).await?;
        self.set("receipt", &key, receipt).await?;
        Ok((self, r))
    }

    async fn accept(&mut self, r: &mut McpStoredInteraction, input: &Reply) -> Result<()> {
        let key = r.id.to_string();
        let body = reference(Some(input.digest));
        let delivery = text(input.work_delivery.as_str());
        if r.state == McpWorkState::Result {
            let initial = self
                .get("initial", &key)
                .await?
                .ok_or(StoreError::Corrupt)?;
            if r.reply_digest != Some(input.digest) || initial != delivery {
                return Err(StoreError::IdempotencyConflict);
            }
            return self.event("reply_receipt", Some(r.id), body).await;
        }
        self.complete(r, input).await?;
        self.set("initial", &key, delivery.clone()).await?;
        self.event("reply_recorded", Some(r.id), Array(vec![body, delivery]))
            .await
    }

    async fn complete(&mut self, r: &mut McpStoredInteraction, input: &Reply) -> Result<()> {
        if input.live_reply {
            self.open_session(r.session).await?;
        }
        input.check_current(self.owner, r, self.now)?;
        self.until(r.deadline_ms)?;
        let outstanding = input.work_delivery == McpWorkDelivery::Uncertain;
        if !outstanding {
            self.release_charge(r).await?;
        }
        r.state = McpWorkState::Result;
        r.work_delivery = input.work_delivery;
        r.outstanding = outstanding;
        let limits = self.store.limits();
        r.usage = input
            .usage
            .as_ref()
            .map(|bytes| cbor::decode(bytes, limits))
            .transpose()?;
        r.labels = r
            .labels
            .union(&input.labels, limits)
            .map_err(StoreError::invalid)?;
        self.write_reply(r, &input.reply).await
    }

    async fn write_reply(&mut self, r: &mut McpStoredInteraction, bytes: &[u8]) -> Result<()> {
        r.reply_digest = Some(self.store.blobs().put(bytes.to_vec()).await?);
        r.reply = Some(bytes.to_vec());
        self.revise(r).await
    }

    pub(in crate::store::mcp) async fn cancel(
        mut self,
        id: Digest,
    ) -> Result<(Self, McpStoredInteraction)> {
        let mut r = self.record(id).await?;
        self.stop_work(&mut r).await?;
        Ok((self, r))
    }

    pub(in crate::store::mcp) async fn stop_work(
        &mut self,
        r: &mut McpStoredInteraction,
    ) -> Result<()> {
        if matches!(r.state, McpWorkState::Intent | McpWorkState::Pending) {
            r.state = McpWorkState::Cancelled;
            self.revise(r).await?;
            self.event("work_cancelled", Some(r.id), Value::Bool(r.outstanding))
                .await?;
        }
        Ok(())
    }

    pub(in crate::store::mcp) async fn cancelled_reply(
        mut self,
        id: Digest,
        reply: &[u8],
    ) -> Result<(Self, McpStoredInteraction)> {
        let mut r = self.record(id).await?;
        if r.state != McpWorkState::Cancelled {
            return Err(StoreError::Terminal);
        }
        self.open_session(r.session).await?;
        validate_reply(&r.request, reply, self.store.limits())?;
        validate_work_reply(reply, McpWorkDelivery::Uncertain, self.store.limits())?;
        if let Some(old) = &r.reply {
            if old != reply {
                return Err(StoreError::IdempotencyConflict);
            }
        } else {
            self.write_reply(&mut r, reply).await?;
            self.event(
                "cancelled_reply_recorded",
                Some(id),
                reference(r.reply_digest),
            )
            .await?;
        }
        Ok((self, r))
    }

    pub(in crate::store::mcp) async fn delivery(
        mut self,
        id: Digest,
        accepted: bool,
    ) -> Result<(Self, ())> {
        let mut r = self.record(id).await?;
        self.open_session(r.session).await?;
        if let Some(n) = work::delivery::attempts(&r, accepted)? {
            r.send_attempts = n;
            r.transport_accepted |= accepted;
            self.revise(&mut r).await?;
            let kind = if accepted {
                "reply_transport_accepted"
            } else {
                "reply_send_attempted"
            };
            self.event(kind, Some(id), Integer(n as i64)).await?;
        }
        Ok((self, ()))
    }
}
