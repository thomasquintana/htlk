//! Pin every authoritative graph read to the predecessor compared in the
//! final publication. In particular, never trust the caller's usage key set.
use super::*;

impl Ledger<'_> {
    pub(in crate::store::mcp) fn admit(
        &self,
        session: &McpStoredSession,
        input: run::Admission<'_>,
    ) -> Result<(SecurityLabels, i64)> {
        match self.owner.scope() {
            McpOwnerScope::Host(_) if input.origin.is_none() => Ok((input.labels, input.deadline)),
            McpOwnerScope::Host(_) => Err(StoreError::Invalid),
            McpOwnerScope::Run(_) => {
                let state = self.view.as_ref().ok_or(StoreError::Fenced)?.state();
                let source = run::Source::Pinned(state, session);
                run::admit_from(source, self.owner, input, self.now, self.store.limits())
            },
        }
    }

    pub(super) fn check_origin(
        &mut self,
        r: &McpStoredInteraction,
        session: &McpStoredSession,
    ) -> Result<()> {
        let limits = self.store.limits();
        let request = JsonDocument::new(&r.request, limits).map_err(StoreError::corrupt)?;
        let method = string(field(map(request.value())?, "method")?)?;
        let (labels, deadline) = self.admit(
            session,
            run::Admission {
                session: r.session,
                origin: r.origin.as_ref(),
                method,
                labels: r.labels.clone(),
                deadline: r.deadline_ms,
            },
        )?;
        if labels != r.labels {
            return Err(StoreError::Conflict);
        }
        self.until(deadline)
    }

    pub(super) async fn accounting(
        &mut self,
        r: &McpStoredInteraction,
        acquiring: bool,
    ) -> Result<()> {
        if matches!(self.owner.scope(), McpOwnerScope::Host(_)) {
            return Ok(());
        }
        let session = self.session(r.session).await?;
        let view = self.view.as_ref().ok_or(StoreError::Fenced)?;
        let state = view.state();
        let limits = self.store.limits();
        let source = run::Source::Pinned(state, &session);
        if let Some(change) = run::changes(source, self.owner, r, self.now, limits, acquiring)? {
            require(self.entry.is_none())?;
            self.entry = Some(change.entry(state.header(), self.owner, self.now, limits)?);
        }
        Ok(())
    }
}
