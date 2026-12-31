use super::*;

impl Ledger<'_> {
    pub(in crate::store::mcp) async fn event(
        &mut self,
        kind: &str,
        interaction: Option<Digest>,
        payload: Value,
    ) -> Result<()> {
        let sequence = self.allocate("htlk.mcp-event/0.1").await?;
        let value = Array(vec![
            text("htlk.mcp-event/0.1"),
            reference(Some(self.owner.key())),
            Integer(sequence),
            Integer(self.generation),
            Integer(self.now),
            text(kind),
            reference(interaction),
            payload,
        ]);
        self.set("event", &format!("{sequence:019}"), value).await
    }

    pub(in crate::store::mcp) async fn events(
        &self,
        after: i64,
        count: usize,
        budget: usize,
    ) -> Result<Vec<McpJournalFact>> {
        let Some(root) = self.root else {
            return Ok(vec![]);
        };
        let Some(start) = after.checked_add(1) else {
            return Ok(vec![]);
        };
        let page = self
            .index()?
            .evidence(
                root,
                "event",
                &format!("{start:019}"),
                &i64::MAX.to_string(),
                count,
            )
            .await?;
        let mut bytes = 0;
        let mut result = vec![];
        let limits = self.store.limits();
        for (id, object) in page {
            let fact = self.decode_event(&id, self.load(object).await?)?;
            bytes = journal::charged(bytes, &cbor::encode(&fact.payload, limits)?, &fact.kind)?;
            if bytes > budget {
                if result.is_empty() {
                    return Err(StoreError::Invalid);
                }
                break;
            }
            result.push(fact);
        }
        Ok(result)
    }

    fn decode_event(&self, id: &str, value: Value) -> Result<McpJournalFact> {
        let [
            tag,
            key,
            sequence,
            generation,
            time,
            kind,
            interaction,
            payload,
        ] = fields(&value)?;
        require(tag == &text("htlk.mcp-event/0.1") && key == &reference(Some(self.owner.key())))?;
        let sequence = positive(sequence)?;
        require(format!("{sequence:019}") == id)?;
        Ok(McpJournalFact {
            sequence,
            kind: string(kind)?.into(),
            generation: positive(generation)?,
            timestamp_ms: number(time)?,
            interaction_id: optional(interaction, digest)?,
            payload: payload.clone(),
        })
    }
}
