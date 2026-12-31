//! Convert one physical boundary at a time. Replay bytes read back from the
//! destination and compare against the independent SQL projections.
use super::{
    rows::{Inventory, content, optional},
    *,
};
use htlk_runtime::{
    storage::codec::{Batch, Manifest, Segment},
    store::{JournalEntry, JournalEvent, ReplayState},
};
use std::collections::{BTreeMap, BTreeSet};

impl Archive {
    pub(super) async fn run(
        &self,
        frames: &mut Frames,
        header: &Row,
        inventory: &mut Inventory,
        selected: Option<Digest>,
    ) -> Result<(Digest, Vec<Value>)> {
        check(inventory.runs > 0)?;
        inventory.runs -= 1;
        let stream = self.stream(source::id(header)?)?;
        let index = Index::new(&stream, &self.blobs, &self.limits, 64, 32)?;
        let mut chain = Chain::default();
        if let Some(pin) = selected {
            let manifest =
                Manifest::decode(&stream, &self.blobs.get(pin, None).await?, &self.limits)?;
            chain.index = Some(manifest.index);
        }
        let mut frame = frames.next()?;
        while let Some(row) = row_for(&frame, "journal", &stream)? {
            chain.push(row, &stream, &self.limits)?;
            if row.get("boundary_position") != Some(&Value::Null) {
                let position = number(row, "boundary_position")?;
                check(
                    inventory.boundaries > 0
                        && position > chain.position
                        && position <= inventory.position,
                )?;
                inventory.boundaries -= 1;
                chain.position = position;
                let batch = Batch {
                    id: format!("{}:{position}", inventory.namespace),
                    entries: std::mem::take(&mut chain.pending),
                };
                chain
                    .commit(batch, &stream, self, &index, selected.is_some())
                    .await?;
            }
            frame = frames.next()?;
        }
        check(chain.pending.is_empty())?;
        let state = chain.state.ok_or("missing journal")?;
        compare_header(&state, header)?;
        self.dependencies(&state, inventory).await?;
        let next = compare_projections(frames, frame, &stream, &state, chain.pure)?;
        let h = state.header();
        let manifest = Manifest {
            stream: stream.clone(),
            generation: 1,
            previous: None,
            fingerprint: h.fingerprint,
            root: h.root_scope,
            status: h.status,
            timestamp_ms: h.last_time_ms,
            through: h.sequence,
            segment: chain.previous.ok_or("segment")?.1,
            checkpoint: None,
            index: chain.index.ok_or("index")?,
        };
        let encoded = manifest.encode(&self.limits)?;
        let pin = if let Some(pin) = selected {
            check(hash_bytes(&encoded) == pin)?;
            pin
        } else {
            self.blobs.put(encoded).await?
        };
        Ok((pin, next))
    }

    async fn dependencies(&self, state: &ReplayState, inventory: &Inventory) -> Result<()> {
        use htlk_runtime::{
            artifact::ArtifactMetadata,
            store::{RecordFamily, RecordKey},
        };
        if let Some(start) = state.start_receipt() {
            let stream = self.stream("archive-index")?;
            let directory = Index::new(&stream, &self.blobs, &self.limits, 64, 32)?;
            for fp in [start.fingerprint, state.header().fingerprint] {
                let root = inventory.objects.ok_or("missing origins")?;
                check(directory.get(root, IndexKey::Origin(fp)).await?.is_some())?;
            }
        }
        for record in state
            .records()
            .filter(|r| r.key.family == RecordFamily::Artifact)
        {
            let metadata = ArtifactMetadata::from_value(&record.payload, &self.limits)?;
            check(metadata.artifact_id().to_string() == record.key.id)?;
            let tombstone = RecordKey {
                family: RecordFamily::Tombstone,
                id: record.key.id.clone(),
            };
            if state.record(&tombstone).is_none() {
                let raw = self.blobs.get(metadata.storage_reference(), None).await?;
                metadata.verify_value(&raw, &self.limits)?;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Chain {
    pending: Vec<JournalEntry>,
    pending_bytes: usize,
    state: Option<ReplayState>,
    position: i64,
    previous: Option<(i64, Digest, i64)>,
    index: Option<Digest>,
    pure: BTreeSet<String>,
}

impl Chain {
    fn push(&mut self, row: &Row, stream: &Stream, limits: &Limits) -> Result<()> {
        check(self.pending.len() < 8 && string(row, "record_version")? == "0.1")?;
        let raw = bytes(row, "payload")?;
        self.pending_bytes = self.pending_bytes.checked_add(raw.len()).ok_or("batch")?;
        check(self.pending_bytes <= limits.max_document_bytes)?;
        let event = event(string(row, "event_type")?)?;
        let command_id = optional(row, "command_id")?.map(str::to_owned);
        match number(row, "pure_receipt")? {
            0 => {},
            1 if event == JournalEvent::RecordsCommitted => {
                check(self.pure.insert(command_id.clone().ok_or("pure command")?))?;
            },
            _ => return Err("receipt".into()),
        }
        self.pending.push(JournalEntry {
            run_id: stream.run.clone(),
            sequence: number(row, "sequence")?,
            event,
            record_version: "0.1",
            actor: string(row, "actor")?.into(),
            timestamp_ms: number(row, "timestamp_ms")?,
            causation: string(row, "causation")?.into(),
            command_id,
            payload: cbor::decode(raw, limits)?,
        });
        Ok(())
    }

    async fn commit(
        &mut self,
        batch: Batch,
        stream: &Stream,
        archive: &Archive,
        index: &Index<'_>,
        verify: bool,
    ) -> Result<()> {
        let last = batch.entries.last().ok_or("empty batch")?;
        let (through, time) = (last.sequence, last.timestamp_ms);
        let segment = Segment {
            stream: stream.clone(),
            previous: self.previous.map(|p| p.1),
            batches: vec![batch],
        };
        let encoded = segment.encode(&archive.limits)?;
        let key = IndexKey::Journal(through);
        let id = if verify {
            let id = index
                .get(self.index.ok_or("index")?, key)
                .await?
                .ok_or("boundary")?;
            check(id == hash_bytes(&encoded))?;
            id
        } else {
            let id = archive.blobs.put(encoded).await?;
            self.index = Some(index.insert(self.index, key, id).await?);
            id
        };
        let bytes = archive.blobs.get(id, None).await?;
        let stored = Segment::decode(stream, self.previous, &bytes, &archive.limits)?;
        for entry in &stored.batches[0].entries {
            match &mut self.state {
                None => self.state = Some(ReplayState::begin(entry, &archive.limits)?),
                Some(state) => state.apply(entry, &archive.limits)?,
            }
        }
        self.previous = Some((through, id, time));
        self.pending_bytes = 0;
        Ok(())
    }
}

fn row_for<'a>(frame: &'a [Value], name: &str, stream: &Stream) -> Result<Option<&'a Row>> {
    let [Value::Text(kind), Value::Map(row)] = frame else {
        return Ok(None);
    };
    if kind != name {
        return Ok(None);
    }
    check(source::id(row)? == stream.run.as_str())?;
    Ok(Some(row))
}

fn compare_header(state: &ReplayState, row: &Row) -> Result<()> {
    let h = state.header();
    check(h.fingerprint.to_string() == string(row, "fingerprint")?)?;
    check(h.root_scope.to_string() == string(row, "root_scope")?)?;
    check(h.status.as_str() == string(row, "status")?)?;
    check(h.sequence == number(row, "sequence")?)?;
    check(h.owner.as_deref() == optional(row, "owner")?)?;
    check(h.fence == number(row, "fence")?)?;
    check(
        row.get("lease_expires_ms") == Some(&h.expires_at_ms.map_or(Value::Null, Value::Integer)),
    )?;
    check(h.last_time_ms == number(row, "last_time_ms")?)?;
    check(state.eligible_at_ms() == number(row, "eligible_at_ms")?)
}

fn compare_projections(
    frames: &mut Frames,
    mut frame: Vec<Value>,
    stream: &Stream,
    state: &ReplayState,
    pure: BTreeSet<String>,
) -> Result<Vec<Value>> {
    let mut records = state
        .records()
        .map(|record| {
            (
                (record.key.family.as_str().to_owned(), record.key.id.clone()),
                record,
            )
        })
        .collect::<BTreeMap<_, _>>();
    while let Some(row) = row_for(&frame, "records", stream)? {
        let key = (
            string(row, "family")?.to_owned(),
            string(row, "record_id")?.to_owned(),
        );
        let record = records.remove(&key).ok_or("unexpected record")?;
        check(record.revision == number(row, "revision")?)?;
        check(i64::from(record.final_record) == number(row, "final")?)?;
        content(row, "payload", "payload_digest")?;
        check(cbor::encode(&record.payload, &Limits::default())? == bytes(row, "payload")?)?;
        frame = frames.next()?;
    }
    check(records.is_empty())?;
    let mut commands = state
        .commands()
        .map(|(id, digest, n)| (id, (digest, n)))
        .collect::<BTreeMap<_, _>>();
    for id in pure {
        commands.remove(id.as_str()).ok_or("missing pure receipt")?;
    }
    while let Some(row) = row_for(&frame, "commands", stream)? {
        let (digest, n) = commands
            .remove(string(row, "command_id")?)
            .ok_or("unknown receipt")?;
        check(
            n == number(row, "sequence")? && digest.to_string() == string(row, "request_digest")?,
        )?;
        frame = frames.next()?;
    }
    check(commands.is_empty())?;
    Ok(frame)
}

fn event(name: &str) -> Result<JournalEvent> {
    Ok(match name {
        "run_created" => JournalEvent::RunCreated,
        "run_initialized" => JournalEvent::RunInitialized,
        "ownership_acquired" => JournalEvent::OwnershipAcquired,
        "ownership_renewed" => JournalEvent::OwnershipRenewed,
        "ownership_parked" => JournalEvent::OwnershipParked,
        "records_committed" => JournalEvent::RecordsCommitted,
        "terminal_receipt" => JournalEvent::TerminalReceipt,
        "artifact_expired" => JournalEvent::ArtifactExpired,
        _ => return Err("event".into()),
    })
}
