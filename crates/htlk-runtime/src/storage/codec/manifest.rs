//! Immutable run head, selected only by the publication authority.
use super::{
    INVALID, Result, Stream, digest, number, optional, positive, reference, require, status, text,
};
use crate::{identity::ScopeInstanceId, records::RunStatus, store::RunHeader};
use htlk_executable::{
    cbor::{
        self, Limits,
        Value::{Array, Integer},
    },
    digest::Digest,
};

/// A version of the accepted history and its immutable navigation roots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Manifest {
    /// Exact stream.
    pub stream: Stream,
    /// Per-stream generation.
    pub generation: i64,
    /// Prior manifest digest.
    pub previous: Option<Digest>,
    /// Active graph.
    pub fingerprint: Digest,
    /// Active scope.
    pub root: ScopeInstanceId,
    /// Committed lifecycle.
    pub status: RunStatus,
    /// Last decision time.
    pub timestamp_ms: i64,
    /// Last included decision.
    pub through: i64,
    /// Last journal segment.
    pub segment: Digest,
    /// Most recent complete checkpoint, if any.
    pub checkpoint: Option<Digest>,
    /// Root of immutable index.
    pub index: Digest,
}

impl Manifest {
    fn check(&self) -> Result<()> {
        self.stream.check()?;
        require(self.generation >= 1 && self.through >= 1 && self.timestamp_ms >= 0)?;
        require((self.generation == 1) == self.previous.is_none())
    }

    /// Encode the exact versioned reference set.
    ///
    /// # Errors
    /// Invalid header, ancestry or encoding limits.
    pub fn encode(&self, limits: &Limits) -> Result<Vec<u8>> {
        self.check()?;
        let mut values = self.stream.prefix("htlk.manifest").to_vec();
        values.extend([
            Integer(self.generation),
            reference(self.previous),
            reference(Some(self.fingerprint)),
            text(&self.root.to_string()),
            text(self.status.as_str()),
            Integer(self.timestamp_ms),
            Integer(self.through),
            reference(Some(self.segment)),
            reference(self.checkpoint),
            reference(Some(self.index)),
        ]);
        Ok(cbor::encode(&Array(values), limits)?)
    }

    /// Decode the selected stream's header. The caller verifies the authority digest.
    ///
    /// # Errors
    /// Malformed, incompatible or out-of-bound objects.
    pub fn decode(stream: &Stream, data: &[u8], limits: &Limits) -> Result<Self> {
        let value = cbor::decode(data, limits)?;
        let [
            generation,
            previous,
            graph,
            root,
            state,
            time,
            through,
            segment,
            checkpoint,
            index,
        ] = stream.fields("htlk.manifest", &value)?;
        let result = Self {
            stream: stream.clone(),
            generation: positive(generation)?,
            previous: optional(previous, digest)?,
            fingerprint: digest(graph)?,
            root: super::string(root)?.parse().map_err(|_| INVALID)?,
            status: status(state)?,
            timestamp_ms: number(time)?,
            through: positive(through)?,
            segment: digest(segment)?,
            checkpoint: optional(checkpoint, digest)?,
            index: digest(index)?,
        };
        result.check()?;
        Ok(result)
    }

    /// Verify that a completed replay exactly reaches the selected manifest.
    ///
    /// # Errors
    /// Returns corruption on inconsistent history or truncation.
    pub fn verify(&self, header: &RunHeader, segment: Digest) -> Result<()> {
        self.check()?;
        require(self.stream.run == header.run_id && self.fingerprint == header.fingerprint)?;
        require(self.root == header.root_scope && self.status == header.status)?;
        require(self.timestamp_ms == header.last_time_ms && self.through == header.sequence)?;
        require(self.segment == segment)
    }
}
