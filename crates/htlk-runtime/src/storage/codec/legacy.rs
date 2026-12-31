//! Read-only journal comparison against a committed SQL snapshot. This is
//! deliberately insufficient to transfer execution or external work authority.
use super::{Batch, INVALID, Index, IndexKey, Manifest, Result, Segment, Stream, require};
use crate::{
    storage::Blobs,
    store::{InspectionChange, InspectionSnapshot, Store},
};
use htlk_executable::{cbor, digest::Digest};

/// Export the pinned run's logical history with the original physical commit
/// boundaries. Streams bounded change pages into one immutable segment per
/// commit. The returned archive head is for replay, not execution admission.
///
/// # Errors
/// Fails on missing history, invalid attribution or a batch exceeding the
/// configured byte limits. No authority pointers are mutated.
pub async fn export_journal(
    store: &Store,
    pin: &InspectionSnapshot,
    blobs: &Blobs,
) -> Result<Manifest> {
    let header = pin.header();
    let stream = Stream {
        namespace: blobs.namespace.to_string(),
        run: header.run_id.clone(),
    };
    let mut output = Export {
        store,
        pin,
        blobs,
        index: Index::new(&stream, blobs, &store.config().limits, 64, 32)?,
        stream: &stream,
        root: None,
        previous: None,
        sequence: 0,
    };
    output.copy().await?;
    require(output.sequence == header.sequence)?;
    Ok(Manifest {
        stream: stream.clone(),
        generation: 1,
        previous: None,
        fingerprint: header.fingerprint,
        root: header.root_scope,
        status: header.status,
        timestamp_ms: header.last_time_ms,
        through: header.sequence,
        segment: output.previous.ok_or(INVALID)?,
        checkpoint: None,
        index: output.root.ok_or(INVALID)?,
    })
}

struct Export<'a> {
    store: &'a Store,
    pin: &'a InspectionSnapshot,
    blobs: &'a Blobs,
    index: Index<'a>,
    stream: &'a Stream,
    root: Option<Digest>,
    previous: Option<Digest>,
    sequence: i64,
}

impl Export<'_> {
    async fn copy(&mut self) -> Result<()> {
        let mut after = 0;
        while self.sequence < self.pin.header().sequence {
            let changes = self
                .store
                .inspection_changes(
                    after,
                    Some(self.pin.position()),
                    self.store.config().max_page_size.min(64),
                )
                .await?;
            require(!changes.is_empty())?;
            for change in changes {
                require(change.cursor > after)?;
                after = change.cursor;
                if change.key.is_none() && change.run_id == self.stream.run {
                    self.publish(change).await?;
                }
            }
        }
        Ok(())
    }

    async fn publish(&mut self, change: InspectionChange) -> Result<()> {
        require(change.sequence > self.sequence)?;
        let batch = self.batch(&change).await?;
        let segment = Segment {
            stream: self.stream.clone(),
            previous: self.previous,
            batches: vec![batch],
        };
        let bytes = segment.encode(&self.store.config().limits)?;
        let id = self.blobs.put(bytes).await?;
        self.previous = Some(id);
        self.root = Some(
            self.index
                .insert(self.root, IndexKey::Journal(change.sequence), id)
                .await?,
        );
        Ok(())
    }

    async fn batch(&mut self, change: &InspectionChange) -> Result<Batch> {
        let mut entries = Vec::new();
        let limits = &self.store.config().limits;
        let mut remaining = limits.max_document_bytes;
        while self.sequence < change.sequence {
            let mut page = self
                .store
                .inspection_journal(self.pin, self.sequence, 1)
                .await?;
            let entry = page.pop().ok_or(INVALID)?;
            require(entry.sequence == self.sequence + 1)?;
            let size = cbor::encode(&entry.payload, limits)?.len()
                + entry.actor.len()
                + entry.causation.len()
                + entry.command_id.as_ref().map_or(0, String::len)
                + entry.run_id.as_str().len();
            remaining = remaining.checked_sub(size).ok_or(INVALID)?;
            self.sequence = entry.sequence;
            entries.push(entry);
        }
        Ok(Batch {
            id: format!(
                "{}:{}",
                change.position.namespace(),
                change.position.number()
            ),
            entries,
        })
    }
}
