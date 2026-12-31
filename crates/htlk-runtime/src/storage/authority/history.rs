//! Sparse index of accepted run pointers. No graph records or values. Local
//! authorities reconstruct this index from the same verified control prefix.
use super::{Commit, Domain, ExecutionAuthority, Head, Key, Result, StoreError};
use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
};

/// A run publication at an actual inspection boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Boundary {
    /// Stable publication order, breaking ties within compound commits.
    pub ordinal: i64,
    /// Common inspection pin for all run changes in this transaction.
    pub position: i64,
    /// Opaque run key.
    pub key: Key,
    /// Committed manifest, never a live grant.
    pub head: Head,
}

/// Indexed selection within an inclusive committed upper bound.
#[derive(Clone, Copy, Debug)]
pub enum History {
    /// Last revision of one run at or before the pin.
    Run(Key),
    /// First publications after an exclusive publication ordinal.
    Created(i64),
    /// All run publications after an exclusive publication ordinal.
    Changed(i64),
}

impl ExecutionAuthority {
    /// Read at most 128 committed pointers, independently of outbox offsets.
    ///
    /// # Errors
    /// Rejects invalid cursors, non-run keys, negative or future positions,
    /// damaged control data and unavailable stores.
    pub async fn history(&self, query: History, position: i64) -> Result<Vec<Boundary>> {
        let valid = match query {
            History::Run(key) => key.domain == Domain::Run,
            History::Created(after) | History::Changed(after) => after >= 0,
        };
        if !valid || !(0..=self.watermark().await?.1).contains(&position) {
            return Err(StoreError::Invalid);
        }
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || backend.history(query, position))
            .await
            .map_err(|_| StoreError::Closed)?
    }
}

#[derive(Default)]
pub(super) struct Timeline {
    versions: BTreeMap<(Key, i64), Boundary>,
    changes: BTreeMap<i64, Boundary>,
    creations: BTreeMap<i64, Boundary>,
}

impl Timeline {
    pub(super) fn record(&mut self, commit: &Commit) {
        let position = commit.receipt.position;
        for (&key, &head) in &commit.heads {
            if key.domain != Domain::Run {
                continue;
            }
            let ordinal = self.changes.len() as i64 + 1;
            let row = Boundary {
                ordinal,
                position,
                key,
                head,
            };
            self.versions.insert((key, position), row);
            self.changes.insert(ordinal, row);
            if head.generation == 1 {
                self.creations.insert(ordinal, row);
            }
        }
    }

    pub(super) fn select(&self, query: History, position: i64) -> Vec<Boundary> {
        let (table, after) = match query {
            History::Run(key) => {
                return self
                    .versions
                    .range((key, 0)..=(key, position))
                    .next_back()
                    .map(|(_, row)| *row)
                    .into_iter()
                    .collect();
            },
            History::Created(after) => (&self.creations, after),
            History::Changed(after) => (&self.changes, after),
        };
        table
            .range((Excluded(after), Unbounded))
            .map(|(_, row)| *row)
            .take_while(|row| row.position <= position)
            .take(128)
            .collect()
    }
}
