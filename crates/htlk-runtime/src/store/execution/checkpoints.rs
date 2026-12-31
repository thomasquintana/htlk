//! Bounded point reads and projections for recovery and inspection.
use super::*;
use crate::records::SecurityLabels;
use htlk_executable::record_accounting::RecordAccounting;
const FAMILY: &str = "SELECT record_id,revision,final,payload FROM records WHERE run_id=?1 AND family=?2 ORDER BY record_id";
const FIND: &str =
    "SELECT run_id,revision,final,payload FROM records WHERE family=?1 AND record_id=?2 LIMIT 2";
const INVOCATIONS: &str =
    "SELECT record_id,revision,final,payload FROM records WHERE run_id=?1 AND family='invocation'";

impl SqliteStore {
    /// A bounded presence index lets the reducer prove absence without reading
    /// any guard's payload. On overflow the ordinary point-read path is used.
    pub(crate) async fn guard_keys(
        &self,
        run: &RunId,
        budget: usize,
    ) -> Result<Option<std::collections::BTreeSet<String>>, StoreError> {
        if let Some(p) = self.partition()? {
            return p.guards(run, budget).await;
        }
        let run = run.clone();
        self.connection.read(move |db| {
            let mut stmt=db.prepare("SELECT record_id FROM records WHERE run_id=?1 AND family='guard' ORDER BY record_id")?;
            let mut rows=stmt.query([run.as_str()])?;
            let mut keys=std::collections::BTreeSet::new();
            let mut remaining=budget;
            while let Some(row)=rows.next()? {
                let id:String=row.get(0)?;
                let Some(left)=remaining.checked_sub(id.len().saturating_add(96)) else {return Ok(None)};
                remaining=left;
                keys.insert(id);
            }
            Ok(Some(keys))
        }).await.map_err(StoreError::from_worker)
    }

    /// Load one small group of exact checkpoint IDs, never their artifact bytes.
    /// An oversized group can be retried as independent point lookups.
    pub(crate) async fn invocation_group(
        &self,
        run: &RunId,
        ids: Vec<String>,
    ) -> Result<Option<Vec<StoredRecord>>, StoreError> {
        if !(2..=self
            .config
            .max_page_size
            .min(self.options.checkpoint_group_size))
            .contains(&ids.len())
        {
            return Err(StoreError::Invalid);
        }
        if let Some(p) = self.partition()? {
            let view = p.view(run).await?;
            let ids = ids.into_iter().collect::<std::collections::BTreeSet<_>>();
            return p.bounded(
                ids.into_iter().filter_map(|id| {
                    view.state().record(&RecordKey {
                        family: RecordFamily::Invocation,
                        id,
                    })
                }),
                true,
            );
        }
        let run = run.clone();
        let limits = self.config.limits.clone();
        self.connection
            .read(move |db| {
                let run = run.as_str();
                let params: Vec<&dyn rusqlite::ToSql> =
                    std::iter::once(&run as &dyn rusqlite::ToSql)
                        .chain(ids.iter().map(|id| id as &dyn rusqlite::ToSql))
                        .collect();
                let placeholders = (2..=params.len())
                    .map(|n| format!("?{n}"))
                    .collect::<Vec<_>>()
                    .join(",");
                let mut statement =
                    db.prepare(&format!("{INVOCATIONS} AND record_id IN ({placeholders})"))?;
                let mut rows = statement.query(params.as_slice())?;
                let mut total = 0usize;
                let mut records = Vec::new();
                while let Some(row) = rows.next()? {
                    let Some(record) = invocation(row, &mut total, &limits)? else {
                        return Ok(None);
                    };
                    records.push(record);
                }
                Ok(Some(records))
            })
            .await
            .map_err(StoreError::from_worker)
    }

    pub(crate) async fn record_protection(
        &self,
        run: &RunId,
    ) -> Result<SecurityLabels, StoreError> {
        if let Some(p) = self.partition()? {
            let view = p.view(run).await?;
            let (_, linked) = self.run_client_metadata(run, None, None).await?;
            // A coupled callback publication must not pair old run labels
            // with an owner projection from a different execution prefix.
            // Report the same retryable fence as a concurrent snapshot advance.
            if p.storage.current(run).await? != view.head() {
                return Err(StoreError::Fenced);
            }
            return view.state().records().try_fold(linked, |labels, r| {
                protection(&r.payload, labels, &self.config.limits)
            });
        }
        self.sql_protection(run.clone()).await
    }

    async fn sql_protection(&self, run: RunId) -> Result<SecurityLabels, StoreError> {
        let limits = self.config.limits.clone();
        self.connection
            .call(move |db| -> Result<_, StoreError> {
                let mut labels = SecurityLabels::default();
                let mut statement = db.prepare("SELECT payload FROM records WHERE run_id=?1")?;
                let mut rows = statement.query([run.as_str()])?;
                while let Some(row) = rows.next()? {
                    labels = include_protection(row, labels, &limits)?;
                }
                labels = labels
                    .union(
                        &mcp::run_metadata(db, &run, None, None, &limits)?.1,
                        &limits,
                    )
                    .map_err(StoreError::invalid)?;
                Ok(labels)
            })
            .await
            .map_err(StoreError::from_worker)
    }

    pub(crate) async fn inspection_records(
        &self,
        run: &RunId,
        family: RecordFamily,
        fields: &[&'static str],
    ) -> Result<Vec<StoredRecord>, StoreError> {
        if fields.len() > 32 {
            return Err(StoreError::Invalid);
        }
        if let Some(p) = self.partition()? {
            let view = p.view(run).await?;
            let mut accounting = RecordAccounting::new(&self.config.limits)?;
            return view
                .state()
                .records()
                .filter(|r| r.key.family == family)
                .map(|r| {
                    let payload = projection(&r.payload, &r.key.id, fields, &mut accounting)?;
                    Ok(StoredRecord {
                        key: r.key.clone(),
                        revision: r.revision,
                        final_record: r.final_record,
                        payload,
                    })
                })
                .collect();
        }
        self.sql_projection(run.clone(), family, fields.to_vec())
            .await
    }

    async fn sql_projection(
        &self,
        run: RunId,
        family: RecordFamily,
        fields: Vec<&'static str>,
    ) -> Result<Vec<StoredRecord>, StoreError> {
        let limits = self.config.limits.clone();
        self.connection
            .call(move |db| -> Result<_, StoreError> {
                let mut statement = db.prepare(FAMILY)?;
                let mut rows = statement.query(params![run.as_str(), family.as_str()])?;
                let mut result = Vec::new();
                let mut accounting = RecordAccounting::new(&limits)?;
                while let Some(row) = rows.next()? {
                    result.push(project(row, family, &fields, &limits, &mut accounting)?);
                }
                Ok(result)
            })
            .await
            .map_err(StoreError::from_worker)
    }

    pub(crate) async fn find_record(
        &self,
        family: RecordFamily,
        id: &str,
    ) -> Result<(RunId, StoredRecord), StoreError> {
        self.check_text(id)?;
        let id = id.to_string();
        if let Some(p) = self.partition()? {
            if family != RecordFamily::Wait {
                return Err(StoreError::Invalid);
            }
            let run = p.storage.wait_run(&id).await?;
            let record = self.record(&run, &RecordKey { family, id }).await?;
            return Ok((run, record));
        }
        let limits = self.config.limits.clone();
        self.connection
            .call(move |db| -> Result<_, StoreError> {
                let mut statement = db.prepare(FIND)?;
                let mut rows = statement.query(params![family.as_str(), id])?;
                unique(&mut rows, RecordKey { family, id }, &limits)
            })
            .await
            .map_err(StoreError::from_worker)
    }

    /// Lists one finite page of nonterminal run IDs after an exclusive opaque cursor.
    ///
    /// # Errors
    /// Returns invalid limits, corrupt IDs or database failure.
    pub async fn running_runs(
        &self,
        after: Option<&RunId>,
        page_size: usize,
    ) -> Result<Vec<RunId>, StoreError> {
        if !(1..=self.config.max_page_size).contains(&page_size) {
            return Err(StoreError::Invalid);
        }
        if let Some(p) = self.partition()? {
            return p.running(after, page_size).await;
        }
        let after = after.map(ToString::to_string);
        let limits = self.config.limits.clone();
        let first = "SELECT run_id FROM runs WHERE status='running' ORDER BY run_id LIMIT ?1";
        let next =
            "SELECT run_id FROM runs WHERE status='running' AND run_id>?1 ORDER BY run_id LIMIT ?2";
        self.connection
            .call(move |db| -> Result<Vec<RunId>, StoreError> {
                let mut statement = db.prepare(if after.is_some() {
                    next
                } else {
                    first
                })?;
                let mut rows = match after {
                    Some(after) => statement.query(params![after, page_size as i64])?,
                    None => statement.query([page_size as i64])?,
                };
                run_ids(&mut rows, &limits)
            })
            .await
            .map_err(StoreError::from_worker)
    }

    /// Lists a bounded page of a run's typed record family, with exclusive ID cursor.
    ///
    /// # Errors
    /// Returns invalid limits/cursor, corrupt records or database failure.
    pub async fn records(
        &self,
        run: &RunId,
        family: RecordFamily,
        after: Option<&str>,
        page_size: usize,
    ) -> Result<Vec<StoredRecord>, StoreError> {
        if page_size == 0 || page_size > self.config.max_page_size {
            return Err(StoreError::Invalid);
        }
        if let Some(p) = self.partition()? {
            return p.page(p.view(run).await?.as_ref(), family, after, page_size);
        }
        let (run, after, limits) = (
            run.clone(),
            after.map(str::to_owned),
            self.config.limits.clone(),
        );
        self.connection
            .read(move |db| record_page(db, &run, family, after.as_deref(), page_size, &limits))
            .await
            .map_err(StoreError::from_worker)
    }
}

pub(super) fn record_page(
    db: &rusqlite::Connection,
    run: &RunId,
    family: RecordFamily,
    after: Option<&str>,
    page_size: usize,
    limits: &Limits,
) -> Result<Vec<StoredRecord>, StoreError> {
    let mut statement = db.prepare("SELECT record_id,revision,final,payload FROM records WHERE run_id=?1 AND family=?2 AND (?3 IS NULL OR record_id>?3) ORDER BY record_id LIMIT ?4")?;
    let mut rows = statement.query(params![
        run.as_str(),
        family.as_str(),
        after,
        page_size as i64
    ])?;
    page(&mut rows, family, after, limits)
}

fn page(
    rows: &mut rusqlite::Rows<'_>,
    family: RecordFamily,
    after: Option<&str>,
    limits: &Limits,
) -> Result<Vec<StoredRecord>, StoreError> {
    let mut result: Vec<StoredRecord> = Vec::new();
    let mut bytes = 0usize;
    while let Some(row) = rows.next()? {
        let id = text_id(row)?;
        check_cursor(&result, after, id)?;
        let raw = blob(row)?;
        let Some(total) = page_bytes(bytes, id, raw, limits) else {
            if result.is_empty() {
                return Err(StoreError::Invalid);
            }
            break;
        };
        bytes = total;
        result.push(stored(
            row,
            RecordKey { family, id: id.into() },
            cbor::decode(raw, limits).map_err(StoreError::corrupt)?,
        )?);
    }
    Ok(result)
}

fn page_bytes(bytes: usize, id: &str, raw: &[u8], limits: &Limits) -> Option<usize> {
    bytes
        .checked_add(id.len())?
        .checked_add(raw.len())
        .filter(|n| *n <= limits.max_document_bytes)
}

fn check_cursor(page: &[StoredRecord], after: Option<&str>, id: &str) -> Result<(), StoreError> {
    let previous = page.last().map(|record| record.key.id.as_str()).or(after);
    if previous.is_some_and(|cursor| id <= cursor) {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}

fn text_id<'a>(row: &'a rusqlite::Row<'_>) -> Result<&'a str, StoreError> {
    row.get_ref(0)?.as_str().map_err(StoreError::corrupt)
}

fn blob<'a>(row: &'a rusqlite::Row<'_>) -> Result<&'a [u8], StoreError> {
    row.get_ref(3)?.as_blob().map_err(StoreError::corrupt)
}

fn stored(
    row: &rusqlite::Row<'_>,
    key: RecordKey,
    payload: Value,
) -> Result<StoredRecord, StoreError> {
    Ok(StoredRecord {
        key,
        revision: row.get(1)?,
        final_record: row.get(2)?,
        payload,
    })
}

fn unique(
    rows: &mut rusqlite::Rows<'_>,
    key: RecordKey,
    limits: &Limits,
) -> Result<(RunId, StoredRecord), StoreError> {
    let row = rows.next()?.ok_or(StoreError::Missing)?;
    let run = RunId::new(text_id(row)?.into(), limits).map_err(StoreError::corrupt)?;
    let record = stored(row, key, cbor::decode(blob(row)?, limits)?)?;
    if rows.next()?.is_some() {
        return Err(StoreError::Corrupt);
    }
    Ok((run, record))
}

fn run_ids(rows: &mut rusqlite::Rows<'_>, limits: &Limits) -> Result<Vec<RunId>, StoreError> {
    let mut result = Vec::new();
    let mut bytes = 0usize;
    while let Some(row) = rows.next()? {
        let id = text_id(row)?;
        bytes = bytes.checked_add(id.len() + 1).ok_or(StoreError::Invalid)?;
        if bytes > limits.max_document_bytes {
            return Err(StoreError::Invalid);
        }
        result.push(RunId::new(id.into(), limits).map_err(StoreError::corrupt)?);
    }
    Ok(result)
}

fn invocation(
    row: &rusqlite::Row<'_>,
    total: &mut usize,
    limits: &Limits,
) -> Result<Option<StoredRecord>, StoreError> {
    let id = transitions::text(row, 0, limits)?;
    let raw = blob(row)?;
    *total = total.saturating_add(id.len()).saturating_add(raw.len());
    if *total > limits.max_document_bytes {
        return Ok(None);
    }
    let revision = row.get(1)?;
    if revision < 1 {
        return Err(StoreError::Corrupt);
    }
    Ok(Some(StoredRecord {
        key: RecordKey {
            family: RecordFamily::Invocation,
            id,
        },
        revision,
        final_record: row.get(2)?,
        payload: transitions::decode_stored(raw, limits)?,
    }))
}

fn include_protection(
    row: &rusqlite::Row<'_>,
    labels: SecurityLabels,
    limits: &Limits,
) -> Result<SecurityLabels, StoreError> {
    let value = cbor::decode(
        row.get_ref(0)?.as_blob().map_err(StoreError::corrupt)?,
        limits,
    )
    .map_err(StoreError::corrupt)?;
    protection(&value, labels, limits)
}

fn protection(
    value: &Value,
    mut labels: SecurityLabels,
    limits: &Limits,
) -> Result<SecurityLabels, StoreError> {
    if let Value::Map(fields) = value {
        for name in ["influence_labels", "security_labels"] {
            if let Some(value) = fields.get(name) {
                let protected =
                    SecurityLabels::from_value(value, limits).map_err(StoreError::corrupt)?;
                labels = labels
                    .union(&protected, limits)
                    .map_err(StoreError::invalid)?;
            }
        }
    }
    Ok(labels)
}

fn project(
    row: &rusqlite::Row<'_>,
    family: RecordFamily,
    fields: &[&str],
    limits: &Limits,
    accounting: &mut RecordAccounting<'_>,
) -> Result<StoredRecord, StoreError> {
    let id: String = row.get(0)?;
    let value = cbor::decode(blob(row)?, limits).map_err(StoreError::corrupt)?;
    let payload = projection(&value, &id, fields, accounting)?;
    stored(row, RecordKey { family, id }, payload)
}

fn projection(
    value: &Value,
    id: &str,
    fields: &[&str],
    accounting: &mut RecordAccounting<'_>,
) -> Result<Value, StoreError> {
    let Value::Map(value) = value else {
        return Err(StoreError::Corrupt);
    };
    let payload = Value::Map(cbor::Map::try_from_entries(
        value
            .iter()
            .filter(|(k, _)| {
                fields.contains(k) || matches!(*k, "influence_labels" | "security_labels")
            })
            .map(|(k, v)| (k.to_string(), v.clone())),
    )?);
    accounting
        .text(id, 1)
        .and_then(|()| accounting.value(&payload, 1))
        .map_err(StoreError::invalid)?;
    Ok(payload)
}
