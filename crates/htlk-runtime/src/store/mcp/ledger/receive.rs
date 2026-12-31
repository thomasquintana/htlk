use super::*;
use ingress::Callback;

impl Ledger<'_> {
    pub(in crate::store::mcp) async fn server_epoch(
        &self,
        server: Digest,
        session: Digest,
    ) -> Result<McpStoredSession> {
        let epoch = self.open_session(session).await?;
        if epoch.server != server {
            return Err(StoreError::Fenced);
        }
        Ok(epoch)
    }

    pub(in crate::store::mcp) async fn open_session(&self, id: Digest) -> Result<McpStoredSession> {
        let session = self.session(id).await?;
        if session.closed || session.generation != self.generation {
            return Err(StoreError::Fenced);
        }
        Ok(session)
    }

    pub(in crate::store::mcp) fn until(&mut self, deadline: i64) -> Result<()> {
        if self.now >= deadline {
            return Err(StoreError::Deadline(FailureCode::Timeout));
        }
        self.deadline = Some(self.deadline.map_or(deadline, |d| d.min(deadline)));
        Ok(())
    }

    pub(in crate::store::mcp) async fn usage(&self) -> Result<McpOwnerUsage> {
        self.head.ok_or(StoreError::Missing)?;
        let Some(value) = self.get("totals", "work").await? else {
            return Ok(McpOwnerUsage {
                calls_spent: 0,
                outstanding: 0,
            });
        };
        let [calls, active] = fields(&value)?;
        let calls_spent = number(calls)? as u64;
        let outstanding = number(active)? as u64;
        require(outstanding <= calls_spent)?;
        Ok(McpOwnerUsage { calls_spent, outstanding })
    }

    pub(in crate::store::mcp) async fn increment(
        &mut self,
        kind: &str,
        maximum: usize,
    ) -> Result<()> {
        let value = self.get("totals", kind).await?;
        let n = optional(value.as_ref().unwrap_or(&Null), number)?.unwrap_or(0);
        if n >= maximum as i64 {
            return Err(StoreError::Invalid);
        }
        self.set("totals", kind, Integer(n + 1)).await
    }

    pub(in crate::store::mcp) async fn receive(
        &mut self,
        c: &Callback,
    ) -> Result<McpStoredInteraction> {
        let i = &c.ingress;
        let session = self.open_session(i.session).await?;
        if self.state(c.id).await?.is_some() {
            return c.duplicate(self.record(c.id).await?);
        }
        let (labels, deadline_ms) = self.admit(
            &session,
            run::Admission {
                session: i.session,
                origin: c.origin.as_ref(),
                method: &c.method,
                labels: i.labels.clone(),
                deadline: i.deadline_ms,
            },
        )?;
        let mut record = McpStoredInteraction {
            id: c.id,
            session: i.session,
            request_digest: c.request_digest,
            request: i.request.clone(),
            raw_digest: hash_bytes(&i.request),
            generation: self.generation,
            deadline_ms,
            labels,
            origin: c.origin.clone(),
            parent_interaction: c.parent,
            ..interaction::pending(McpWorkState::Pending)
        };
        if let Some(parent) = c.parent {
            self.inherit(&mut record, parent).await?;
        }
        self.insert(&record, i.maximum_records).await?;
        Ok(record)
    }

    async fn inherit(&self, r: &mut McpStoredInteraction, parent: Digest) -> Result<()> {
        if parent == r.id {
            return Err(StoreError::Invalid);
        }
        let previous = self.record(parent).await?;
        if self
            .get("host_operation_claim", &parent.to_string())
            .await?
            .is_none()
        {
            return Err(StoreError::Fenced);
        }
        ingress::check_parent(&previous, r.session, r.origin.as_ref(), self.owner)?;
        r.deadline_ms = r.deadline_ms.min(previous.deadline_ms);
        r.depth = ingress::inherit_parent(&previous, &mut r.labels, self.store.limits())?;
        Ok(())
    }

    async fn insert(&mut self, r: &McpStoredInteraction, maximum: usize) -> Result<()> {
        self.until(r.deadline_ms)?;
        self.increment("interactions", maximum).await?;
        self.store.blobs().put(r.request.clone()).await?;
        self.save(r).await?;
        self.event(
            "interaction_received",
            Some(r.id),
            reference(Some(r.request_digest)),
        )
        .await?;
        if let Some(parent) = r.parent_interaction {
            self.event(
                "interaction_parent",
                Some(r.id),
                Array(vec![reference(Some(parent)), Integer(r.depth as i64)]),
            )
            .await?;
        }
        Ok(())
    }
}
