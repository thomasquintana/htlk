//! Metadata-only control lookups never resolve wire messages or host usage.
use super::*;
use Value::Bool;

fn spelling(state: McpWorkState) -> &'static str {
    match state {
        McpWorkState::Pending => "pending",
        McpWorkState::Intent => "intent",
        McpWorkState::Result => "result",
        McpWorkState::Cancelled => "cancelled",
    }
}

pub(in crate::store::mcp) fn origin_value(origin: &McpOperationOrigin) -> Value {
    Array(vec![
        text(origin.run_id.as_str()),
        text(&origin.invocation_id.to_string()),
        text(&origin.attempt_id.to_string()),
    ])
}

pub(in crate::store::mcp) fn origin(owner: &McpOwner, value: &Value) -> Result<McpOperationOrigin> {
    let McpOwnerScope::Run(run) = owner.scope() else {
        return Err(StoreError::Corrupt);
    };
    let [id, invocation, attempt] = fields(value)?;
    require(id == &text(run.as_str()))?;
    Ok(McpOperationOrigin {
        run_id: run.clone(),
        invocation_id: string(invocation)?.parse().map_err(StoreError::corrupt)?,
        attempt_id: string(attempt)?.parse().map_err(StoreError::corrupt)?,
    })
}

struct Control<'a> {
    state: McpWorkState,
    attribution: &'a Value,
    work: &'a Value,
    wire: &'a Value,
}

fn control(id: Digest, value: &Value) -> Result<Control<'_>> {
    let [tag, key, state, attribution, work, wire] = fields(value)?;
    require(tag == &text("htlk.interaction/0.1") && key == &reference(Some(id)))?;
    Ok(Control {
        state: McpWorkState::parse(string(state)?)?,
        attribution,
        work,
        wire,
    })
}

impl Ledger<'_> {
    pub(in crate::store::mcp) async fn ids(
        &self,
        domain: &str,
        after: Option<Digest>,
        count: usize,
    ) -> Result<Vec<Digest>> {
        let Some(root) = self.root else {
            return Ok(vec![]);
        };
        let lower = after.unwrap_or(Digest::from_bytes([0; 32])).to_string();
        let upper = Digest::from_bytes([255; 32]).to_string();
        let page = self
            .index()?
            .evidence(root, domain, &lower, &upper, count.saturating_add(1))
            .await?;
        page.into_iter()
            .filter(|(id, _)| after.is_none() || *id != lower)
            .take(count)
            .map(|(id, _)| id.parse().map_err(StoreError::corrupt))
            .collect()
    }

    pub(in crate::store::mcp) async fn state(&self, id: Digest) -> Result<Option<McpWorkState>> {
        let value = self.get("interaction", &id.to_string()).await?;
        value
            .as_ref()
            .map(|v| control(id, v).map(|c| c.state))
            .transpose()
    }

    pub(in crate::store::mcp) async fn record(&self, id: Digest) -> Result<McpStoredInteraction> {
        self.work_outcome(id).await.map(|(r, _)| r)
    }

    pub(super) async fn read_record(&self, id: Digest) -> Result<McpStoredInteraction> {
        let value = self
            .get("interaction", &id.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        let c = control(id, &value)?;
        let mut record = self.read_request(id, &c).await?;
        self.read_work(&mut record, c.work)?;
        self.read_reply(&mut record, c.wire).await?;
        decode::validate(&record, self.store.limits())?;
        Ok(record)
    }

    async fn read_request(&self, id: Digest, c: &Control<'_>) -> Result<McpStoredInteraction> {
        let [session, parent, depth, source, request, raw, protection] = fields(c.attribution)?;
        let raw_digest = digest(raw)?;
        let labels = self.load(digest(protection)?).await?;
        let mut record = McpStoredInteraction {
            id,
            session: digest(session)?,
            request_digest: digest(request)?,
            raw_digest,
            request: self.wire_bytes(raw_digest).await?,
            labels: SecurityLabels::from_value(&labels, self.store.limits())
                .map_err(StoreError::corrupt)?,
            ..pending(c.state)
        };
        read_origin(self.owner, &mut record, parent, depth, source)?;
        Ok(record)
    }

    fn read_work(&self, r: &mut McpStoredInteraction, value: &Value) -> Result<()> {
        let [
            generation,
            revision,
            deadline,
            delivery,
            Bool(charged),
            Bool(outstanding),
        ] = fields(value)?
        else {
            return Err(StoreError::Corrupt);
        };
        r.generation = positive(generation)?;
        require(r.generation <= self.generation)?;
        r.revision = positive(revision)?;
        r.deadline_ms = positive(deadline)?;
        r.work_delivery = McpWorkDelivery::parse(string(delivery)?).ok_or(StoreError::Corrupt)?;
        r.call_charged = *charged;
        r.outstanding = *outstanding;
        Ok(())
    }

    pub(in crate::store::mcp) async fn wire_bytes(&self, id: Digest) -> Result<Vec<u8>> {
        let bytes = self.store.blobs().get(id, None).await?;
        require(bytes.len() <= self.store.limits().max_document_bytes / 8)?;
        Ok(bytes)
    }

    async fn read_reply(&self, r: &mut McpStoredInteraction, value: &Value) -> Result<()> {
        let [body, usage, attempts, Bool(accepted), settlement] = fields(value)? else {
            return Err(StoreError::Corrupt);
        };
        r.send_attempts = number(attempts)? as u64;
        r.transport_accepted = *accepted;
        r.settlement_digest = optional(settlement, digest)?;
        if let Some(d) = optional(body, digest)? {
            let bytes = self.wire_bytes(d).await?;
            r.reply = Some(bytes);
            r.reply_digest = Some(d);
        }
        if let Some(d) = optional(usage, digest)? {
            r.usage = Some(self.load(d).await?);
        }
        Ok(())
    }

    pub(super) async fn save(&mut self, r: &McpStoredInteraction) -> Result<()> {
        let limits = self.store.limits();
        decode::validate(r, limits)?;
        let protection = self
            .store
            .blobs()
            .put(encode_protection(&r.labels, limits)?)
            .await?;
        let usage = match &r.usage {
            None => None,
            Some(v) => Some(self.put(v).await?),
        };
        self.link(r, protection).await?;
        let value = Array(vec![
            text("htlk.interaction/0.1"),
            reference(Some(r.id)),
            text(spelling(r.state)),
            Array(vec![
                reference(Some(r.session)),
                reference(r.parent_interaction),
                Integer(r.depth as i64),
                r.origin.as_ref().map_or(Null, origin_value),
                reference(Some(r.request_digest)),
                reference(Some(r.raw_digest)),
                reference(Some(protection)),
            ]),
            Array(vec![
                Integer(r.generation),
                Integer(r.revision),
                Integer(r.deadline_ms),
                text(r.work_delivery.as_str()),
                Bool(r.call_charged),
                Bool(r.outstanding),
            ]),
            Array(vec![
                reference(r.reply_digest),
                reference(usage),
                Integer(r.send_attempts as i64),
                Bool(r.transport_accepted),
                reference(r.settlement_digest),
            ]),
        ]);
        self.set("interaction", &r.id.to_string(), value).await
    }
}

fn read_origin(
    owner: &McpOwner,
    r: &mut McpStoredInteraction,
    parent: &Value,
    depth: &Value,
    source: &Value,
) -> Result<()> {
    r.parent_interaction = optional(parent, digest)?;
    r.depth = usize::try_from(positive(depth)?).map_err(StoreError::corrupt)?;
    require(r.depth <= 1024 && (r.depth == 1) == r.parent_interaction.is_none())?;
    r.origin = optional(source, |v| origin(owner, v))?;
    Ok(())
}

pub(super) fn pending(state: McpWorkState) -> McpStoredInteraction {
    let empty = Digest::from_bytes([0; 32]);
    McpStoredInteraction {
        id: empty,
        session: empty,
        raw_digest: empty,
        request_digest: empty,
        request: vec![],
        labels: SecurityLabels::default(),
        origin: None,
        parent_interaction: None,
        depth: 1,
        generation: 0,
        revision: 1,
        deadline_ms: 0,
        state,
        work_delivery: McpWorkDelivery::NotStarted,
        outstanding: false,
        call_charged: false,
        reply: None,
        reply_digest: None,
        usage: None,
        send_attempts: 0,
        transport_accepted: false,
        settlement_digest: None,
    }
}
