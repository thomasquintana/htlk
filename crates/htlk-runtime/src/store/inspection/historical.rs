//! Portable inspection selects committed manifests, never resident execution
//! state. An offset splits into a publication ordinal and an intra-batch slot.
use super::*;
use crate::storage::{
    PortableStore,
    authority::{Boundary, History},
};

impl Store {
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
        let exhausted = page.len() < 128;
        for row in page {
            let (header, keys) = store.inspect_boundary(row).await?;
            if out.full(row, header, keys)? {
                return Ok(out.result);
            }
            start = row.ordinal;
        }
        if exhausted {
            return Ok(out.result);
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
