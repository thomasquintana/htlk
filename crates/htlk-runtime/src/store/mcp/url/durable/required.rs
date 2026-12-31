//! Bind the exact typed request and original error to its ordered URL IDs.
use super::*;

impl Ledger<'_> {
    pub(in crate::store::mcp::url) async fn require_urls(
        mut self,
        server: Digest,
        session: Digest,
        input: &Required,
    ) -> Result<(Self, Vec<Digest>)> {
        let epoch = self.server_epoch(server, session).await?;
        let scope = self.scope(server, session);
        let (labels, deadline) = self.admit(
            &epoch,
            run::Admission {
                session,
                origin: input.origin.as_ref(),
                method: "elicitation/create",
                labels: input.labels.clone(),
                deadline: input.deadline_ms,
            },
        )?;
        self.until(deadline)?;
        let mut ids = vec![];
        for request in input.required.interactions() {
            let facts = Facts {
                origin: input.origin.clone(),
                callback: None,
                labels: labels.clone(),
                deadline,
                result: None,
            };
            ids.push(
                self.register_url(scope, request, facts, input.maximum_records)
                    .await?,
            );
        }
        let links = Array(ids.iter().map(|id| reference(Some(*id))).collect());
        self.save_error(scope, input, labels, links.clone()).await?;
        self.event("url_required_error", None, links).await?;
        Ok((self, ids))
    }

    async fn save_error(
        &mut self,
        scope: Scope<'_>,
        input: &Required,
        labels: SecurityLabels,
        links: Value,
    ) -> Result<()> {
        let rpc = &input.request_id;
        let limits = self.store.limits();
        let bytes = input.required.error().as_bytes();
        state::bounded(bytes, limits)?;
        state::bounded(&cbor::encode(&rpc.to_value(), limits)?, limits)?;
        let id = state::error_id(scope, rpc, limits)?;
        let labels = self.error_labels(scope, id, input, labels).await?;
        let raw = self.store.blobs().put(bytes.to_vec()).await?;
        let value = Array(vec![
            text("htlk.url-error/0.1"),
            reference(Some(id)),
            rpc.to_value(),
            reference(Some(raw)),
            links,
            input.origin.as_ref().map_or(Null, ledger::origin_value),
            Bytes(encode_protection(&labels, self.store.limits())?),
        ]);
        self.set("url-error", &id.to_string(), value).await
    }

    async fn error_labels(
        &mut self,
        scope: Scope<'_>,
        id: Digest,
        input: &Required,
        labels: SecurityLabels,
    ) -> Result<SecurityLabels> {
        let Some(value) = self.get("url-error", &id.to_string()).await? else {
            self.increment("url-error", input.maximum_records).await?;
            return Ok(labels);
        };
        let old = self
            .decode_error(scope, &input.request_id, id, value)
            .await?;
        if old.error.as_bytes() != input.required.error().as_bytes() || old.origin != input.origin {
            return Err(StoreError::IdempotencyConflict);
        }
        old.labels
            .union(&labels, self.store.limits())
            .map_err(StoreError::invalid)
    }

    pub(in crate::store::mcp::url) async fn required_error(
        &self,
        server: Digest,
        session: Digest,
        rpc: &McpRequestId,
    ) -> Result<McpStoredUrlRequiredError> {
        let scope = self.scope(server, session);
        let id = state::error_id(scope, rpc, self.store.limits())?;
        let raw = self
            .get("url-error", &id.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        self.decode_error(scope, rpc, id, raw).await
    }

    async fn decode_error(
        &self,
        scope: Scope<'_>,
        rpc: &McpRequestId,
        id: Digest,
        raw: Value,
    ) -> Result<McpStoredUrlRequiredError> {
        let [tag, key, request, body, links, origin, Bytes(labels)] = fields(&raw)? else {
            return Err(StoreError::Corrupt);
        };
        require(
            [tag, key, request]
                == [
                    &text("htlk.url-error/0.1"),
                    &reference(Some(id)),
                    &rpc.to_value(),
                ],
        )?;
        let bytes = self.wire_bytes(digest(body)?).await?;
        let limits = self.store.limits();
        let error = McpRpcError::from_bytes(&bytes, limits).map_err(StoreError::corrupt)?;
        Ok(McpStoredUrlRequiredError {
            interactions: ordered_links(scope, &error, links, limits)?,
            request_id: rpc.clone(),
            error,
            origin: optional(origin, |v| ledger::origin(self.owner, v))?,
            labels: state::labels(labels, limits)?,
        })
    }
}

fn ordered_links(
    scope: Scope<'_>,
    error: &McpRpcError,
    links: &Value,
    limits: &Limits,
) -> Result<Vec<Digest>> {
    let required = McpUrlRequiredError::parse(error, limits.max_document_bytes, limits)
        .map_err(StoreError::corrupt)?
        .ok_or(StoreError::Corrupt)?;
    let ids = required
        .interactions()
        .iter()
        .map(|r| state::url_id(scope, r.elicitation_id(), limits))
        .collect::<Result<Vec<_>>>()?;
    require(links == &Array(ids.iter().map(|id| reference(Some(*id))).collect()))?;
    Ok(ids)
}
