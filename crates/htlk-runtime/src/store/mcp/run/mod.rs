//! Client work shares the existing run journal, authority and ancestor reservations.
use super::*;
use crate::identity::{AttemptId, InvocationId};
use crate::mcp::client::McpOperationOrigin;
use htlk_executable::ExecutionLimits;
use std::collections::BTreeSet;
mod accounting;
mod admission;
mod recovery;
pub(super) use accounting::{changes, release, reserve};
pub(super) use admission::{Admission, admit, admit_from};
pub(super) use recovery::{validate, validate_from, validate_parent};

#[derive(Clone, Copy)]
pub(super) enum Source<'a> {
    Sql(&'a Db),
    Pinned(&'a ReplayState, &'a McpStoredSession),
}

impl Source<'_> {
    fn header(self, run: &RunId) -> Result<RunHeader, StoreError> {
        match self {
            Self::Sql(db) => load_header(db, run),
            Self::Pinned(state, _) if &state.header().run_id == run => Ok(state.header().clone()),
            _ => Err(StoreError::Corrupt),
        }
    }
}

fn record(
    db: Source<'_>,
    run: &RunId,
    family: RecordFamily,
    id: &str,
    limits: &Limits,
) -> Result<StoredRecord, StoreError> {
    match db {
        Source::Sql(db) => sql_record(db, run, family, id, limits),
        Source::Pinned(state, _) if &state.header().run_id == run => state
            .record(&RecordKey { family, id: id.into() })
            .cloned()
            .ok_or(StoreError::Missing),
        _ => Err(StoreError::Corrupt),
    }
}

fn sql_record(
    db: &Db,
    run: &RunId,
    family: RecordFamily,
    id: &str,
    limits: &Limits,
) -> Result<StoredRecord, StoreError> {
    let mut statement = db.prepare(
        "SELECT revision,final,payload FROM records WHERE run_id=?1 AND family=?2 AND record_id=?3",
    )?;
    let mut rows = statement.query(params![run.as_str(), family.as_str(), id])?;
    let row = rows.next()?.ok_or(StoreError::Missing)?;
    Ok(StoredRecord {
        key: RecordKey { family, id: id.into() },
        revision: row.get(0)?,
        final_record: row.get(1)?,
        payload: cbor::decode(
            row.get_ref(2)?.as_blob().map_err(StoreError::corrupt)?,
            limits,
        )?,
    })
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str, StoreError> {
    if let Value::Text(text) = field(map(value)?, key)? {
        Ok(text)
    } else {
        Err(StoreError::Corrupt)
    }
}

fn number(value: &Value, key: &str) -> Result<i64, StoreError> {
    if let Value::Integer(value) = field(map(value)?, key)? {
        Ok(*value)
    } else {
        Err(StoreError::Corrupt)
    }
}

fn protection(value: &Value, limits: &Limits) -> Result<SecurityLabels, StoreError> {
    match map(value)?.get("influence_labels") {
        Some(value) => SecurityLabels::from_value(value, limits).map_err(StoreError::corrupt),
        None => Ok(SecurityLabels::default()),
    }
}

fn parent(
    db: Source<'_>,
    run: &RunId,
    scope: &StoredRecord,
    limits: &Limits,
) -> Result<Option<StoredRecord>, StoreError> {
    Ok(match map(&scope.payload)?.get("parent_invocation") {
        Some(Value::Text(parent)) => {
            Some(record(db, run, RecordFamily::Invocation, parent, limits)?)
        },
        None | Some(Value::Null) => None,
        _ => return Err(StoreError::Corrupt),
    })
}

fn server_matches(
    db: Source<'_>,
    session: Digest,
    attempt: &StoredRecord,
) -> Result<(), StoreError> {
    let server: String = match db {
        Source::Pinned(_, s) if session == s.id => s.server.to_string(),
        Source::Pinned(..) => return Err(StoreError::Corrupt),
        Source::Sql(db) => db.query_row(
            "SELECT server_digest FROM mcp_epochs WHERE session_id=?1",
            [session.to_string()],
            |row| row.get(0),
        )?,
    };
    if text(&attempt.payload, "server_digest")? != server {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}
