//! Evaluate expiry against immutable record pages. The acceptance transaction
//! compares the inspection position too, including runs created during a scan.
use super::*;
use crate::{
    identity::ArtifactId,
    store::{JournalEvent, RecordFamily, RecordKey},
};
use htlk_executable::cbor;

impl Prepared {
    pub(super) fn check_expiry(&mut self, barrier: Barrier) -> Result<()> {
        let expired = hash_bytes(b"htlk.expired/0.1");
        for (key, change) in &mut self.proposal.changes {
            if key.domain == Domain::Reference && change.object == expired {
                let Barrier::Expire(position) = barrier else {
                    return Err(StoreError::Invalid);
                };
                change.ownership = Ownership::Expire(position);
            }
        }
        Ok(())
    }
}

impl PortableStore {
    pub(crate) async fn producer(&self, id: ArtifactId) -> Result<RunId> {
        self.origin_run("producer", &id.to_string()).await
    }

    pub(crate) async fn artifact_metadata_object(&self, id: ArtifactId) -> Result<Digest> {
        match self.artifact_reference(id).await {
            Err(StoreError::Expired) => {
                let stream = self.stream(self.producer(id).await?);
                let m = self.load(&stream, self.current(&stream.run).await?).await?;
                let index = Index::new(&stream, &self.blobs, &self.limits, 64, 32)?;
                index
                    .get(m.index, IndexKey::Artifact(&id.to_string()))
                    .await?
                    .ok_or(StoreError::Corrupt)
            },
            result => result,
        }
    }

    pub(crate) async fn expiry_position(
        &self,
        producer: &Manifest,
        id: ArtifactId,
        now: i64,
        audit: i64,
    ) -> Result<Option<i64>> {
        let (_, position) = self.authority.watermark().await?;
        if self.held(producer, now, audit).await? {
            return Ok(None);
        }
        Ok((!self.consumers_hold(producer, id, now, audit).await?).then_some(position))
    }

    async fn consumers_hold(
        &self,
        producer: &Manifest,
        id: ArtifactId,
        now: i64,
        audit: i64,
    ) -> Result<bool> {
        let mut after = None;
        loop {
            let page = self.authority.page(Domain::Run, after).await?;
            if page.is_empty() {
                return Ok(false);
            }
            for (key, head) in page {
                after = Some(key.id);
                let m = self.identify(key, head).await?;
                if m.stream != producer.stream && self.consumer_held(&m, id, now, audit).await? {
                    return Ok(true);
                }
            }
        }
    }

    async fn consumer_held(
        &self,
        m: &Manifest,
        id: ArtifactId,
        now: i64,
        audit: i64,
    ) -> Result<bool> {
        Ok(self.consumes(m, &id.to_string()).await? && self.held(m, now, audit).await?)
    }

    async fn consumes(&self, m: &Manifest, id: &str) -> Result<bool> {
        let index = Index::new(&m.stream, &self.blobs, &self.limits, 64, 32)?;
        let mut first = Digest::from_bytes([0; 32]).to_string();
        let end = Digest::from_bytes([255; 32]).to_string();
        loop {
            let page = index.evidence(m.index, "current", &first, &end, 65).await?;
            for (key, target) in page.iter().take(64) {
                let data = self.blobs.get(*target, None).await?;
                let record = self.decode_record(
                    key.parse().map_err(StoreError::corrupt)?,
                    cbor::decode(&data, &self.limits)?,
                )?;
                if references(&record.payload, id) {
                    return Ok(true);
                }
            }
            let Some((next, _)) = page.get(64) else {
                return Ok(false);
            };
            require(next > &first)?;
            first.clone_from(next);
        }
    }

    async fn held(&self, m: &Manifest, now: i64, audit: i64) -> Result<bool> {
        if !m.status.is_terminal() {
            return Ok(true);
        }
        let index = Index::new(&m.stream, &self.blobs, &self.limits, 64, 32)?;
        let terminal = self.terminal_time(m, &index).await?;
        let interval = self.audit_interval(m, &index, audit).await?;
        Ok(now < terminal.saturating_add(interval))
    }

    async fn terminal_time(&self, m: &Manifest, index: &Index<'_>) -> Result<i64> {
        let target = index
            .get(m.index, IndexKey::Evidence("audit", "terminal"))
            .await?
            .ok_or(StoreError::Corrupt)?;
        let data = self.blobs.get(target, None).await?;
        let segment = Segment::parse(&m.stream, &data, &self.limits)?;
        let last = segment
            .batches
            .last()
            .and_then(|b| b.entries.last())
            .ok_or(StoreError::Corrupt)?;
        require(matches!(
            last.event,
            JournalEvent::RecordsCommitted | JournalEvent::RunInitialized
        ))?;
        require(index.get(m.index, IndexKey::Journal(last.sequence)).await? == Some(target))?;
        self.accepted_time(m, &segment.batches[0].id, target).await
    }

    // A delayed upload must not shorten the audit window. Use the authority's
    // acceptance time, never the worker's proposed journal timestamp.
    async fn accepted_time(&self, m: &Manifest, batch: &str, segment: Digest) -> Result<i64> {
        let key = self.run_key(&m.stream)?;
        let id = request(key, batch, segment, &self.limits)?.id;
        let receipt = self
            .authority
            .receipt(id)
            .await?
            .ok_or(StoreError::Corrupt)?;
        let row = self.historical(key, receipt.position).await?;
        require((row.position, row.head.object) == (receipt.position, receipt.request.digest))?;
        let terminal = self.identify(key, row.head).await?;
        require((terminal.segment, terminal.status) == (segment, m.status))?;
        Ok(receipt.time_ms)
    }

    async fn audit_interval(&self, m: &Manifest, index: &Index<'_>, audit: i64) -> Result<i64> {
        let usage = RecordKey {
            family: RecordFamily::Usage,
            id: "run".into(),
        };
        let mut interval = audit;
        if index
            .get(m.index, IndexKey::Record(&usage, 1))
            .await?
            .is_some()
        {
            let record = self.selected_record(m, &usage).await?;
            let Value::Map(fields) = record.payload else {
                return Err(StoreError::Corrupt);
            };
            if let Some(value) = fields.get("audit_retention_ms") {
                interval = interval.max(crate::storage::codec::positive(value)?);
            }
        }
        Ok(interval)
    }
}

fn references(value: &Value, id: &str) -> bool {
    match value {
        Value::Text(s) => s == id,
        Value::Map(m) => m.iter().any(|(_, v)| references(v, id)),
        Value::Array(items) => items.iter().any(|v| references(v, id)),
        _ => false,
    }
}
