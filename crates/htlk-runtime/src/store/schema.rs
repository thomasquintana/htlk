//! Initialize empty SQLite databases under write authority before enabling WAL.
use super::*;

impl Store {
    /// Open an ordinary multi-run SQLite store with `fullfsync` requested
    /// in addition to WAL and `synchronous=FULL`. On macOS this requests
    /// device flushes like those used by single-execution files. Configure
    /// every writer independently; the setting is connection-local.
    ///
    /// # Errors
    /// Returns invalid limits, incompatible store or database failures.
    #[cfg(feature = "sqlite")]
    pub async fn open_full_sync(
        path: impl AsRef<Path>,
        config: StoreConfig,
    ) -> Result<Self, StoreError> {
        let options = StoreOptions::default();
        validate_config(&config, &options)?;
        let connection = Connection::open(path, options.queue_capacity).await?;
        connection
            .call(|db| db.pragma_update(None, "fullfsync", true))
            .await?;
        Self::initialize(connection, config, options, false).await
    }

    pub(super) async fn initialize(
        connection: Connection,
        config: StoreConfig,
        options: StoreOptions,
        memory: bool,
    ) -> Result<Self, StoreError> {
        let busy = config.busy_timeout;
        let maximum = config.limits.max_document_bytes;
        connection
            .call(move |db| -> Result<(), StoreError> {
                db.set_max_field_bytes(maximum);
                db.busy_timeout(busy)?;
                db.pragma_update(None, "foreign_keys", true)?;
                db.pragma_update(None, "synchronous", "FULL")?;
                schema(db)?;
                if !memory {
                    wal(db)?;
                }
                Ok(())
            })
            .await
            .map_err(StoreError::from_worker)?;
        Ok(Self::from_connection(connection, config, options))
    }
}

fn schema(db: &mut rusqlite::Connection) -> Result<(), StoreError> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let application: i64 = tx.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version == 0 && application == 0 {
        initialize_empty(&tx)?;
    } else if application != APPLICATION_ID || version != SCHEMA_VERSION {
        return Err(StoreError::Schema);
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn initialize_empty(tx: &rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    let tables: i64 = tx.query_row(
        "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
        [],
        |r| r.get(0),
    )?;
    if tables != 0 {
        return Err(StoreError::Schema);
    }
    for schema in [
        SCHEMA,
        REGISTRATION_SCHEMA,
        ARTIFACT_SCHEMA,
        RUN_SCHEMA,
        LATE_SCHEMA,
        MCP_SCHEMA,
        MCP_URL_SCHEMA,
        MCP_SUBSCRIPTIONS_SCHEMA,
        MCP_TASKS_SCHEMA,
        MCP_REMOTE_TASKS_SCHEMA,
        INSPECTION_SCHEMA,
    ] {
        tx.execute_batch(schema)?;
    }
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(())
}

pub(super) fn wal(db: &rusqlite::Connection) -> Result<(), StoreError> {
    db.pragma_update(None, "journal_mode", "WAL")?;
    let mode: String = db.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
    if mode != "wal" {
        return Err(StoreError::Schema);
    }
    Ok(())
}
