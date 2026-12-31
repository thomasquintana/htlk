use super::*;
use cancellation::Receipt;

impl Ledger<'_> {
    async fn synchronized(&mut self, mut task: McpReceivedTask) -> Result<McpReceivedTask> {
        if task.status.is_terminal() {
            return Ok(task);
        }
        let Some(c) = self.task_completion(&task).await? else {
            return Ok(task);
        };
        task.complete(c)?;
        self.advance_task(&mut task).await?;
        Ok(task)
    }

    async fn task_completion(&mut self, task: &McpReceivedTask) -> Result<Option<Completion>> {
        let mut work = self.task_work(task).await?;
        let cancelled = work.state == McpWorkState::Cancelled;
        let limits = self.store.limits();
        let c = if work.reply.is_some() {
            lifecycle::from_reply(&work, task, limits)?
        } else if cancelled || self.now >= work.deadline_ms {
            self.stop_work(&mut work).await?;
            lifecycle::interrupted(task, cancelled, self.store.limits())?
        } else {
            return Ok(None);
        };
        Ok(Some(c))
    }

    async fn advance_task(&mut self, t: &mut McpReceivedTask) -> Result<()> {
        t.revision = t.revision.checked_add(1).ok_or(StoreError::Invalid)?;
        t.updated_ms = self.now;
        self.write_task(t).await?;
        let status = text(t.status.as_str());
        let (kind, payload) = match &t.result {
            None => ("receiver_task_status", status),
            Some(r) => (
                "receiver_task_terminal",
                Array(vec![
                    text(&t.task_id),
                    status,
                    reference(Some(r.payload.digest())),
                ]),
            ),
        };
        self.event(kind, Some(t.interaction_id), payload).await
    }

    pub(in crate::store::mcp::tasks) async fn task_status(
        mut self,
        s: McpReceiverSession,
        id: &str,
        input: Option<bool>,
    ) -> Result<(Self, McpReceivedTask)> {
        self.server_epoch(s.server, s.session).await?;
        let t = self.load_task(s.server, id, Some(self.now)).await?;
        let mut t = self.synchronized(t).await?;
        if let Some(required) = input {
            if t.status.is_terminal() {
                return Err(StoreError::Terminal);
            }
            let status = if required {
                Status::InputRequired
            } else {
                Status::Working
            };
            if t.status != status {
                t.status = status;
                self.advance_task(&mut t).await?;
            }
        }
        Ok((self, t))
    }

    pub(in crate::store::mcp::tasks) async fn task_page(
        mut self,
        s: McpReceiverSession,
        cursor: Option<&str>,
        count: usize,
        row: usize,
        mut bytes: usize,
    ) -> Result<(Self, McpReceivedTaskPage)> {
        self.server_epoch(s.server, s.session).await?;
        let ids = self.task_keys(s.server, cursor, count).await?;
        let mut tasks = vec![];
        for id in ids.iter().take(count) {
            let task = match self
                .load_task(s.server, &identifier(*id), Some(self.now))
                .await
            {
                Err(StoreError::Expired) => continue,
                t => t?,
            };
            let task = self.synchronized(task).await?;
            let size = task
                .result
                .as_ref()
                .map_or(0, |r| r.payload.as_bytes().len());
            bytes = bytes
                .checked_sub(row)
                .and_then(|n| n.checked_sub(size))
                .ok_or(StoreError::Invalid)?;
            tasks.push(task);
        }
        let next_cursor = (ids.len() > count).then(|| identifier(ids[count - 1]));
        Ok((self, McpReceivedTaskPage { tasks, next_cursor }))
    }

    async fn task_keys(
        &self,
        server: Digest,
        cursor: Option<&str>,
        count: usize,
    ) -> Result<Vec<Digest>> {
        let domain = inventory(server, self.owner.generation());
        let after = cursor.map(key).transpose()?;
        if let Some(id) = after
            && self.get(&domain, &id.to_string()).await?.is_none()
        {
            return Err(StoreError::Missing);
        }
        self.ids(&domain, after, count.saturating_add(1)).await
    }

    pub(in crate::store::mcp::tasks) async fn task_delivery(
        mut self,
        s: McpReceiverSession,
        id: &str,
        accepted: bool,
    ) -> Result<(Self, ())> {
        self.server_epoch(s.server, s.session).await?;
        let task = self.load_task(s.server, id, None).await?;
        let (n, old) = self.acceptance_delivery(id).await?;
        if let Some(n) = control::next_attempt(n, old, accepted)? {
            self.set(
                "acceptance",
                id,
                Array(vec![Integer(n), Bool(old || accepted)]),
            )
            .await?;
            let kind = if accepted {
                "receiver_task_acceptance_accepted"
            } else {
                "receiver_task_acceptance_send"
            };
            self.event(kind, Some(task.interaction_id), Integer(n))
                .await?;
        }
        Ok((self, ()))
    }

    async fn acceptance_delivery(&self, id: &str) -> Result<(i64, bool)> {
        let Some(v) = self.get("acceptance", id).await? else {
            return Ok((0, false));
        };
        let [n, Bool(old)] = fields(&v)? else {
            return Err(StoreError::Corrupt);
        };
        Ok((number(n)?, *old))
    }

    pub(in crate::store::mcp::tasks) async fn task_receipt(
        &self,
        server: Digest,
        id: &str,
        r: Receipt,
    ) -> Result<Option<McpReceivedTask>> {
        let Some(raw) = self.get("task-cancel", &r.key.to_string()).await? else {
            return Ok(None);
        };
        if raw != Array(vec![text(id), reference(Some(r.digest))]) {
            return Err(StoreError::IdempotencyConflict);
        }
        let task = self.load_task(server, id, None).await?;
        require(task.status == Status::Cancelled)?;
        Ok(Some(task))
    }

    pub(in crate::store::mcp::tasks) async fn cancel_task(
        mut self,
        s: McpReceiverSession,
        id: &str,
        receipt: Option<Receipt>,
    ) -> Result<(Self, McpReceivedTask)> {
        self.server_epoch(s.server, s.session).await?;
        if let Some(r) = receipt
            && let Some(saved) = self.task_receipt(s.server, id, r).await?
        {
            return Ok((self, saved));
        }
        let mut t = self.load_task(s.server, id, Some(self.now)).await?;
        self.cancel_active(&mut t).await?;
        if let Some(r) = receipt {
            self.set(
                "task-cancel",
                &r.key.to_string(),
                Array(vec![text(id), reference(Some(r.digest))]),
            )
            .await?;
            self.event(
                "receiver_task_cancel_receipt",
                Some(t.interaction_id),
                reference(Some(r.key)),
            )
            .await?;
        }
        Ok((self, t))
    }

    async fn cancel_active(&mut self, t: &mut McpReceivedTask) -> Result<()> {
        if t.status.is_terminal() {
            return Err(StoreError::Terminal);
        }
        let mut work = self.task_work(t).await?;
        if matches!(work.state, McpWorkState::Result | McpWorkState::Cancelled)
            || self.now >= work.deadline_ms
        {
            return Err(StoreError::Terminal);
        }
        self.until(work.deadline_ms.min(t.expires_ms))?;
        self.stop_work(&mut work).await?;
        t.complete(lifecycle::interrupted(t, true, self.store.limits())?)?;
        self.advance_task(t).await
    }
}
