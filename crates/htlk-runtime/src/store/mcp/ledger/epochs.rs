use super::*;
use htlk_executable::cbor::Value::Bool;

impl<'a> Ledger<'a> {
    pub(in crate::store::mcp) async fn acquire(
        p: &'a portable::Handle,
        prototype: &'a McpOwner,
        now: i64,
        expires: i64,
    ) -> Result<McpOwner> {
        let mut ledger = Self::read(p, prototype).await?;
        ledger.now = ledger.store.authority().now(now).await?;
        if ledger.head.is_some_and(|h| h.eligible_ms > ledger.now) {
            return Err(StoreError::Fenced);
        }
        if expires <= ledger.now {
            return Err(StoreError::Invalid);
        }
        ledger.generation = ledger
            .generation
            .checked_add(1)
            .ok_or(StoreError::Invalid)?;
        ledger.ownership = Ownership::Acquire {
            owner: prototype.key(),
            until_ms: expires,
        };
        let owner = McpOwner::new(
            prototype.host().clone(),
            prototype.scope().clone(),
            ledger.generation,
            ledger.store.limits(),
        )
        .map_err(StoreError::invalid)?;
        ledger
            .event("owner_acquired", None, Integer(expires))
            .await?;
        ledger.commit().await?;
        Ok(owner)
    }

    pub(in crate::store::mcp) async fn renew(mut self, expires: i64) -> Result<()> {
        if expires <= self.now || expires < self.head.ok_or(StoreError::Missing)?.eligible_ms {
            return Err(StoreError::Invalid);
        }
        self.ownership = Ownership::Renew(self.host_lease(), expires);
        self.event("owner_renewed", None, Integer(expires)).await?;
        self.commit().await
    }

    pub(in crate::store::mcp) async fn release(mut self) -> Result<()> {
        self.ownership = Ownership::Park(self.host_lease(), self.now);
        self.event("owner_released", None, Null).await?;
        self.commit().await
    }

    fn session_id(&self, server: Digest, epoch: i64) -> Result<Digest> {
        identity(
            "session",
            vec![
                text(&self.stream.namespace),
                reference(Some(self.owner.key())),
                reference(Some(server)),
                Integer(epoch),
            ],
            self.store.limits(),
        )
    }

    pub(in crate::store::mcp) async fn open(
        p: &'a portable::Handle,
        owner: &'a McpOwner,
        server: Digest,
        now: i64,
    ) -> Result<McpStoredSession> {
        let mut ledger = Self::read(p, owner).await?;
        ledger.authorize(p, now, true).await?;
        let epoch = ledger.allocate("htlk.epoch/0.1").await?;
        let id = ledger.session_id(server, epoch)?;
        let session = McpStoredSession {
            id,
            server,
            epoch: epoch as u64,
            generation: ledger.generation,
            closed: false,
        };
        ledger.write_session(&session).await?;
        ledger
            .event("session_opened", None, reference(Some(id)))
            .await?;
        ledger.commit().await?;
        Ok(session)
    }

    async fn write_session(&mut self, s: &McpStoredSession) -> Result<()> {
        self.set(
            "session",
            &s.id.to_string(),
            Array(vec![
                text("htlk.session/0.1"),
                Integer(s.epoch as i64),
                reference(Some(s.server)),
                Integer(s.generation),
                Bool(s.closed),
            ]),
        )
        .await
    }

    pub(in crate::store::mcp) async fn session(&self, id: Digest) -> Result<McpStoredSession> {
        let raw = self
            .get("session", &id.to_string())
            .await?
            .ok_or(StoreError::Missing)?;
        let [tag, n, server, generation, Bool(closed)] = fields(&raw)? else {
            return Err(StoreError::Corrupt);
        };
        let epoch = positive(n)?;
        let server = digest(server)?;
        require(tag == &text("htlk.session/0.1") && self.session_id(server, epoch)? == id)?;
        Ok(McpStoredSession {
            id,
            epoch: epoch as u64,
            server,
            generation: positive(generation)?,
            closed: *closed,
        })
    }

    pub(in crate::store::mcp) async fn close(mut self, id: Digest) -> Result<()> {
        let mut session = self.session(id).await?;
        if session.generation != self.generation {
            return Err(StoreError::Fenced);
        }
        if session.closed {
            return Ok(());
        }
        session.closed = true;
        self.write_session(&session).await?;
        self.event("session_closed", None, reference(Some(id)))
            .await?;
        self.commit().await
    }
}
