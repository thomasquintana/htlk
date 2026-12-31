//! Additional offline measurements after the workload counter snapshot.
use super::{Partition, PortableStore, Result};
use crate::{Limits, RecordFamily, Submission, micros};
use htlk::runtime::{
    artifact::ArtifactMetadata,
    identity::ArtifactId,
    storage::{
        RunView,
        cache::ArtifactAccess,
        catalog::{Catalog, CatalogWorker, Projection},
        codec::{Checkpoint, Manifest},
    },
    store::StoreError,
};
use htlk_executable::digest::hash_bytes;
use std::time::Instant;

impl Partition {
    fn get_count(&self) -> u64 {
        self.meter
            .counters
            .get
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    async fn probe(&self, storage: &PortableStore, submission: &Submission) -> Result<()> {
        let begin = Instant::now();
        let view = storage.open(submission.run.clone(), 65536).await?;
        sample("checked_reopen", begin);
        let begin = Instant::now();
        let root = view.export_checkpoint().await?;
        sample("checkpoint_reexport", begin);
        if view.manifest().checkpoint != Some(root) {
            return Err("terminal checkpoint differs from deterministic export".into());
        }
        let limits = Limits::default();
        let codec = Checkpoint::new(
            &view.manifest().stream,
            storage.blobs(),
            &limits,
            4096,
            65536,
        )?;
        let begin = Instant::now();
        let snapshot = codec.restore(root).await?;
        sample("checkpoint_decode", begin);
        if snapshot.segment != view.manifest().segment
            || snapshot.state.header() != view.state().header()
            || snapshot.state.start_receipt() != view.state().start_receipt()
            || !snapshot.state.records().eq(view.state().records())
        {
            return Err("checkpoint diverged".into());
        }
        self.inspect(storage, &view, &limits).await
    }

    async fn inspect(
        &self,
        storage: &PortableStore,
        view: &RunView,
        limits: &Limits,
    ) -> Result<()> {
        let record = view
            .state()
            .records()
            .find(|r| r.key.family == RecordFamily::Artifact)
            .ok_or("missing artifact")?;
        let meta = ArtifactMetadata::from_value(&record.payload, limits)?;
        let id = meta.artifact_id();
        let mut prior = None;
        let warm = storage.resolver(None, 1, 16 << 20)?;
        let disabled = storage.resolver(None, 1, 0)?;
        for (label, cache) in [
            ("artifact_cold", &warm),
            ("artifact_warm", &warm),
            ("artifact_uncached", &disabled),
        ] {
            let before = self.get_count();
            let start = Instant::now();
            let value = cache
                .value(view.manifest(), id, limits.max_document_bytes, &Fixture)
                .await?;
            println!(
                "sample,{label},{},{}",
                micros(start.elapsed()),
                self.get_count() - before
            );
            if prior.as_ref().is_some_and(|v| v != &value) {
                return Err("cached artifact differs".into());
            }
            prior = Some(value);
        }
        Ok(())
    }

    pub async fn sample(&self, submissions: &[Submission], count: usize) -> Result<()> {
        let initial = self.authority.watermark().await?;
        let storage = self.storage(self.authority.clone())?;
        for run in submissions.iter().take(count) {
            self.probe(&storage, run).await?;
        }
        let mut worker = CatalogWorker::new(storage, Cursor(0), hash_bytes(b"benchmark"));
        let lag = worker.progress().await?.lag();
        println!("metadata,catalog_initial_lag,{lag}");
        let start = Instant::now();
        loop {
            let batch = Instant::now();
            let progress = worker.step(32).await?;
            sample("catalog_batch", batch);
            if progress.lag() == 0 {
                if progress.acknowledged != initial.0 {
                    return Err("incomplete delivery".into());
                }
                break;
            }
        }
        sample("catalog_drain", start);
        if initial != self.authority.watermark().await? {
            return Err("diagnostic changed history".into());
        }
        Ok(())
    }
}

fn sample(label: &str, start: Instant) {
    println!("sample,{label},{},1", micros(start.elapsed()));
}

struct Fixture;

impl ArtifactAccess for Fixture {
    fn discover(&self, _: &Manifest, _: ArtifactId) -> std::result::Result<(), StoreError> {
        Ok(())
    }

    fn metadata(&self, _: &Manifest, _: &ArtifactMetadata) -> std::result::Result<(), StoreError> {
        Ok(())
    }

    fn content(&self, _: &Manifest, _: &ArtifactMetadata) -> std::result::Result<(), StoreError> {
        Ok(())
    }
}

// Isolate summary retrieval and durable offset cost from sink-specific SQL.
struct Cursor(i64);

impl Catalog for Cursor {
    async fn through(&mut self, _: &str) -> std::result::Result<i64, StoreError> {
        Ok(self.0)
    }

    async fn apply(&mut self, p: &Projection) -> std::result::Result<(), StoreError> {
        if p.serial != self.0 + 1 {
            return Err(StoreError::Conflict);
        }
        self.0 = p.serial;
        Ok(())
    }
}
