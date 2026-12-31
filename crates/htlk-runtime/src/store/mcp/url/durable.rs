//! Keep address and completion lookups independent of protected URL parameters,
//! consent results and the original RPC failure.
use super::*;
use crate::storage::codec::{digest, fields, number, optional, reference, require, text};
use Value::{Array, Bytes, Integer, Null};
use state::Scope;
mod required;

type Result<T> = std::result::Result<T, StoreError>;

struct Facts {
    callback: Option<Digest>,
    origin: Option<McpOperationOrigin>,
    deadline: i64,
    labels: SecurityLabels,
    result: Option<Digest>,
}

impl Facts {
    fn decode(tx: &Ledger<'_>, id: Digest, raw: &Value) -> Result<Self> {
        let [
            key,
            callback,
            origin,
            Integer(deadline @ 1..),
            Bytes(labels),
            result,
        ] = fields(raw)?
        else {
            return Err(StoreError::Corrupt);
        };
        require(key == &reference(Some(id)))?;
        Ok(Self {
            callback: optional(callback, digest)?,
            origin: optional(origin, |v| ledger::origin(tx.owner, v))?,
            deadline: *deadline,
            labels: state::labels(labels, tx.store.limits())?,
            result: optional(result, digest)?,
        })
    }

    async fn save(&self, tx: &mut Ledger<'_>, id: Digest) -> Result<()> {
        let raw = Array(vec![
            reference(Some(id)),
            reference(self.callback),
            self.origin.as_ref().map_or(Null, ledger::origin_value),
            Integer(self.deadline),
            Bytes(encode_protection(&self.labels, tx.store.limits())?),
            reference(self.result),
        ]);
        tx.set("url-facts", &id.to_string(), raw).await
    }

    fn merge(&mut self, new: Self, limits: &Limits) -> Result<()> {
        if self.origin != new.origin {
            return Err(StoreError::IdempotencyConflict);
        }
        if let Some(callback) = new.callback {
            if self.callback.is_some_and(|old| old != callback) || self.result.is_some() {
                return Err(StoreError::IdempotencyConflict);
            }
            self.callback = Some(callback);
        }
        self.labels = self
            .labels
            .union(&new.labels, limits)
            .map_err(StoreError::invalid)?;
        Ok(())
    }
}

fn address(id: Digest, raw: &Value) -> Result<(Digest, Digest, Digest)> {
    let [tag, key, server, session, params] = fields(raw)?;
    require(tag == &text("htlk.url/0.1") && key == &reference(Some(id)))?;
    Ok((digest(server)?, digest(session)?, digest(params)?))
}

fn receipt_key(input: &McpUrlSubmission<'_>, limits: &Limits) -> Result<String> {
    let actor = text(input.responder.principal());
    let key = text(input.idempotency_key);
    Ok(identity("url-consent", vec![actor, key], limits)?.to_string())
}

impl<'a> Ledger<'a> {
    fn scope(&self, server: Digest, session: Digest) -> Scope<'a> {
        Scope {
            owner: self.owner,
            server,
            session,
        }
    }

    async fn url_epoch(&self, server: Digest, session: Digest) -> Result<McpStoredSession> {
        let epoch = self.open_session(session).await?;
        if epoch.server != server {
            return Err(StoreError::Fenced);
        }
        Ok(epoch)
    }

    pub(super) async fn url_addresses(
        &self,
        after: Option<Digest>,
        maximum: usize,
    ) -> Result<Vec<(Digest, Digest, Digest)>> {
        let mut result = vec![];
        for id in self.ids("url", after, maximum).await? {
            let raw = self
                .get("url", &id.to_string())
                .await?
                .ok_or(StoreError::Corrupt)?;
            let (server, session, _) = address(id, &raw)?;
            result.push((id, server, session));
        }
        Ok(result)
    }

    pub(super) async fn complete_url(
        mut self,
        server: Digest,
        session: Digest,
        elicitation: &str,
    ) -> Result<(Self, McpUrlCompletion)> {
        self.url_epoch(server, session).await?;
        let id = state::url_id(
            self.scope(server, session),
            elicitation,
            self.store.limits(),
        )?;
        let key = id.to_string();
        if self.get("url", &key).await?.is_none()
            || self.get("url-completed", &key).await?.is_some()
        {
            return Ok((self, McpUrlCompletion::Ignored));
        }
        self.set("url-completed", &key, Integer(self.now)).await?;
        self.event("url_interaction_completed", None, reference(Some(id)))
            .await?;
        Ok((self, McpUrlCompletion::Recorded { interaction_id: id }))
    }

    pub(super) async fn track_url(
        mut self,
        source: &McpUrlCallback,
        maximum: usize,
    ) -> Result<(Self, Digest)> {
        let scope = self.scope(source.server, source.session);
        self.url_epoch(scope.server, scope.session).await?;
        let record = self.record(source.callback).await?;
        let (r, request) = parse_callback(self.owner, scope.session, record, self.store.limits())?;
        let facts = Facts {
            callback: Some(r.id),
            origin: r.origin,
            deadline: r.deadline_ms,
            labels: r.labels,
            result: None,
        };
        let id = self.register_url(scope, &request, facts, maximum).await?;
        self.event("url_interaction_known", Some(r.id), reference(Some(id)))
            .await?;
        Ok((self, id))
    }

    async fn register_url(
        &mut self,
        scope: Scope<'_>,
        request: &McpUrlRequest,
        facts: Facts,
        maximum: usize,
    ) -> Result<Digest> {
        let limits = self.store.limits();
        let id = state::url_id(scope, request.elicitation_id(), limits)?;
        state::bounded(request.params().as_bytes(), limits)?;
        if let Some(raw) = self.get("url", &id.to_string()).await? {
            let mut old = self.existing_url(scope, id, raw, request).await?;
            old.merge(facts, limits)?;
            old.save(self, id).await?;
        } else {
            self.insert_url(scope, id, request, maximum).await?;
            facts.save(self, id).await?;
        }
        Ok(id)
    }

    async fn existing_url(
        &self,
        scope: Scope<'_>,
        id: Digest,
        raw: Value,
        request: &McpUrlRequest,
    ) -> Result<Facts> {
        let (server, session, params) = address(id, &raw)?;
        require((server, session) == (scope.server, scope.session))?;
        let saved = self.url_request(scope, id, params).await?;
        if saved.params().digest() != request.params().digest() {
            return Err(StoreError::IdempotencyConflict);
        }
        self.url_facts(id).await
    }

    async fn insert_url(
        &mut self,
        scope: Scope<'_>,
        id: Digest,
        request: &McpUrlRequest,
        maximum: usize,
    ) -> Result<()> {
        self.increment("url", maximum).await?;
        let params = self
            .store
            .blobs()
            .put(request.params().as_bytes().to_vec())
            .await?;
        let value = Array(vec![
            text("htlk.url/0.1"),
            reference(Some(id)),
            reference(Some(scope.server)),
            reference(Some(scope.session)),
            reference(Some(params)),
        ]);
        self.set("url", &id.to_string(), value).await
    }

    async fn url_request(
        &self,
        scope: Scope<'_>,
        id: Digest,
        params: Digest,
    ) -> Result<McpUrlRequest> {
        let bytes = self.wire_bytes(params).await?;
        let limits = self.store.limits();
        let doc = JsonDocument::new(&bytes, limits).map_err(StoreError::corrupt)?;
        let request =
            McpUrlRequest::from_params(doc.value(), limits).map_err(StoreError::corrupt)?;
        require(state::url_id(scope, request.elicitation_id(), limits)? == id)?;
        Ok(request)
    }

    async fn url_facts(&self, id: Digest) -> Result<Facts> {
        let raw = self
            .get("url-facts", &id.to_string())
            .await?
            .ok_or(StoreError::Corrupt)?;
        Facts::decode(self, id, &raw)
    }

    async fn selected_url(&self, scope: Scope<'_>, id: Digest) -> Result<(McpUrlRequest, Facts)> {
        let raw = self
            .get("url", &id.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        let (server, session, params) = address(id, &raw)?;
        if (server, session) != (scope.server, scope.session) {
            return Err(StoreError::Missing);
        }
        let request = self.url_request(scope, id, params).await?;
        Ok((request, self.url_facts(id).await?))
    }

    pub(super) async fn inspect_url(
        &self,
        server: Digest,
        session: Digest,
        id: Digest,
    ) -> Result<McpStoredUrlInteraction> {
        let (request, facts) = self.selected_url(self.scope(server, session), id).await?;
        let epoch = self.session(session).await?;
        require(epoch.server == server)?;
        let completed = self.get("url-completed", &id.to_string()).await?;
        let mut r = McpStoredUrlInteraction {
            id,
            server,
            session,
            origin: facts.origin,
            callback_id: facts.callback,
            request,
            labels: facts.labels,
            consent: McpUrlConsent::Pending,
            completed_ms: optional(completed.as_ref().unwrap_or(&Null), number)?,
            deadline_ms: facts.deadline,
            session_closed: epoch.closed,
        };
        self.resolve_consent(&mut r, facts.result).await?;
        Ok(r)
    }

    async fn resolve_consent(
        &self,
        r: &mut McpStoredUrlInteraction,
        result: Option<Digest>,
    ) -> Result<()> {
        match (r.callback_id, result) {
            (Some(callback), None) => self.callback_consent(r, callback).await?,
            (None, Some(result)) => r.consent = self.saved_consent(result).await?,
            (None, None) => {},
            _ => return Err(StoreError::Corrupt),
        }
        Ok(())
    }

    async fn saved_consent(&self, digest: Digest) -> Result<McpUrlConsent> {
        let bytes = self.wire_bytes(digest).await?;
        let doc = JsonDocument::new(&bytes, self.store.limits()).map_err(StoreError::corrupt)?;
        McpUrlConsent::from_result(&doc).map_err(StoreError::corrupt)
    }

    async fn callback_consent(
        &self,
        r: &mut McpStoredUrlInteraction,
        callback: Digest,
    ) -> Result<()> {
        let original = self.record(callback).await?;
        require(original.session == r.session && original.origin == r.origin)?;
        let limits = self.store.limits();
        let doc = JsonDocument::new(&original.request, limits).map_err(StoreError::corrupt)?;
        let fields = state::inspection::check_params(&doc, &r.request, limits)?;
        r.labels = r
            .labels
            .union(&original.labels, limits)
            .map_err(StoreError::corrupt)?;
        if let Some(bytes) = original.reply {
            r.consent = state::inspection::consent_reply(&bytes, fields, limits)?;
        }
        Ok(())
    }

    pub(super) async fn consent_url(
        mut self,
        address: McpUrlAddress,
        input: &McpUrlSubmission<'_>,
    ) -> Result<(Self, Digest)> {
        let id = address.interaction_id;
        let scope = self.scope(address.server, address.session);
        let (request, facts) = self.selected_url(scope, id).await?;
        if input.request_digest != request.params().digest() {
            return Err(StoreError::IdempotencyConflict);
        }
        let key = receipt_key(input, self.store.limits())?;
        let digest = hash_bytes(input.result.as_bytes());
        let receipt = Array(vec![reference(Some(id)), reference(Some(digest))]);
        if let Some(old) = self.get("url-receipt", &key).await? {
            if receipt != old {
                return Err(StoreError::IdempotencyConflict);
            }
            self.verify_consent(&facts, digest).await?;
        } else {
            self.accept_consent(address, input, facts).await?;
            self.set("url-receipt", &key, receipt).await?;
        }
        Ok((self, digest))
    }

    async fn verify_consent(&self, facts: &Facts, digest: Digest) -> Result<()> {
        require(facts.callback.is_none() && facts.result == Some(digest))?;
        self.saved_consent(digest).await.map(|_| ())
    }

    async fn accept_consent(
        &mut self,
        address: McpUrlAddress,
        input: &McpUrlSubmission<'_>,
        mut facts: Facts,
    ) -> Result<()> {
        self.url_epoch(address.server, address.session).await?;
        if facts.callback.is_some() {
            return Err(StoreError::Invalid);
        }
        if facts.result.is_some() {
            return Err(StoreError::IdempotencyConflict);
        }
        self.until(facts.deadline)?;
        let bytes = input.result.as_bytes();
        state::bounded(bytes, self.store.limits())?;
        facts.labels = facts
            .labels
            .union(&input.labels, self.store.limits())
            .map_err(StoreError::invalid)?;
        facts.result = Some(self.store.blobs().put(bytes.to_vec()).await?);
        facts.save(self, address.interaction_id).await?;
        self.event(
            "url_consent_recorded",
            None,
            reference(Some(address.interaction_id)),
        )
        .await
    }
}
