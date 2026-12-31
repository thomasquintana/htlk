//! Single-execution SQLite files, addressed by the scope of the start receipt.
//! The catalog never participates in an execution transaction.
use super::{
    Connection, Digest, RunId, Store, StoreConfig, StoreError, StoreOptions, TransactionBehavior,
    db, params, runs, schema, validate_config,
};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::Semaphore;
mod catalog;

const APPLICATION: i64 = 0x48544c45;

/// Experimental directory of independent, single-run SQLite stores.
///
/// Use a private local directory, one stable root per idempotency domain. Never
/// move, replace or delete individual files. All evidence and lease decisions
/// belong to the execution database; the catalog is a disposable lookup index.
/// Cross-file artifact references and atomic multi-run changes are unsupported.
#[derive(Clone)]
pub struct ExecutionDirectory {
    root: PathBuf,
    catalog: Connection,
    config: StoreConfig,
    slots: Arc<Semaphore>,
}

impl ExecutionDirectory {
    /// Open an existing private directory. Create a missing catalog; call
    /// [`Self::rebuild`] before relying on discovery after a restart.
    /// Clones share `max_open` execution connections plus one catalog worker.
    ///
    /// # Errors
    /// Rejects invalid limits, inaccessible paths and incompatible catalogs.
    pub async fn open(
        root: impl Into<PathBuf>,
        config: StoreConfig,
        max_open: usize,
    ) -> Result<Self, StoreError> {
        let options = StoreOptions::default();
        validate_config(&config, &options)?;
        if !(1..=256).contains(&max_open) {
            return Err(StoreError::Invalid);
        }
        let root = root.into();
        // Resolve the host's directory once (including macOS /var -> /private/var).
        // SQLite still refuses links at the catalog and execution filenames.
        let root = tokio::task::spawn_blocking(move || root.canonicalize())
            .await
            .map_err(|_| StoreError::Closed)?
            .map_err(|_| StoreError::Database)?;
        let path = root.join("catalog.sqlite");
        let catalog = Connection::start(options.queue_capacity, move || {
            db::Connection::local_file(&path, true, None)
        })
        .await?;
        let busy = config.busy_timeout;
        catalog
            .call(move |db| catalog::initialize(db, busy))
            .await
            .map_err(StoreError::from_worker)?;
        Ok(Self {
            root,
            catalog,
            config,
            slots: Arc::new(Semaphore::new(max_open)),
        })
    }

    /// Open or initialize the file for a trusted host's start request. Register
    /// the executable here and use the regular authorized `Runtime::start_run`
    /// API. Retries must use the original principal, fingerprint and key.
    /// Changed arguments reach the same receipt check. Use a fresh key for new
    /// work even after receipt expiry. Call [`Self::index`] after admission.
    ///
    /// # Errors
    /// Returns invalid identity, exhausted connection budget, file or schema errors.
    pub async fn for_start(
        &self,
        context: &crate::HostContext,
        fingerprint: Digest,
        key: &str,
    ) -> Result<Store, StoreError> {
        let home = runs::execution_key(
            context.principal(),
            &fingerprint.to_string(),
            key,
            &self.config.limits,
        )?;
        self.file(home, true).await
    }

    async fn file(&self, key: Digest, create: bool) -> Result<Store, StoreError> {
        let path = self.root.join(filename(key));
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| StoreError::Budget)?;
        let options = StoreOptions::default();
        let worker = Connection::start(options.queue_capacity, move || {
            db::Connection::local_file(&path, create, Some(permit))
        })
        .await?;
        let config = self.config.clone();
        worker
            .call(move |db| initialize(db, &config, key, create))
            .await
            .map_err(StoreError::from_worker)?;
        let mut store = Store::from_connection(worker, self.config.clone(), options);
        store.execution_key = Some(key);
        Ok(store)
    }

    /// Close the catalog and all its clones, leaving active executions alone.
    ///
    /// # Errors
    /// Returns a database close error.
    pub async fn close(self) -> Result<(), StoreError> {
        self.catalog.close().await.map_err(Into::into)
    }
}

fn filename(key: Digest) -> String {
    format!("run-{}.sqlite", &key.to_string()[7..])
}

fn initialize(
    db: &mut db::Connection,
    config: &StoreConfig,
    key: Digest,
    create: bool,
) -> Result<(), StoreError> {
    db.set_max_field_bytes(config.limits.max_document_bytes);
    db.busy_timeout(config.busy_timeout)?;
    db.pragma_update(None, "foreign_keys", true)?;
    db.pragma_update(None, "fullfsync", true)?;
    db.pragma_update(None, "synchronous", "FULL")?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    bind(&tx, key, create)?;
    tx.commit()?;
    schema::wal(db)
}

fn bind(tx: &db::Transaction<'_>, key: Digest, create: bool) -> Result<(), StoreError> {
    let app: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if create && app == 0 && version == 0 {
        return create_home(tx, key);
    } else if app != APPLICATION || version != super::SCHEMA_VERSION {
        return Err(StoreError::Schema);
    }
    let address: String = tx.query_row(
        "SELECT address FROM execution_home WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    if address != key.to_string() {
        return Err(StoreError::Corrupt);
    }
    Ok(())
}

fn create_home(tx: &db::Transaction<'_>, key: Digest) -> Result<(), StoreError> {
    schema::initialize_empty(tx)?;
    tx.execute_batch("CREATE UNIQUE INDEX one_run ON runs((1));
        CREATE TABLE execution_home(singleton INTEGER PRIMARY KEY CHECK(singleton=1), address TEXT NOT NULL) STRICT;")?;
    tx.execute("INSERT INTO execution_home VALUES(1,?1)", [key.to_string()])?;
    tx.pragma_update(None, "application_id", APPLICATION)?;
    Ok(())
}
