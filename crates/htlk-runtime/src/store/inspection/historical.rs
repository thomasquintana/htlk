//! Portable inspection selects committed manifests, never resident execution
//! state. An offset splits into a publication ordinal and an intra-batch slot.
use super::*;
use crate::storage::{
    PortableStore,
    authority::{Boundary, History},
    codec::{Index, Manifest, require},
};

impl Store {
    pub(super) async fn pinned_manifest(
        &self,
        store: &PortableStore,
        snapshot: &InspectionSnapshot,
    ) -> Result<Manifest, StoreError> {
        let pin = self.pin(Some(snapshot.position())).await?;
        let header = snapshot.header();
        let row = store.at_position(&header.run_id, pin.number()).await?;
        let m = store.identify(row.key, row.head).await?;
        require(m.through == header.sequence && m.fingerprint == header.fingerprint)?;
        Ok(m)
    }

    pub(super) async fn pin(
        &self,
        at: Option<&StorePosition>,
    ) -> Result<StorePosition, StoreError> {
        let latest = self.inspection_position().await?;
        match at {
            None => Ok(latest),
            Some(pin)
                if pin.namespace == latest.namespace
                    && (0..=latest.position).contains(&pin.position) =>
            {
                Ok(pin.clone())
            },
            _ => Err(StoreError::Invalid),
        }
    }
}

pub(super) async fn records(
    store: &PortableStore,
    m: &Manifest,
    family: RecordFamily,
    after: i64,
    count: usize,
) -> Result<Vec<HistoricalRecord>, StoreError> {
    let mut budget = PageBudget::new(store.limits());
    let mut result = vec![];
    for (cursor, id) in store.ordinals(m, family, after, count).await? {
        let record = store.version(m, id).await.map_err(|e| {
            if e == StoreError::Missing {
                StoreError::Corrupt
            } else {
                e
            }
        })?;
        require(record.key.family == family)?;
        if !budget.add(&Value::Array(vec![
            Value::Integer(cursor),
            record_value(&record),
        ]))? {
            break;
        }
        result.push(HistoricalRecord { cursor, record });
    }
    Ok(result)
}

pub(super) async fn journal(
    store: &PortableStore,
    m: &Manifest,
    mut after: i64,
    count: usize,
) -> Result<Vec<JournalEntry>, StoreError> {
    let index = Index::new(&m.stream, store.blobs(), store.limits(), 64, 32)?;
    let mut result = vec![];
    let mut budget = PageBudget::new(store.limits());
    while after < m.through {
        let start = after + 1;
        let segment = index.journal_segment(m.index, start).await?;
        for entry in segment
            .batches
            .into_iter()
            .flat_map(|b| b.entries)
            .filter(|e| e.sequence >= start)
        {
            check_sequence(after, entry.sequence, m.through)?;
            if !budget.add(&entry_value(&entry))? {
                return Ok(result);
            }
            after = entry.sequence;
            result.push(entry);
            if result.len() == count {
                return Ok(result);
            }
        }
        require(after >= start)?;
    }
    Ok(result)
}

fn check_sequence(after: i64, sequence: i64, through: i64) -> Result<(), StoreError> {
    require(after.checked_add(1) == Some(sequence) && sequence <= through)
}

fn entry_value(e: &JournalEntry) -> Value {
    use Value::{Array, Integer, Null, Text};
    Array(vec![
        Text(e.run_id.to_string()),
        Integer(e.sequence),
        Text(crate::storage::codec::kind(e.event).into()),
        Text(e.record_version.into()),
        Integer(e.timestamp_ms),
        Text(e.actor.clone()),
        Text(e.causation.clone()),
        e.command_id.clone().map_or(Null, Text),
        e.payload.clone(),
    ])
}

pub(super) async fn runs(
    store: &PortableStore,
    position: StorePosition,
    filter: InspectionRunFilter,
    after: i64,
    count: usize,
) -> Result<InspectionRunPage, StoreError> {
    let candidates = store
        .authority()
        .history(History::Created(after), position.number())
        .await?;
    let mut runs = vec![];
    let mut budget = PageBudget::new(store.limits());
    let mut next = None;
    let ceiling = count.min(128);
    for (i, creation) in candidates.into_iter().take(ceiling).enumerate() {
        let row = store.historical(creation.key, position.number()).await?;
        let (header, _) = store.inspect_boundary(row).await?;
        if filter.matches(&header) {
            if !budget.add(&header_value(&header))? {
                return Ok(InspectionRunPage { position, runs, next });
            }
            runs.push(header);
        }
        next = Some(creation.ordinal);
        if i + 1 == ceiling {
            return Ok(InspectionRunPage { position, runs, next });
        }
    }
    Ok(InspectionRunPage {
        position,
        runs,
        next: None,
    })
}

const STRIDE: i64 = 1 << 24;

pub(super) async fn changes(
    store: &PortableStore,
    pin: StorePosition,
    after: i64,
    count: usize,
) -> Result<Vec<InspectionChange>, StoreError> {
    let mut out = Feed {
        result: vec![],
        budget: PageBudget::new(store.limits()),
        after,
        count,
        namespace: pin.namespace,
    };
    let mut start = after / STRIDE;
    loop {
        let page = store
            .authority()
            .history(History::Changed(start), pin.position)
            .await?;
        let size = page.len();
        for row in page {
            require(row.ordinal > start)?;
            let (header, keys) = store.inspect_boundary(row).await?;
            if out.full(row, header, keys)? {
                return Ok(out.result);
            }
            start = row.ordinal;
        }
        match size {
            128 => continue,
            _ => return Ok(out.result),
        }
    }
}

struct Feed<'a> {
    result: Vec<InspectionChange>,
    budget: PageBudget<'a>,
    after: i64,
    count: usize,
    namespace: String,
}

impl Feed<'_> {
    fn full(
        &mut self,
        row: Boundary,
        header: RunHeader,
        keys: Vec<RecordKey>,
    ) -> Result<bool, StoreError> {
        let base = base(row)?;
        let skip = usize::try_from((self.after - base).max(0)).map_err(StoreError::invalid)?;
        let items = std::iter::once(None).chain(keys.into_iter().map(Some));
        for (i, key) in items.enumerate().skip(skip) {
            let cursor = base + i as i64 + 1;
            let change = InspectionChange {
                cursor,
                position: StorePosition {
                    namespace: self.namespace.clone(),
                    position: row.position,
                },
                run_id: header.run_id.clone(),
                key,
                sequence: header.sequence,
            };
            if !self.budget.add(&change.value())? {
                return Ok(true);
            }
            self.result.push(change);
            if self.result.len() == self.count {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn base(row: Boundary) -> Result<i64, StoreError> {
    row.ordinal
        .checked_mul(STRIDE)
        .and_then(|end| end.checked_sub(STRIDE))
        .ok_or(StoreError::Invalid)
}

impl InspectionChange {
    pub(super) fn value(&self) -> Value {
        Value::Array(vec![
            Value::Integer(self.cursor),
            Value::Integer(self.position.number()),
            Value::Text(self.run_id.to_string()),
            self.key.as_ref().map_or(Value::Null, |k| {
                Value::Array(vec![
                    Value::Text(k.family.as_str().into()),
                    Value::Text(k.id.clone()),
                ])
            }),
            Value::Integer(self.sequence),
        ])
    }
}
