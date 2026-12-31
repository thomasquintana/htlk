//! Decode outcome references against the original intent. Derive terminal
//! classification from verified payload bytes rather than a second status flag.
use super::*;
use crate::mcp::client::{McpRpcError, McpTaskStatus};

impl Record {
    fn from_intent(
        tx: &Ledger<'_>,
        raw: &Value,
        server: Digest,
        key: Digest,
        session: Option<Digest>,
    ) -> Result<Self> {
        let [
            tag,
            id,
            host,
            epoch,
            generation,
            pins,
            deadline,
            Bytes(protection),
        ] = fields(raw)?
        else {
            return Err(StoreError::Corrupt);
        };
        require(
            [tag, id, host]
                == [
                    &text("htlk.remote/0.1"),
                    &reference(Some(key)),
                    &reference(Some(server)),
                ],
        )?;
        if generation != &Integer(tx.owner.generation())
            || session.is_some_and(|s| epoch != &reference(Some(s)))
        {
            return Err(StoreError::Missing);
        }
        let [_, _, origin] = fields(pins)?;
        let limits = tx.store.limits();
        let labels = SecurityLabels::from_value(&cbor::decode(protection, limits)?, limits)
            .map_err(StoreError::corrupt)?;
        Ok(Self {
            key,
            task: None,
            origin: optional(origin, |v| ledger::origin(tx.owner, v))?,
            labels,
            deadline_ms: positive(deadline)?,
            expires_ms: None,
            acceptance: None,
            final_payload: None,
            result_status: None,
            create_error: None,
        })
    }

    fn snapshot(&self) -> Option<&[u8]> {
        self.task.as_ref().map(|t| t.document().as_bytes())
    }

    pub(super) fn evidence_size(&self) -> usize {
        self.snapshot().map_or(0, <[u8]>::len)
            + self.acceptance.as_ref().map_or(0, Vec::len)
            + self.final_payload.as_ref().map_or(0, |p| p.1.len())
            + self.create_error.as_ref().map_or(0, Vec::len)
    }

    fn check_acceptance(&self, limits: &Limits) -> Result<()> {
        match (&self.task, &self.acceptance, &self.create_error) {
            (Some(t), Some(bytes), None) => records::check_initial(t, bytes, limits),
            (None, None, Some(bytes)) if self.expires_ms.is_none() => {
                McpRpcError::from_bytes(bytes, limits).map_err(StoreError::corrupt)?;
                Ok(())
            },
            _ => Err(StoreError::Corrupt),
        }
    }

    fn restore_final(&mut self, error: bool, bytes: Vec<u8>, limits: &Limits) -> Result<()> {
        let task = self.task.as_ref().ok_or(StoreError::Corrupt)?;
        let status = outcomes::classification(task, None, error, &bytes, limits)
            .map_err(StoreError::corrupt)?;
        self.result_status = match status {
            Some("failed") => Some(McpTaskStatus::Failed),
            Some("completed") => Some(McpTaskStatus::Completed),
            Some("cancelled") => Some(McpTaskStatus::Cancelled),
            None => None,
            _ => return Err(StoreError::Corrupt),
        };
        self.final_payload = Some((error, bytes));
        Ok(())
    }
}

impl Ledger<'_> {
    pub(super) async fn read_remote(
        &self,
        server: Digest,
        key: Digest,
        session: Option<Digest>,
    ) -> Result<Record> {
        let raw = self
            .get("remote", &key.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        let mut r = Record::from_intent(self, &raw, server, key, session)?;
        if let Some(outcome) = self.get("remote-outcome", &key.to_string()).await? {
            self.restore_remote(&mut r, &outcome).await?;
        }
        Ok(r)
    }

    async fn remote_body(&self, v: &Value) -> Result<Option<Vec<u8>>> {
        match optional(v, digest)? {
            Some(d) => self.wire_bytes(d).await.map(Some),
            None => Ok(None),
        }
    }

    async fn restore_remote(&self, r: &mut Record, value: &Value) -> Result<()> {
        let [tag, key, expires, snapshot, accepted, rejected, result] = fields(value)?;
        require([tag, key] == [&text("htlk.remote-outcome/0.1"), &reference(Some(r.key))])?;
        let limits = self.store.limits();
        r.task = self
            .remote_body(snapshot)
            .await?
            .map(|b| parse_snapshot(&b, limits))
            .transpose()?;
        r.expires_ms = optional(expires, number)?;
        r.acceptance = self.remote_body(accepted).await?;
        r.create_error = self.remote_body(rejected).await?;
        r.check_acceptance(limits)?;
        self.restore_payload(r, result).await
    }

    async fn restore_payload(&self, r: &mut Record, value: &Value) -> Result<()> {
        if value == &Null {
            return Ok(());
        }
        let [Bool(error), body] = fields(value)? else {
            return Err(StoreError::Corrupt);
        };
        let bytes = self.wire_bytes(digest(body)?).await?;
        r.restore_final(*error, bytes, self.store.limits())
    }

    async fn stage_body(&self, bytes: Option<&[u8]>) -> Result<Value> {
        let Some(b) = bytes else {
            return Ok(Null);
        };
        if b.len() > self.store.limits().max_document_bytes / 8 {
            return Err(StoreError::Invalid);
        }
        Ok(reference(Some(self.store.blobs().put(b.to_vec()).await?)))
    }

    pub(super) async fn save_remote(&mut self, r: &Record, old: usize, kind: &str) -> Result<()> {
        self.remote_charge("remote", None, old, r.evidence_size())
            .await?;
        let result = match &r.final_payload {
            Some((err, b)) => Array(vec![Bool(*err), self.stage_body(Some(b)).await?]),
            None => Null,
        };
        let value = Array(vec![
            text("htlk.remote-outcome/0.1"),
            reference(Some(r.key)),
            r.expires_ms.map_or(Null, Integer),
            self.stage_body(r.snapshot()).await?,
            self.stage_body(r.acceptance.as_deref()).await?,
            self.stage_body(r.create_error.as_deref()).await?,
            result,
        ]);
        self.set("remote-outcome", &r.key.to_string(), value)
            .await?;
        self.event(kind, None, reference(Some(r.key))).await
    }
}

fn parse_snapshot(bytes: &[u8], limits: &Limits) -> Result<McpTaskState> {
    let doc = JsonDocument::new(bytes, limits).map_err(StoreError::corrupt)?;
    McpTaskState::from_document(doc, limits).map_err(StoreError::corrupt)
}
