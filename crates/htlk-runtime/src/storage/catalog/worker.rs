//! The sink commits first. A crash between that transaction and the independent
//! authority acknowledgment is repaired from the destination's own cursor.
use super::{Catalog, Digest, PortableStore, StoreError};
use std::time::Duration;
use tokio::sync::watch;

type Result<T> = std::result::Result<T, StoreError>;

/// Progress measured against a fixed outbox high-water mark.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Progress {
    /// Authority serial observed before this batch.
    pub available: i64,
    /// Contiguous reporting cursor, including successful commits in this batch.
    pub projected: i64,
    /// Last acknowledged serial for this consumer.
    pub acknowledged: i64,
}

impl Progress {
    /// Number of publications not yet reflected in the reporting schema.
    pub fn lag(self) -> i64 {
        self.available - self.projected
    }

    fn next(self) -> Option<i64> {
        let through = self.projected.min(self.acknowledged);
        (through < self.available).then(|| through + 1)
    }
}

/// Independent, host-driven consumer. Run on a separate task with a dedicated
/// destination. Rebuild by binding an empty catalog; prior acknowledgments
/// cannot skip data in a replacement schema.
pub struct CatalogWorker<C> {
    store: PortableStore,
    destination: C,
    consumer: Digest,
}

impl<C: Catalog> CatalogWorker<C> {
    /// The consumer identity must be stable and unique to this destination.
    pub fn new(store: PortableStore, destination: C, consumer: Digest) -> Self {
        Self {
            store,
            destination,
            consumer,
        }
    }

    /// Sample destination, acknowledgment and source cursors independently.
    ///
    /// # Errors
    /// Rejects unavailable stores and progress beyond the committed source.
    pub async fn progress(&mut self) -> Result<Progress> {
        let source = self.store.authority();
        let projected = self.destination.through(source.namespace()).await?;
        let acknowledged = source.offset(self.consumer, None).await?;
        let (available, _) = source.watermark().await?;
        if !(0..=available).contains(&projected) || !(0..=available).contains(&acknowledged) {
            return Err(StoreError::Corrupt);
        }
        Ok(Progress {
            available,
            projected,
            acknowledged,
        })
    }

    /// Advance at most `limit` contiguous serials (1–1024), keeping only one
    /// complete projection in memory. Never acknowledge a failed delivery.
    ///
    /// # Errors
    /// Invalid limit, unavailable source or sink, lost acknowledgment or gap.
    pub async fn step(&mut self, limit: usize) -> Result<Progress> {
        if !(1..=1024).contains(&limit) {
            return Err(StoreError::Invalid);
        }
        let mut progress = self.progress().await?;
        for _ in 0..limit {
            let Some(serial) = progress.next() else {
                break;
            };
            if serial > progress.projected {
                let event = self
                    .store
                    .catalog_event(serial)
                    .await?
                    .ok_or(StoreError::Corrupt)?;
                self.destination.apply(&event).await?;
                progress.projected = serial;
            }
            if serial > progress.acknowledged {
                progress.acknowledged = self
                    .store
                    .authority()
                    .offset(self.consumer, Some(serial - 1))
                    .await?;
            }
        }
        Ok(progress)
    }

    /// Drain bounded batches and wait `idle` when caught up. Stops between
    /// batches when the sender closes or signals true. On failure, reconnect
    /// the affected adapter and restart from its durable cursor.
    ///
    /// # Errors
    /// Rejects zero delay and propagates [`Self::step`] errors to the host.
    pub async fn run(
        &mut self,
        limit: usize,
        idle: Duration,
        mut stop: watch::Receiver<bool>,
    ) -> Result<()> {
        if idle.is_zero() {
            return Err(StoreError::Invalid);
        }
        while !*stop.borrow_and_update() && stop.has_changed().is_ok() {
            let progress = self.step(limit).await?;
            if progress.next().is_none() {
                tokio::select! {
                    _=tokio::time::sleep(idle)=>{},
                    _=stop.changed()=>{},
                }
            } else {
                tokio::task::yield_now().await;
            }
        }
        Ok(())
    }
}
