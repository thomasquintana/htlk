//! The committed control log is also the outbox. Acknowledging delivery never
//! generates another event and never advances an inspection position.
use super::{Digest, ExecutionAuthority, Head, Key, Mutex, Receipt, Result, StoreError, View};
use std::collections::BTreeMap;

/// Atomic control changes, delivered together in deterministic key order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notification {
    /// Includes the physical publication serial and inspection position.
    pub receipt: Receipt,
    /// Immutable references. Run manifests identify terminal logical sequences.
    pub heads: BTreeMap<Key, Head>,
}

// Disjoint from application-chosen digests. Each logical acknowledgment is
// a one-step cursor; Prefix skips only fully delivered physical publications.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Offset {
    Consumer(Digest),
    Prefix,
    Delivered(Digest),
}

impl std::fmt::Display for Offset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Consumer(id) => write!(f, "{id}"),
            Self::Prefix => f.write_str("delivered-prefix"),
            Self::Delivered(id) => write!(f, "delivered-{id}"),
        }
    }
}

pub(super) trait Feed {
    fn watermark(&self) -> Result<(i64, i64, i64)>;

    fn event(&self, serial: i64) -> Result<Option<Notification>>;

    fn offset(&self, consumer: Offset, advance: Option<i64>) -> Result<i64>;
}

impl ExecutionAuthority {
    /// Pin the latest committed (serial, inspection position) pair.
    ///
    /// # Errors
    /// Returns storage errors if the partition is unavailable.
    pub async fn watermark(&self) -> Result<(i64, i64)> {
        let (serial, position, _) = self.coordinates().await?;
        Ok((serial, position))
    }

    pub(crate) async fn coordinates(&self) -> Result<(i64, i64, i64)> {
        let backend = self.backend.clone();
        let (serial, position, time) = tokio::task::spawn_blocking(move || backend.watermark())
            .await
            .map_err(|_| StoreError::Closed)??;
        if !(0..=serial).contains(&position) || time < 0 {
            return Err(StoreError::Corrupt);
        }
        Ok((serial, position, time))
    }

    /// Read one complete committed change by serial, starting at one. Never
    /// follows a reference into the object provider.
    ///
    /// # Errors
    /// Invalid serial, missing committed evidence or storage errors.
    pub async fn notification(&self, serial: i64) -> Result<Option<Notification>> {
        if serial <= 0 {
            return Err(StoreError::Invalid);
        }
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || backend.event(serial))
            .await
            .map_err(|_| StoreError::Closed)?
    }

    /// Return a consumer's independent durable serial. Supply the originally
    /// observed serial to acknowledge exactly its successor, idempotently.
    ///
    /// # Errors
    /// Rejects gaps, regressions, uncommitted serials and unavailable storage.
    pub async fn offset(&self, consumer: Digest, advance_from: Option<i64>) -> Result<i64> {
        self.cursor(Offset::Consumer(consumer), advance_from).await
    }

    pub(crate) async fn cursor(&self, consumer: Offset, advance_from: Option<i64>) -> Result<i64> {
        if advance_from.is_some_and(|n| !(0..i64::MAX).contains(&n)) {
            return Err(StoreError::Invalid);
        }
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || backend.offset(consumer, advance_from))
            .await
            .map_err(|_| StoreError::CommitUnknown)?
    }
}

pub(super) fn advance(current: i64, expected: Option<i64>, through: i64) -> Result<i64> {
    if current < 0 || current > through {
        return Err(StoreError::Corrupt);
    }
    match expected {
        None => Ok(current),
        Some(n) if n == current && n < through => Ok(n + 1),
        Some(n) if current == n + 1 => Ok(current),
        _ => Err(StoreError::Conflict),
    }
}

impl Feed for Mutex<View> {
    fn watermark(&self) -> Result<(i64, i64, i64)> {
        let clock = self.lock().map_err(|_| StoreError::Closed)?.clock;
        Ok((clock.serial, clock.position, clock.time_ms))
    }

    fn event(&self, serial: i64) -> Result<Option<Notification>> {
        let index = usize::try_from(serial - 1).map_err(|_| StoreError::Invalid)?;
        Ok(self
            .lock()
            .map_err(|_| StoreError::Closed)?
            .memory_log
            .get(index)
            .cloned())
    }

    fn offset(&self, consumer: Offset, expected: Option<i64>) -> Result<i64> {
        let mut state = self.lock().map_err(|_| StoreError::Closed)?;
        let current = state.offsets.get(&consumer).copied().unwrap_or(0);
        let next = advance(current, expected, state.clock.serial)?;
        if current != next {
            state.offsets.insert(consumer, next);
        }
        Ok(next)
    }
}
