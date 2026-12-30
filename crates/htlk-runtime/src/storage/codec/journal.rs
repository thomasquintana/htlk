//! Run segments preserve complete physical commit boundaries.
use super::{
    INVALID, Result, Stream, VERSION, bytes, digest, fields, list, number, optional, positive,
    reference, require, string, text,
};
use crate::store::{JournalEntry, JournalEvent, RecordFamily, ReplayState};
use htlk_executable::{
    cbor::{
        self, Limits, Value,
        Value::{Array, Integer},
    },
    digest::Digest,
};
use std::collections::BTreeSet;

/// The logical decisions made visible together by one publication.
#[derive(Clone, Debug, PartialEq)]
pub struct Batch {
    /// Stable publication identity shared by every participant.
    pub id: String,
    /// Contiguous, nonempty list of decisions.
    pub entries: Vec<JournalEntry>,
}

/// One immutable link in a run's history.
#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    /// Expected stream identity.
    pub stream: Stream,
    /// Digest of the previous accepted segment, absent at creation.
    pub previous: Option<Digest>,
    /// Complete batches in sequence order.
    pub batches: Vec<Batch>,
}

impl Segment {
    /// Encode an immutable segment after checking order and payload structure.
    ///
    /// # Errors
    /// Rejects invalid framing, sequence, attribution or codec limits.
    pub fn encode(&self, limits: &Limits) -> Result<Vec<u8>> {
        let (first, last) = self.bounds(limits)?;
        let mut items = self.stream.prefix("htlk.journal").to_vec();
        let batches = self
            .batches
            .iter()
            .map(|b| b.encode(limits))
            .collect::<Result<_>>()?;
        items.extend([
            Integer(first),
            Integer(last),
            reference(self.previous),
            Array(batches),
        ]);
        Ok(cbor::encode(&Array(items), limits)?)
    }

    /// Check a fetched segment against a trusted stream and predecessor.
    /// `after` is the preceding last sequence, digest and committed time.
    ///
    /// # Errors
    /// Rejects wrong links, gaps, malformed events and noncanonical bytes.
    pub fn decode(
        stream: &Stream,
        after: Option<(i64, Digest, i64)>,
        data: &[u8],
        limits: &Limits,
    ) -> Result<Self> {
        let value = cbor::decode(data, limits)?;
        let [first, last, previous, batches] = stream.fields("htlk.journal", &value)?;
        let previous = optional(previous, digest)?;
        require(previous == after.map(|(_, d, _)| d))?;
        let mut retained = 0usize;
        let batches = list(batches)?
            .iter()
            .map(|v| {
                let count = list(&fields::<4>(v)?[3])?.len();
                retained = retained.saturating_add(count.saturating_mul(stream.run.as_str().len()));
                require(retained <= limits.max_document_bytes)?;
                Batch::decode(stream, v, limits)
            })
            .collect::<Result<_>>()?;
        let result = Self {
            stream: stream.clone(),
            previous,
            batches,
        };
        let bounds = result.bounds(limits)?;
        require(bounds == (positive(first)?, positive(last)?))?;
        if let Some((sequence, _, time)) = after {
            require(sequence.checked_add(1) == Some(bounds.0))?;
            require(result.batches[0].entries[0].timestamp_ms >= time)?;
        }
        Ok(result)
    }

    fn bounds(&self, limits: &Limits) -> Result<(i64, i64)> {
        self.stream.check()?;
        let first = self.batches.first().ok_or(INVALID)?.bounds()?.0;
        require((first == 1) == self.previous.is_none())?;
        let mut ids = BTreeSet::new();
        let mut through = first - 1;
        let mut time = 0;
        let mut retained = 0usize;
        for batch in &self.batches {
            retained = retained.saturating_add(
                batch
                    .entries
                    .len()
                    .saturating_mul(self.stream.run.as_str().len()),
            );
            require(retained <= limits.max_document_bytes)?;
            require(!batch.id.is_empty() && ids.insert(&batch.id))?;
            batch.bounds()?;
            for entry in &batch.entries {
                through = through.checked_add(1).ok_or(INVALID)?;
                require(entry.run_id == self.stream.run && entry.sequence == through)?;
                require(entry.record_version == VERSION && entry.timestamp_ms >= time)?;
                check_payload(entry, limits)?;
                time = entry.timestamp_ms;
            }
        }
        Ok((first, through))
    }
}

impl Batch {
    fn bounds(&self) -> Result<(i64, i64)> {
        let first = self.entries.first().ok_or(INVALID)?.sequence;
        require(first > 0)?;
        Ok((first, self.entries.last().ok_or(INVALID)?.sequence))
    }

    fn encode(&self, limits: &Limits) -> Result<Value> {
        let (first, last) = self.bounds()?;
        let entries = self
            .entries
            .iter()
            .map(|entry| {
                Ok(Array(vec![
                    Integer(entry.sequence),
                    text(kind(entry.event)),
                    text(VERSION),
                    text(&entry.actor),
                    Integer(entry.timestamp_ms),
                    text(&entry.causation),
                    entry.command_id.as_deref().map_or(Value::Null, text),
                    Value::Bytes(cbor::encode(&entry.payload, limits)?),
                ]))
            })
            .collect::<Result<_>>()?;
        Ok(Array(vec![
            text(&self.id),
            Integer(first),
            Integer(last),
            Array(entries),
        ]))
    }

    fn decode(stream: &Stream, value: &Value, limits: &Limits) -> Result<Self> {
        let [id, first, last, entries] = fields(value)?;
        let entries = list(entries)?
            .iter()
            .map(|v| {
                let [seq, event, version, actor, time, cause, command, payload] = fields(v)?;
                require(string(version)? == VERSION)?;
                Ok(JournalEntry {
                    run_id: stream.run.clone(),
                    sequence: positive(seq)?,
                    event: JournalEvent::parse(string(event)?)?,
                    record_version: VERSION,
                    actor: string(actor)?.into(),
                    timestamp_ms: number(time)?,
                    causation: string(cause)?.into(),
                    command_id: optional(command, string)?.map(String::from),
                    payload: cbor::decode(bytes(payload)?, limits)?,
                })
            })
            .collect::<Result<_>>()?;
        let batch = Self {
            id: string(id)?.into(),
            entries,
        };
        require(batch.bounds()? == (positive(first)?, positive(last)?))?;
        Ok(batch)
    }
}

fn kind(event: JournalEvent) -> &'static str {
    match event {
        JournalEvent::RunCreated => "run_created",
        JournalEvent::RunInitialized => "run_initialized",
        JournalEvent::OwnershipAcquired => "ownership_acquired",
        JournalEvent::OwnershipRenewed => "ownership_renewed",
        JournalEvent::OwnershipParked => "ownership_parked",
        JournalEvent::RecordsCommitted => "records_committed",
        JournalEvent::TerminalReceipt => "terminal_receipt",
        JournalEvent::ArtifactExpired => "artifact_expired",
    }
}

fn check_payload(entry: &JournalEntry, limits: &Limits) -> Result<()> {
    use JournalEvent::*;
    if entry.sequence == 1 {
        ReplayState::begin(entry, limits)?;
        return Ok(());
    }
    let value = &entry.payload;
    match entry.event {
        RunCreated => Err(INVALID),
        RunInitialized => {
            let [body, receipt] = fields(value)?;
            fields::<6>(receipt)?;
            check_body(body)
        },
        OwnershipAcquired | OwnershipRenewed | OwnershipParked => {
            let [owner, fence, time] = fields(value)?;
            require(string(owner)? == entry.actor && entry.command_id.is_none())?;
            positive(fence)?;
            require(number(time)? >= entry.timestamp_ms)
        },
        RecordsCommitted => {
            let [owner, fence, body] = fields(value)?;
            string(owner)?;
            positive(fence)?;
            require(entry.command_id.is_some())?;
            check_body(body)
        },
        TerminalReceipt | ArtifactExpired => check_body(value),
    }
}

fn check_body(body: &Value) -> Result<()> {
    let [writes, status, root, expected] = fields(body)?;
    let mut prior = None;
    for write in list(writes)? {
        let [family, id, previous, final_record, _] = fields(write)?;
        let key = (RecordFamily::parse(string(family)?)?, string(id)?);
        require(prior.is_none_or(|p| p < key))?;
        prior = Some(key);
        optional(previous, positive)?;
        require(matches!(final_record, Value::Bool(_)))?;
    }
    optional(expected, digest)?;
    if let Some([fingerprint, scope]) = optional(root, fields)? {
        digest(fingerprint)?;
        digest(scope)?;
    }
    require(matches!(
        optional(status, string)?,
        None | Some("failed" | "succeeded" | "cancelled")
    ))
}

#[cfg(test)]
mod tests;
