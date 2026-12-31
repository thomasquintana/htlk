//! Deterministic portable objects. Decoding verifies structure, not authority.
use crate::{identity::RunId, store::StoreError};
use htlk_executable::{cbor::Value, digest::Digest};

pub(super) mod checkpoint;
pub use checkpoint::{Checkpoint, Dependencies, Snapshot};
mod index;
mod legacy;
pub use legacy::export_journal;
mod journal;
mod manifest;
pub use index::{Index, IndexKey};
pub(crate) use journal::kind;
pub use journal::{Batch, Segment};
pub use manifest::Manifest;

type Result<T> = std::result::Result<T, StoreError>;
const INVALID: StoreError = StoreError::Corrupt;
const VERSION: &str = "0.1";

/// A run in one persistent storage namespace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stream {
    /// Portable namespace.
    pub namespace: String,
    /// Opaque run name, never a path.
    pub run: RunId,
}

impl Stream {
    fn check(&self) -> Result<()> {
        require(super::valid_namespace(&self.namespace))
    }

    fn prefix(&self, kind: &str) -> [Value; 4] {
        [
            text(kind),
            text(VERSION),
            text(&self.namespace),
            text(self.run.as_str()),
        ]
    }

    fn fields<'a, const N: usize>(&self, kind: &str, value: &'a Value) -> Result<&'a [Value; N]> {
        self.check()?;
        let values = list(value)?;
        require(values.starts_with(&self.prefix(kind)))?;
        values[4..].try_into().map_err(|_| INVALID)
    }
}

pub(crate) fn require(valid: bool) -> Result<()> {
    valid.then_some(()).ok_or(INVALID)
}

pub(crate) fn text(value: &str) -> Value {
    Value::Text(value.into())
}

pub(crate) fn string(value: &Value) -> Result<&str> {
    match value {
        Value::Text(s) => Ok(s),
        _ => Err(INVALID),
    }
}

pub(crate) fn bytes(value: &Value) -> Result<&[u8]> {
    match value {
        Value::Bytes(b) => Ok(b),
        _ => Err(INVALID),
    }
}

pub(super) fn list(value: &Value) -> Result<&[Value]> {
    match value {
        Value::Array(items) => Ok(items),
        _ => Err(INVALID),
    }
}

pub(crate) fn fields<const N: usize>(value: &Value) -> Result<&[Value; N]> {
    list(value)?.try_into().map_err(|_| INVALID)
}

pub(crate) fn number(value: &Value) -> Result<i64> {
    match value {
        Value::Integer(n) if *n >= 0 => Ok(*n),
        _ => Err(INVALID),
    }
}

pub(crate) fn positive(value: &Value) -> Result<i64> {
    let n = number(value)?;
    require(n > 0)?;
    Ok(n)
}

pub(crate) fn digest(value: &Value) -> Result<Digest> {
    string(value)?.parse().map_err(|_| INVALID)
}

pub(crate) fn optional<'a, T>(
    value: &'a Value,
    read: impl FnOnce(&'a Value) -> Result<T>,
) -> Result<Option<T>> {
    if matches!(value, Value::Null) {
        Ok(None)
    } else {
        read(value).map(Some)
    }
}

pub(crate) fn reference(digest: Option<Digest>) -> Value {
    digest.map_or(Value::Null, |d| text(&d.to_string()))
}

fn status(value: &Value) -> Result<crate::records::RunStatus> {
    use crate::records::RunStatus;
    match string(value)? {
        "running" => Ok(RunStatus::Running),
        "succeeded" => Ok(RunStatus::Succeeded),
        "failed" => Ok(RunStatus::Failed),
        "cancelled" => Ok(RunStatus::Cancelled),
        _ => Err(INVALID),
    }
}

impl From<super::BlobError> for StoreError {
    fn from(error: super::BlobError) -> Self {
        match error {
            super::BlobError::Invalid | super::BlobError::Limit => Self::Invalid,
            super::BlobError::Missing => Self::Missing,
            super::BlobError::Corrupt => Self::Corrupt,
            super::BlobError::Unavailable => Self::Closed,
        }
    }
}
