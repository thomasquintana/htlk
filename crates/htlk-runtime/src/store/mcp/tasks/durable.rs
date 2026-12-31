//! Receiver tasks live under the owner CAS. Each immutable projection binds the
//! terminal payload digest to either an exact reply or a local interruption.
use super::*;
use crate::storage::codec::{digest, fields, number, optional, reference, require, string, text};
use McpReceivedTaskStatus as Status;
use Value::{Array, Bool, Integer, Null, Text};
mod slots;
mod status;

type Result<T> = std::result::Result<T, StoreError>;

fn inventory(server: Digest, generation: i64) -> String {
    format!("received:{server}:{generation}")
}

fn key(id: &str) -> Result<Digest> {
    format!("sha256:{id}")
        .parse()
        .map_err(|_| StoreError::Missing)
}

fn identifier(id: Digest) -> String {
    id.to_string()[7..].into()
}

impl McpReceivedTask {
    fn encode(&self) -> Value {
        let result = self.result.as_ref().map_or(Null, |r| {
            Array(vec![
                reference(r.source_reply_digest),
                reference(Some(r.payload.digest())),
            ])
        });
        Array(vec![
            text("htlk.received-task/0.1"),
            text(&self.task_id),
            reference(Some(self.interaction_id)),
            reference(Some(self.server)),
            reference(Some(self.session)),
            Integer(self.generation),
            text(&self.method),
            Integer(self.created_ms),
            Integer(self.updated_ms),
            Integer(self.expires_ms),
            Integer(self.ttl_ms as i64),
            Integer(self.poll_interval_ms as i64),
            text(self.status.as_str()),
            Integer(self.revision),
            Integer(self.result_capacity as i64),
            result,
        ])
    }

    fn decode<'a>(
        raw: &'a Value,
        id: &str,
        server: Digest,
        generation: i64,
        limits: &Limits,
    ) -> Result<(Self, &'a Value)> {
        let [
            tag,
            name,
            interaction,
            host,
            session,
            epoch,
            Text(method),
            Integer(created),
            Integer(updated),
            Integer(expires),
            Integer(ttl @ 0..),
            Integer(poll @ 1..),
            Text(status),
            Integer(revision @ 1..),
            Integer(bytes @ 1..),
            result,
        ] = fields(raw)?
        else {
            return Err(StoreError::Corrupt);
        };
        require(
            [tag, name, host, epoch]
                == [
                    &text("htlk.received-task/0.1"),
                    &text(id),
                    &reference(Some(server)),
                    &Integer(generation),
                ],
        )?;
        let result_capacity = usize::try_from(*bytes).map_err(StoreError::corrupt)?;
        require(result_capacity <= limits.max_document_bytes / 4)?;
        let task = Self {
            task_id: id.into(),
            interaction_id: digest(interaction)?,
            session: digest(session)?,
            server,
            method: method.clone(),
            generation,
            created_ms: *created,
            updated_ms: *updated,
            expires_ms: *expires,
            ttl_ms: *ttl as u64,
            poll_interval_ms: *poll as u64,
            status: Status::parse(status)?,
            revision: *revision,
            result_capacity,
            result: None,
        };
        Ok((task, result))
    }

    fn complete(&mut self, c: Completion) -> Result<()> {
        if c.payload.as_bytes().len() > self.result_capacity {
            return Err(StoreError::Invalid);
        }
        self.status = c.status;
        self.result = Some(McpReceivedTaskResult {
            is_error: c.error,
            payload: c.payload,
            source_reply_digest: c.source,
        });
        Ok(())
    }
}

impl Ledger<'_> {
    async fn write_task(&mut self, t: &McpReceivedTask) -> Result<()> {
        records::validate(t)?;
        let domain = inventory(t.server, t.generation);
        self.set(&domain, &key(&t.task_id)?.to_string(), t.encode())
            .await
    }

    async fn load_task(
        &self,
        server: Digest,
        id: &str,
        now: Option<i64>,
    ) -> Result<McpReceivedTask> {
        let generation = self.owner.generation();
        let domain = inventory(server, generation);
        let raw = self
            .get(&domain, &key(id)?.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        let (mut t, result) =
            McpReceivedTask::decode(&raw, id, server, generation, self.store.limits())?;
        if now.is_some_and(|n| n >= t.expires_ms) {
            return Err(StoreError::Expired);
        }
        if result != &Null {
            self.restore_result(&mut t, result).await?;
        }
        records::validate(&t)?;
        Ok(t)
    }

    async fn restore_result(&self, t: &mut McpReceivedTask, result: &Value) -> Result<()> {
        let [source, body] = fields(result)?;
        let limits = self.store.limits();
        let completion = if let Some(expected) = optional(source, digest)? {
            let work = self.task_work(t).await?;
            require(work.reply_digest == Some(expected))?;
            lifecycle::from_reply(&work, t, limits)?
        } else {
            lifecycle::interrupted(t, t.status == Status::Cancelled, limits)?
        };
        require((t.status, digest(body)?) == (completion.status, completion.payload.digest()))?;
        t.complete(completion)
    }

    async fn task_work(&self, t: &McpReceivedTask) -> Result<McpStoredInteraction> {
        let work = self.record(t.interaction_id).await?;
        require((work.session, work.generation) == (t.session, t.generation))?;
        Ok(work)
    }

    pub(super) async fn accept_task(
        mut self,
        s: McpReceiverSession,
        id: Digest,
        budget: McpReceivedTaskLimits,
        row: usize,
    ) -> Result<(Self, McpReceivedTask)> {
        let work = self.receiver_work(s, id).await?;
        let (method, requested) = admission::augmentation(&work, budget, self.store.limits())?;
        if let Some(binding) = self.get("task-slot", &id.to_string()).await? {
            let t = self.bound_task(s.server, id, &binding).await?;
            return Ok((self, t));
        }
        let task = self.new_task(s, &work, budget, method, requested)?;
        self.reserve_task(&task, work.deadline_ms, budget, row)
            .await?;
        self.write_task(&task).await?;
        self.event("receiver_task_accepted", Some(id), text(&task.task_id))
            .await?;
        Ok((self, task))
    }

    async fn receiver_work(
        &self,
        s: McpReceiverSession,
        id: Digest,
    ) -> Result<McpStoredInteraction> {
        self.server_epoch(s.server, s.session).await?;
        let work = self.record(id).await?;
        if (work.session, work.generation) != (s.session, self.owner.generation()) {
            return Err(StoreError::Fenced);
        }
        Ok(work)
    }

    async fn bound_task(
        &self,
        server: Digest,
        id: Digest,
        binding: &Value,
    ) -> Result<McpReceivedTask> {
        let [name, _] = fields(binding)?;
        let t = self
            .load_task(server, string(name)?, Some(self.now))
            .await?;
        require(t.interaction_id == id)?;
        Ok(t)
    }

    fn new_task(
        &mut self,
        s: McpReceiverSession,
        work: &McpStoredInteraction,
        b: McpReceivedTaskLimits,
        method: String,
        requested: u64,
    ) -> Result<McpReceivedTask> {
        if work.state != McpWorkState::Pending || self.now >= work.deadline_ms {
            return Err(StoreError::Terminal);
        }
        self.until(work.deadline_ms)?;
        let ttl_ms = requested.min(b.maximum_ttl_ms);
        let expires_ms = self
            .now
            .checked_add(ttl_ms as i64)
            .filter(|n| *n <= MAX_PROTOCOL_TIME)
            .ok_or(StoreError::Invalid)?;
        let mut bytes = [0; 32];
        getrandom::fill(&mut bytes).map_err(|_| StoreError::Closed)?;
        Ok(McpReceivedTask {
            task_id: identifier(Digest::from_bytes(bytes)),
            interaction_id: work.id,
            session: s.session,
            server: s.server,
            method,
            generation: work.generation,
            created_ms: self.now,
            updated_ms: self.now,
            expires_ms,
            ttl_ms,
            poll_interval_ms: b.poll_interval_ms,
            status: Status::Working,
            revision: 1,
            result_capacity: b.result_bytes,
            result: None,
        })
    }
}
