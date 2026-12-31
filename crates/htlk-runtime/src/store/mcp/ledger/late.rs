//! Unselected evidence can arrive after takeover. Only explicit settlement
//! under the current fence may release concurrency.
use super::*;
use replies::late::{late_identity, retained_size};

fn domain(id: Digest) -> String {
    format!("late:{id}")
}

impl Ledger<'_> {
    pub(in crate::store::mcp) async fn retain_late(
        mut self,
        id: Digest,
        input: &McpLateEvidence,
        maximum: usize,
    ) -> Result<(Self, Digest)> {
        let limits = self.store.limits();
        let r = self.record(id).await?;
        validate_reply(&r.request, &input.reply, limits)?;
        let usage = replies::encode_usage(input.usage.clone(), limits)?;
        let raw = hash_bytes(&input.reply);
        let key = late_identity(id, raw, input.work_delivery, usage.as_deref(), limits)?;
        let labels = r
            .labels
            .union(&input.labels, limits)
            .map_err(StoreError::invalid)?;
        let protection = self.merge_late(&r, key, labels, maximum).await?;
        let value = Array(vec![
            text("htlk.late-reply/0.1"),
            Value::Bytes(input.reply.clone()),
            text(input.work_delivery.as_str()),
            usage.map_or(Null, Value::Bytes),
            Value::Bytes(protection),
        ]);
        self.set(&domain(id), &key.to_string(), value).await?;
        self.refresh_settlement(&r, key).await?;
        Ok((self, key))
    }

    async fn refresh_settlement(&mut self, r: &McpStoredInteraction, key: Digest) -> Result<()> {
        if r.settlement_digest == Some(key) {
            let updated = self.record(r.id).await?;
            self.save(&updated).await?;
        }
        Ok(())
    }

    async fn merge_late(
        &self,
        r: &McpStoredInteraction,
        key: Digest,
        mut labels: SecurityLabels,
        maximum: usize,
    ) -> Result<Vec<u8>> {
        let limits = self.store.limits();
        let domain = domain(r.id);
        if self.get(&domain, &key.to_string()).await?.is_some() {
            let old = self.late(r, key).await?;
            labels = labels
                .union(&old.labels, limits)
                .map_err(StoreError::invalid)?;
        } else if self.ids(&domain, None, maximum).await?.len() >= maximum {
            return Err(StoreError::Invalid);
        }
        encode_protection(&labels, limits)
    }

    async fn late(&self, r: &McpStoredInteraction, key: Digest) -> Result<McpLateReply> {
        let limits = self.store.limits();
        let value = self
            .get(&domain(r.id), &key.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        let [
            tag,
            Value::Bytes(reply),
            delivery,
            usage,
            Value::Bytes(labels),
        ] = fields(&value)?
        else {
            return Err(StoreError::Corrupt);
        };
        require(tag == &text("htlk.late-reply/0.1"))?;
        let work_delivery = McpWorkDelivery::parse(string(delivery)?).ok_or(StoreError::Corrupt)?;
        let usage = optional(usage, crate::storage::codec::bytes)?;
        let raw_digest = hash_bytes(reply);
        require(late_identity(r.id, raw_digest, work_delivery, usage, limits)? == key)?;
        decode_late(
            &r.request,
            reply,
            labels,
            usage,
            limits,
            (key, raw_digest, work_delivery),
        )
    }

    pub(in crate::store::mcp) async fn late_page(
        &self,
        id: Digest,
        after: Option<Digest>,
        count: usize,
    ) -> Result<Vec<McpLateReply>> {
        let r = self.record(id).await?;
        let mut results = vec![];
        let mut size = 0;
        for key in self.ids(&domain(id), after, count).await? {
            let evidence = self.late(&r, key).await?;
            size = retained_size(size, &evidence, self.store.limits())?;
            if size > self.store.limits().max_document_bytes {
                break;
            }
            results.push(evidence);
        }
        Ok(results)
    }

    pub(in crate::store::mcp) async fn work_outcome(
        &self,
        id: Digest,
    ) -> Result<(McpStoredInteraction, Option<McpLateReply>)> {
        let mut r = self.read_record(id).await?;
        let Some(key) = r.settlement_digest else {
            return Ok((r, None));
        };
        let evidence = self.late(&r, key).await?;
        require(
            evidence.work_delivery == r.work_delivery
                && r.work_delivery != McpWorkDelivery::Uncertain,
        )?;
        r.labels = r
            .labels
            .union(&evidence.labels, self.store.limits())
            .map_err(StoreError::corrupt)?;
        Ok((r, Some(evidence)))
    }

    pub(in crate::store::mcp) async fn settle(
        mut self,
        id: Digest,
        key: Digest,
    ) -> Result<(Self, McpStoredInteraction)> {
        let mut r = self.record(id).await?;
        if let Some(existing) = r.settlement_digest {
            if existing != key {
                return Err(StoreError::IdempotencyConflict);
            }
            return Ok((self, r));
        }
        if !matches!(r.state, McpWorkState::Cancelled | McpWorkState::Result) || !r.outstanding {
            return Err(StoreError::Invalid);
        }
        self.reconcile(&mut r, key).await?;
        Ok((self, r))
    }

    async fn reconcile(&mut self, r: &mut McpStoredInteraction, key: Digest) -> Result<()> {
        let evidence = self.late(r, key).await?;
        if evidence.work_delivery == McpWorkDelivery::Uncertain {
            return Err(StoreError::Invalid);
        }
        self.release_charge(r).await?;
        r.labels = r
            .labels
            .union(&evidence.labels, self.store.limits())
            .map_err(StoreError::invalid)?;
        r.outstanding = false;
        r.work_delivery = evidence.work_delivery;
        r.settlement_digest = Some(key);
        self.revise(r).await?;
        self.event("uncertain_work_settled", Some(r.id), reference(Some(key)))
            .await
    }
}

fn decode_late(
    request: &[u8],
    reply: &[u8],
    labels: &[u8],
    usage: Option<&[u8]>,
    limits: &Limits,
    (digest, raw_digest, work_delivery): (Digest, Digest, McpWorkDelivery),
) -> Result<McpLateReply> {
    validate_reply(request, reply, limits).map_err(StoreError::corrupt)?;
    let labels = SecurityLabels::from_value(&cbor::decode(labels, limits)?, limits)
        .map_err(StoreError::corrupt)?;
    Ok(McpLateReply {
        digest,
        raw_digest,
        work_delivery,
        labels,
        reply: reply.to_vec(),
        usage: usage.map(|bytes| cbor::decode(bytes, limits)).transpose()?,
    })
}
