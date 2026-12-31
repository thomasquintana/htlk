//! The creation key outlives its session. Only the winner inserting that key
//! receives permission to send; later evidence is bound to the original epoch.
use super::*;
use crate::storage::codec::{digest, fields, number, optional, positive, reference, require, text};
use McpRemoteTaskAddress as Address;
use McpRemoteTaskRecord as Record;
use Value::{Array, Bool, Bytes, Integer, Null};
mod evidence;

type Result<T> = std::result::Result<T, StoreError>;

fn pins(i: &McpRemoteTaskIntent) -> Value {
    Array(vec![
        reference(Some(hash_bytes(i.descriptor.as_bytes()))),
        reference(Some(hash_bytes(i.params.as_bytes()))),
        i.context
            .as_ref()
            .map_or(Null, |c| ledger::origin_value(&c.origin)),
    ])
}

fn binding(session: Digest, id: &str, limits: &Limits) -> Result<String> {
    Ok(identity(
        "remote-task-address",
        vec![reference(Some(session)), text(id)],
        limits,
    )?
    .to_string())
}

impl Ledger<'_> {
    pub(super) async fn claim_remote(
        mut self,
        a: Address,
        i: &McpRemoteTaskIntent,
        row: usize,
    ) -> Result<(Self, bool)> {
        let epoch = self.server_epoch(a.server, a.session).await?;
        let (labels, deadline) = self.remote_admission(a, i, &epoch)?;
        let key = a.key.to_string();
        if self.existing_intent(&key, i).await? {
            return Ok((self, false));
        }
        self.until(deadline)?;
        self.reserve_remote(i, row).await?;
        let raw = Array(vec![
            text("htlk.remote/0.1"),
            reference(Some(a.key)),
            reference(Some(a.server)),
            reference(Some(a.session)),
            Integer(epoch.generation),
            pins(i),
            Integer(deadline),
            Bytes(encode_protection(&labels, self.store.limits())?),
        ]);
        self.set("remote", &key, raw).await?;
        self.event("remote_task_intent", None, text(&key)).await?;
        Ok((self, true))
    }

    async fn existing_intent(&self, key: &str, i: &McpRemoteTaskIntent) -> Result<bool> {
        let Some(old) = self.get("remote", key).await? else {
            return Ok(false);
        };
        let [_, _, _, _, _, previous, _, _] = fields(&old)?;
        if previous != &pins(i) {
            return Err(StoreError::IdempotencyConflict);
        }
        Ok(true)
    }

    fn remote_admission(
        &self,
        a: Address,
        i: &McpRemoteTaskIntent,
        epoch: &McpStoredSession,
    ) -> Result<(SecurityLabels, i64)> {
        let context = i.context.as_ref();
        if context.is_some_and(|c| c.server != a.server) {
            return Err(StoreError::Fenced);
        }
        self.admit(
            epoch,
            run::Admission {
                session: a.session,
                origin: context.map(|c| &c.origin),
                method: "tools/call",
                labels: context.map_or_else(SecurityLabels::default, |c| c.labels.clone()),
                deadline: i.deadline_ms,
            },
        )
    }

    async fn reserve_remote(&mut self, i: &McpRemoteTaskIntent, row: usize) -> Result<()> {
        let descriptor = i.descriptor.as_bytes();
        let params = i.params.as_bytes();
        let size = row
            .checked_add(descriptor.len())
            .and_then(|n| n.checked_add(params.len()))
            .ok_or(StoreError::Budget)?;
        self.remote_charge("remote", Some(i.maximum), 0, size)
            .await?;
        self.store.blobs().put(descriptor.to_vec()).await?;
        self.store.blobs().put(params.to_vec()).await?;
        Ok(())
    }

    async fn remote_charge(
        &mut self,
        name: &str,
        create: Option<usize>,
        old: usize,
        new: usize,
    ) -> Result<()> {
        let (mut count, bytes) = self.remote_usage(name).await?;
        if let Some(max) = create {
            if count >= max {
                return Err(StoreError::Budget);
            }
            count += 1;
        }
        let remaining = bytes.checked_sub(old).ok_or(StoreError::Corrupt)?;
        let next = remaining.checked_add(new).ok_or(StoreError::Budget)?;
        if next > self.store.limits().max_document_bytes {
            return Err(StoreError::Budget);
        }
        self.set(
            "totals",
            name,
            Array(vec![Integer(count as i64), Integer(next as i64)]),
        )
        .await
    }

    async fn remote_usage(&self, name: &str) -> Result<(usize, usize)> {
        let Some(raw) = self.get("totals", name).await? else {
            return Ok((0, 0));
        };
        let [count, bytes] = fields(&raw)?;
        Ok((number(count)? as usize, number(bytes)? as usize))
    }

    pub(super) async fn inspect_remote(&self, server: Digest, key: Digest) -> Result<Record> {
        self.read_remote(server, key, None).await
    }

    pub(super) async fn resolve_remote(
        &self,
        server: Digest,
        session: Digest,
        id: &str,
    ) -> Result<Record> {
        self.server_epoch(server, session).await?;
        let binding = binding(session, id, self.store.limits())?;
        let index = self
            .get("remote-id", &binding)
            .await?
            .ok_or(StoreError::Missing)?;
        let r = self
            .read_remote(server, digest(&index)?, Some(session))
            .await?;
        require(r.task.as_ref().map(McpTaskState::task_id) == Some(id))?;
        check_active(&r, self.now)?;
        Ok(r)
    }

    async fn live_remote(&self, a: Address) -> Result<Record> {
        self.server_epoch(a.server, a.session).await?;
        self.read_remote(a.server, a.key, Some(a.session)).await
    }

    pub(super) async fn accept_remote(
        mut self,
        a: Address,
        task: &McpTaskState,
        bytes: &[u8],
    ) -> Result<(Self, ())> {
        let mut r = self.live_remote(a).await?;
        if outcomes::repeated(&r, task, bytes)? {
            return Ok((self, ()));
        }
        outcomes::validate_acceptance(task, bytes, self.store.limits())?;
        self.bind_remote(a, task).await?;
        r.expires_ms = task
            .remaining_ttl_ms(self.now)
            .map(|ttl| self.now.checked_add(ttl as i64).ok_or(StoreError::Invalid))
            .transpose()?;
        r.task = Some(task.clone());
        r.acceptance = Some(bytes.to_vec());
        self.save_remote(&r, 0, "remote_task_accepted").await?;
        Ok((self, ()))
    }

    async fn bind_remote(&mut self, a: Address, task: &McpTaskState) -> Result<()> {
        let key = binding(a.session, task.task_id(), self.store.limits())?;
        if self.get("remote-id", &key).await?.is_some() {
            return Err(StoreError::IdempotencyConflict);
        }
        self.set("remote-id", &key, reference(Some(a.key))).await
    }

    pub(super) async fn update_remote(
        mut self,
        a: Address,
        task: Option<&McpTaskState>,
        payload: Option<&(bool, Vec<u8>)>,
    ) -> Result<(Self, ())> {
        let mut r = self.live_remote(a).await?;
        let size = r.evidence_size();
        if let Some(end) = r.expires_ms {
            if self.now >= end {
                return Err(StoreError::Expired);
            }
            self.until(end)?;
        }
        r.observe(task, payload, self.store.limits())?;
        self.save_remote(&r, size, "remote_task_observed").await?;
        Ok((self, ()))
    }

    pub(super) async fn reject_remote(mut self, a: Address, bytes: &[u8]) -> Result<(Self, ())> {
        let mut r = self.live_remote(a).await?;
        if r.task.is_some() || r.create_error.as_deref().is_some_and(|old| old != bytes) {
            return Err(StoreError::IdempotencyConflict);
        }
        let size = r.evidence_size();
        r.create_error = Some(bytes.to_vec());
        self.save_remote(&r, size, "remote_task_create_error")
            .await?;
        Ok((self, ()))
    }

    pub(super) async fn retrieval_error(mut self, a: Address, bytes: &[u8]) -> Result<(Self, ())> {
        self.live_remote(a).await?.task.ok_or(StoreError::Missing)?;
        let payload = Array(vec![
            reference(Some(a.key)),
            reference(Some(hash_bytes(bytes))),
            Bytes(bytes.to_vec()),
        ]);
        let encoded = cbor::encode(&payload, self.store.limits())?;
        let key = hash_bytes(&encoded).to_string();
        if self.get("retrieval-error", &key).await?.is_none() {
            self.remote_charge("retrieval-error", Some(64), 0, encoded.len())
                .await?;
            self.set("retrieval-error", &key, reference(Some(a.key)))
                .await?;
            self.event("remote_task_retrieval_error", None, payload)
                .await?;
        }
        Ok((self, ()))
    }
}

impl Record {
    fn observe(
        &mut self,
        task: Option<&McpTaskState>,
        payload: Option<&(bool, Vec<u8>)>,
        limits: &Limits,
    ) -> Result<()> {
        let previous = self.task.as_ref().ok_or(StoreError::Missing)?;
        if let Some(next) = task {
            outcomes::successor(previous, next, self.result_status)?;
        }
        if let Some(p) = payload {
            outcomes::classification(previous, task, p.0, &p.1, limits)?;
            if self.final_payload.as_ref().is_some_and(|old| old != p) {
                return Err(StoreError::IdempotencyConflict);
            }
            self.final_payload = Some(p.clone());
        }
        if let Some(next) = task {
            self.task = Some(next.clone());
        }
        Ok(())
    }
}
