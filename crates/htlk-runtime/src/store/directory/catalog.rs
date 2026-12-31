//! A missing or stale route cannot authorize a start or create a replacement.
use super::*;
use crate::store::OptionalExtension;

const CATALOG: i64 = 0x48544c43;

pub(super) fn initialize(
    db: &mut db::Connection,
    busy: std::time::Duration,
) -> Result<(), StoreError> {
    db.busy_timeout(busy)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let app: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if (app, version) == (0, 0) {
        create(&tx)?;
    } else if (app, version) != (CATALOG, 1) {
        return Err(StoreError::Schema);
    }
    tx.commit()?;
    schema::wal(db)
}

fn create(tx: &db::Transaction<'_>) -> Result<(), StoreError> {
    let count: i64 = tx.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
    if count != 0 {
        return Err(StoreError::Schema);
    }
    tx.execute_batch(
        "CREATE TABLE routes(run_id TEXT PRIMARY KEY, address TEXT NOT NULL UNIQUE) STRICT;",
    )?;
    tx.pragma_update(None, "application_id", CATALOG)?;
    tx.pragma_update(None, "user_version", 1_i64)?;
    Ok(())
}

impl ExecutionDirectory {
    /// Index a confirmed admission. Failure here does not undo admission.
    /// Retry indexing or rebuild; never reissue work with a different key.
    ///
    /// # Errors
    /// Returns missing or conflicting run, wrong store type or database failure.
    pub async fn index(&self, store: &Store, run: &RunId) -> Result<(), StoreError> {
        let key = store.execution_key.ok_or(StoreError::Invalid)?;
        store.run_header(run).await?;
        let run = run.clone();
        self.catalog
            .call(move |db| {
                db.execute(
                    "INSERT INTO routes VALUES(?1,?2) ON CONFLICT(run_id) DO NOTHING",
                    params![run.as_str(), key.to_string()],
                )?;
                if lookup(db, &run)? != key {
                    return Err(StoreError::Conflict);
                }
                Ok(())
            })
            .await
            .map_err(StoreError::from_worker)
    }

    /// Open an indexed execution without creating or initializing missing state.
    /// Verify the exact run against the authoritative file before returning it.
    ///
    /// # Errors
    /// Fails closed on a missing route, file or run, or exhausted capacity.
    pub async fn reopen(&self, run: &RunId) -> Result<Store, StoreError> {
        let id = run.clone();
        let key = self
            .catalog
            .read(move |db| lookup(db, &id))
            .await
            .map_err(StoreError::from_worker)?;
        let store = self.file(key, false).await?;
        store.run_header(run).await?;
        Ok(store)
    }

    /// A bounded, non-snapshot page of candidates in run ID order. Use the last
    /// ID as the exclusive cursor. Scheduling still requires the file's lease.
    ///
    /// # Errors
    /// Returns an invalid page size, malformed identity or database failure.
    pub async fn runs(
        &self,
        after: Option<&RunId>,
        limit: usize,
    ) -> Result<Vec<RunId>, StoreError> {
        if limit == 0 || limit > self.config.max_page_size {
            return Err(StoreError::Invalid);
        }
        let after = after.map_or_else(String::new, ToString::to_string);
        let limits = self.config.limits.clone();
        self.catalog
            .read(move |db| {
                let mut stmt = db.prepare(
                    "SELECT run_id FROM routes WHERE run_id>?1 ORDER BY run_id LIMIT ?2",
                )?;
                stmt.query_map(params![after, limit as i64], |r| r.get::<_, String>(0))?
                    .map(|row| RunId::new(row?, &limits).map_err(StoreError::corrupt))
                    .collect()
            })
            .await
            .map_err(StoreError::from_worker)
    }

    /// Offline recovery with admission stopped. Replace routes atomically,
    /// scanning one file at a time. Empty homes have no committed execution.
    ///
    /// # Errors
    /// A malformed home, conflicting identity or I/O failure rolls back the rebuild.
    pub async fn rebuild(&self) -> Result<usize, StoreError> {
        let root = self.root.clone();
        let config = self.config.clone();
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| StoreError::Budget)?;
        self.catalog
            .call(move |catalog| {
                let _permit = permit;
                let tx = catalog.transaction_with_behavior(TransactionBehavior::Immediate)?;
                tx.execute("DELETE FROM routes", [])?;
                let count = scan(&tx, root, &config)?;
                tx.commit()?;
                Ok(count)
            })
            .await
            .map_err(StoreError::from_worker)
    }
}

fn scan(
    tx: &db::Transaction<'_>,
    root: PathBuf,
    config: &StoreConfig,
) -> Result<usize, StoreError> {
    let mut count = 0;
    for entry in std::fs::read_dir(root).map_err(|_| StoreError::Database)? {
        let entry = entry.map_err(|_| StoreError::Database)?;
        let name = entry.file_name();
        let Some(hex) = name
            .to_str()
            .and_then(|s| s.strip_prefix("run-")?.strip_suffix(".sqlite"))
        else {
            continue;
        };
        let key = format!("sha256:{hex}")
            .parse()
            .map_err(StoreError::corrupt)?;
        if name != std::ffi::OsStr::new(&filename(key)) {
            return Err(StoreError::Corrupt);
        }
        if let Some(id) = inspect(entry.path(), key, config)? {
            tx.execute(
                "INSERT INTO routes VALUES(?1,?2)",
                params![id.as_str(), key.to_string()],
            )?;
            count += 1;
        }
    }
    Ok(count)
}

fn inspect(path: PathBuf, key: Digest, config: &StoreConfig) -> Result<Option<RunId>, StoreError> {
    let mut db = db::Connection::local_file(&path, false, None)?;
    super::initialize(&mut db, config, key, false)?;
    let run: Option<String> = db
        .query_row("SELECT run_id FROM runs", [], |r| r.get(0))
        .optional()?;
    let Some(run) = run else {
        return Ok(None);
    };
    let id = RunId::new(run, &config.limits).map_err(StoreError::corrupt)?;
    super::super::load_header(&db, &id)?;
    Ok(Some(id))
}

fn lookup(db: &db::Connection, run: &RunId) -> Result<Digest, StoreError> {
    let address: String = db.query_row(
        "SELECT address FROM routes WHERE run_id=?1",
        [run.as_str()],
        |r| r.get(0),
    )?;
    address.parse().map_err(StoreError::corrupt)
}
