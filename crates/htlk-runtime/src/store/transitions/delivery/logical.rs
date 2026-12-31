//! Expand immutable run boundaries without retrieving journal payloads. The
//! prefix is a seek optimization; individual acknowledgments are authoritative.
use super::*;
use crate::storage::{
    PortableStore,
    authority::{Domain, Head, Key, Offset},
    codec::require,
};
use htlk_executable::digest::hash_bytes;

fn marker(run: &RunId, sequence: i64) -> Offset {
    let mut bytes = sequence.to_be_bytes().to_vec();
    bytes.extend_from_slice(run.as_str().as_bytes());
    Offset::Delivered(hash_bytes(&bytes))
}

pub(super) async fn acknowledge(
    store: &PortableStore,
    notice: &OutboxNotice,
) -> Result<(), StoreError> {
    let authority = store.authority();
    let position = authority.watermark().await?.1;
    let row = store.at_position(&notice.run_id, position).await?;
    let manifest = store.identify(row.key, row.head).await?;
    if !(1..=manifest.through).contains(&notice.sequence) {
        return Err(StoreError::Missing);
    }
    authority
        .cursor(marker(&notice.run_id, notice.sequence), Some(0))
        .await?;
    Ok(())
}

pub(super) async fn pending(
    store: &PortableStore,
    count: usize,
) -> Result<Vec<OutboxNotice>, StoreError> {
    let authority = store.authority();
    let mut cursor = authority.cursor(Offset::Prefix, None).await?;
    let end = authority.watermark().await?.0;
    require((0..=end).contains(&cursor))?;
    let mut page = Page {
        store,
        count,
        rows: Vec::new(),
        bytes: 1,
    };
    while cursor < end {
        if !page.publication(cursor).await? {
            break;
        }
        cursor += 1;
    }
    Ok(page.rows)
}

struct Page<'a> {
    store: &'a PortableStore,
    count: usize,
    rows: Vec<OutboxNotice>,
    bytes: usize,
}

impl Page<'_> {
    async fn publication(&mut self, cursor: i64) -> Result<bool, StoreError> {
        let authority = self.store.authority();
        let commit = authority
            .notification(cursor + 1)
            .await?
            .ok_or(StoreError::Corrupt)?;
        for (key, head) in commit.heads {
            if key.domain == Domain::Run && !self.expand(key, head, commit.receipt.position).await?
            {
                return Ok(false);
            }
        }
        if self.rows.is_empty() {
            self.advance(cursor).await?;
        }
        Ok(true)
    }

    async fn advance(&self, cursor: i64) -> Result<(), StoreError> {
        // A racing reader can already have passed this serial. Its monotone
        // progress never invalidates a previously read marker.
        match self
            .store
            .authority()
            .cursor(Offset::Prefix, Some(cursor))
            .await
        {
            Ok(_) | Err(StoreError::Conflict) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn first(&self, key: Key, head: Head, position: i64) -> Result<i64, StoreError> {
        if head.generation == 1 {
            return Ok(1);
        }
        let row = self.store.historical(key, position - 1).await?;
        require(row.head.generation == head.generation - 1)?;
        let prior = self.store.identify(key, row.head).await?;
        prior.through.checked_add(1).ok_or(StoreError::Corrupt)
    }

    async fn delivered(&self, run: &RunId, sequence: i64) -> Result<bool, StoreError> {
        match self
            .store
            .authority()
            .cursor(marker(run, sequence), None)
            .await?
        {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(StoreError::Corrupt),
        }
    }

    async fn expand(&mut self, key: Key, head: Head, position: i64) -> Result<bool, StoreError> {
        let manifest = self.store.identify(key, head).await?;
        let first = self.first(key, head, position).await?;
        require(first <= manifest.through)?;
        let run = &manifest.stream.run;
        for sequence in first..=manifest.through {
            if self.delivered(run, sequence).await? {
                continue;
            }
            let range = OutboxRange {
                first: sequence,
                span: 1,
                pending: 1,
            };
            if !append_notices(
                &mut self.rows,
                &mut self.bytes,
                run,
                range,
                self.count,
                self.store.limits(),
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
