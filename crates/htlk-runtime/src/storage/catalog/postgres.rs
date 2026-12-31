//! A disposable reporting schema. Only the cursor and fixed-size summaries
//! cross the SQL boundary. No connection is shared with the execution authority.
use super::{Catalog, Projection, StoreError, Summary};
use crate::storage::valid_namespace;
use tokio_postgres::{Client, GenericClient, Transaction};

type Result<T> = std::result::Result<T, StoreError>;

/// Asynchronous PostgreSQL reporting sink for a single partition. Use a
/// dedicated connection and trusted search path in a separate private schema.
pub struct PostgresCatalog {
    client: Client,
    namespace: String,
}

fn database(_: tokio_postgres::Error) -> StoreError {
    StoreError::Database
}

impl PostgresCatalog {
    /// Initialize empty reporting tables. The host drives the connection.
    ///
    /// # Errors
    /// Invalid namespace, existing schema, unavailable or ambiguous transaction.
    pub async fn create(mut client: Client, namespace: &str) -> Result<Self> {
        if !valid_namespace(namespace) {
            return Err(StoreError::Invalid);
        }
        let tx = client.transaction().await.map_err(database)?;
        tx.batch_execute(include_str!("schema.sql"))
            .await
            .map_err(database)?;
        tx.execute(
            "INSERT INTO htlk_catalog_progress VALUES(true,$1,'0.1',0,0,0)",
            &[&namespace],
        )
        .await
        .map_err(database)?;
        tx.commit().await.map_err(|_| StoreError::CommitUnknown)?;
        Ok(Self {
            client,
            namespace: namespace.into(),
        })
    }

    /// Open an existing reporting schema after a restart or ambiguous commit.
    ///
    /// # Errors
    /// Incompatible namespace or schema, unavailable database.
    pub async fn open(client: Client, namespace: &str) -> Result<Self> {
        let mut sink = Self {
            client,
            namespace: namespace.into(),
        };
        sink.through(namespace).await?;
        Ok(sink)
    }

    fn check(&self, namespace: &str) -> Result<()> {
        if self.namespace != namespace || !valid_namespace(namespace) {
            return Err(StoreError::Schema);
        }
        Ok(())
    }
}

impl Catalog for PostgresCatalog {
    async fn through(&mut self, namespace: &str) -> Result<i64> {
        self.check(namespace)?;
        cursor(&self.client, namespace, false).await
    }

    async fn apply(&mut self, event: &Projection) -> Result<()> {
        self.check(&event.namespace)?;
        let tx = self.client.transaction().await.map_err(database)?;
        if advance(&tx, event).await? {
            for update in &event.updates {
                upsert(&tx, event, update).await?;
            }
        }
        tx.commit().await.map_err(|_| StoreError::CommitUnknown)
    }
}

async fn cursor(db: &impl GenericClient, namespace: &str, lock: bool) -> Result<i64> {
    let mut query = String::from(
        "SELECT serial FROM htlk_catalog_progress
        WHERE singleton AND namespace=$1 AND version='0.1'",
    );
    if lock {
        query.push_str(" FOR UPDATE");
    }
    db.query_opt(&query, &[&namespace])
        .await
        .map_err(database)?
        .ok_or(StoreError::Schema)?
        .try_get(0)
        .map_err(database)
}

async fn advance(tx: &Transaction<'_>, e: &Projection) -> Result<bool> {
    if e.serial <= 0 || e.updates.len() > 4096 {
        return Err(StoreError::Invalid);
    }
    let prior = cursor(tx, &e.namespace, true).await?;
    if prior >= e.serial {
        return Ok(false);
    }
    if prior != e.serial - 1 {
        return Err(StoreError::Conflict);
    }
    let query = "UPDATE htlk_catalog_progress SET serial=$1,position=$2,time_ms=$3
        WHERE singleton AND position <= $2 AND time_ms <= $3";
    let affected = tx
        .execute(query, &[&e.serial, &e.position, &e.time_ms])
        .await
        .map_err(database)?;
    match affected {
        1 => Ok(true),
        _ => Err(StoreError::Corrupt),
    }
}

const REGISTRATION: &str = "INSERT INTO htlk_catalog_registrations VALUES($1::text,$2::text,$3,$4)
             ON CONFLICT(fingerprint) DO UPDATE SET inventory=excluded.inventory,
             sources=excluded.sources, serial=excluded.serial
             WHERE htlk_catalog_registrations.sources < excluded.sources";

const RUN:&str="INSERT INTO htlk_catalog_runs VALUES($1::text,$2::text,$3,$4,$5,$6::text,$7::text,$8,$9,$10)
             ON CONFLICT(run_key) DO UPDATE SET fingerprint=excluded.fingerprint,status=excluded.status,
             sequence=excluded.sequence,generation=excluded.generation,manifest=excluded.manifest,
             checkpoint=excluded.checkpoint,serial=excluded.serial,position=excluded.position,time_ms=excluded.time_ms
             WHERE htlk_catalog_runs.generation+1=excluded.generation
               AND htlk_catalog_runs.sequence<excluded.sequence";

async fn upsert(tx: &Transaction<'_>, e: &Projection, update: &Summary) -> Result<()> {
    let affected = match update {
        Summary::Registration {
            fingerprint,
            inventory,
            sources,
        } => {
            tx.execute(
                REGISTRATION,
                &[
                    &fingerprint.to_string(),
                    &inventory.to_string(),
                    sources,
                    &e.serial,
                ],
            )
            .await
        },
        Summary::Run {
            key,
            fingerprint,
            status,
            sequence,
            generation,
            manifest,
            checkpoint,
        } => {
            tx.execute(
                RUN,
                &[
                    &key.to_string(),
                    &fingerprint.to_string(),
                    &status.as_str(),
                    sequence,
                    generation,
                    &manifest.to_string(),
                    &checkpoint.map(|d| d.to_string()),
                    &e.serial,
                    &e.position,
                    &e.time_ms,
                ],
            )
            .await
        },
    }
    .map_err(database)?;
    match affected {
        1 => Ok(()),
        _ => Err(StoreError::Corrupt),
    }
}
