//! Validate persisted ancestry, attempt identity and charged reservations on recovery.
use super::*;

pub(in crate::store::mcp) fn validate(
    db: &Db,
    owner: &McpOwner,
    interaction: &McpStoredInteraction,
    limits: &Limits,
) -> Result<(), StoreError> {
    check_parent(db, owner, interaction, limits)?;
    validate_from(Source::Sql(db), owner, interaction, limits).map(|_| ())
}

pub(in crate::store::mcp) fn validate_from(
    db: Source<'_>,
    owner: &McpOwner,
    interaction: &McpStoredInteraction,
    limits: &Limits,
) -> Result<bool, StoreError> {
    let McpOwnerScope::Run(run) = owner.scope() else {
        return Err(StoreError::Invalid);
    };
    let request = JsonDocument::new(&interaction.request, limits).map_err(StoreError::corrupt)?;
    let method = text(request.value(), "method")?;
    let Some(origin) = &interaction.origin else {
        return if method == "roots/list" {
            Ok(false)
        } else {
            Err(StoreError::Corrupt)
        };
    };
    check_attempt(db, run, interaction, origin, limits)?;
    if interaction.call_charged && method != "roots/list" {
        check_reservation(db, run, interaction, origin, limits)?;
        return Ok(true);
    }
    Ok(false)
}

fn check_parent(
    db: &Db,
    owner: &McpOwner,
    interaction: &McpStoredInteraction,
    limits: &Limits,
) -> Result<(), StoreError> {
    if let Some(parent) = interaction.parent_interaction {
        let parent =
            super::super::interaction(db, owner, parent, limits)?.ok_or(StoreError::Corrupt)?;
        validate_parent(&parent, interaction)?;
    } else if interaction.depth != 1 {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}

pub(in crate::store::mcp) fn validate_parent(
    parent: &McpStoredInteraction,
    interaction: &McpStoredInteraction,
) -> Result<(), StoreError> {
    if parent.origin != interaction.origin
        || parent.session != interaction.session
        || parent.depth.checked_add(1) != Some(interaction.depth)
        || parent.deadline_ms < interaction.deadline_ms
    {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}

fn check_attempt(
    db: Source<'_>,
    run: &RunId,
    interaction: &McpStoredInteraction,
    origin: &McpOperationOrigin,
    limits: &Limits,
) -> Result<(), StoreError> {
    let attempt = record(
        db,
        run,
        RecordFamily::Attempt,
        &origin.attempt_id.to_string(),
        limits,
    )?;
    check_identity(&attempt, origin, limits)?;
    if interaction.generation > db.header(run)?.fence {
        return Err(StoreError::Corrupt);
    }
    server_matches(db, interaction.session, &attempt)
}

fn check_identity(
    attempt: &StoredRecord,
    origin: &McpOperationOrigin,
    limits: &Limits,
) -> Result<(), StoreError> {
    if text(&attempt.payload, "invocation_id")? != origin.invocation_id.to_string()
        || AttemptId::new(
            origin.invocation_id,
            u64::try_from(number(&attempt.payload, "number")?).map_err(StoreError::corrupt)?,
            limits,
        )
        .map_err(StoreError::corrupt)?
            != origin.attempt_id
    {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}

fn check_reservation(
    db: Source<'_>,
    run: &RunId,
    interaction: &McpStoredInteraction,
    origin: &McpOperationOrigin,
    limits: &Limits,
) -> Result<(), StoreError> {
    let reservation = record(
        db,
        run,
        RecordFamily::Reservation,
        &format!("client:{}", interaction.id),
        limits,
    )?;
    if interaction.outstanding {
        accounting::outstanding_keys(db, origin, &reservation, limits)?;
        return Ok(());
    }
    if !reservation.final_record
        || number(&reservation.payload, "calls_spent")? != 1
        || text(&reservation.payload, "invocation_id")? != origin.invocation_id.to_string()
    {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}
