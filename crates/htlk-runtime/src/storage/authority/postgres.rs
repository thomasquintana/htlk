//! Partition-local control transactions. The namespace row serializes acceptance
//! only; no object I/O or application callback is performed under its lock.
use super::{
    Backend, Boundary, Clock, Commit, ExecutionAuthority, Head, History, Key, Publication, Receipt,
    Result, StoreError, View, format, prepare,
};
use crate::{
    clock::CoordinatorClock,
    storage::{codec::require, valid_namespace},
};
use htlk_executable::{
    cbor::{self, Limits},
    digest::Digest,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::runtime::Handle;
use tokio_postgres::{Client, GenericClient, Transaction, types::Type};

struct Shared {
    namespace: String,
    client: Mutex<Client>,
}

impl ExecutionAuthority {
    /// Install control tables in a fresh private schema and bind its partition.
    /// The host drives the connection and configures TLS, timeouts, failover,
    /// trusted search path and replication requirements.
    ///
    /// # Errors
    /// Invalid identity, existing schema, database or uncertain commit.
    pub async fn create_postgres(
        mut client: Client,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
    ) -> Result<Self> {
        if !valid_namespace(namespace) {
            return Err(StoreError::Invalid);
        }
        let tx = client.transaction().await.map_err(database)?;
        tx.batch_execute(include_str!("schema.sql"))
            .await
            .map_err(database)?;
        tx.execute(
            "INSERT INTO htlk_authority VALUES($1,'0.1',0,0,0)",
            &[&namespace],
        )
        .await
        .map_err(database)?;
        tx.commit().await.map_err(|_| StoreError::CommitUnknown)?;
        Self::open_postgres(client, namespace, clock).await
    }

    /// Bind a dedicated client to an initialized shared authority. Use separate
    /// clients for independent coordinators, all pointing to the writable primary.
    ///
    /// # Errors
    /// Missing authority or incompatible namespace and layout.
    pub async fn open_postgres(
        client: Client,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
    ) -> Result<Self> {
        let found = client
            .query_opt(
                "SELECT 1 FROM htlk_authority WHERE namespace=$1 AND version='0.1'",
                &[&namespace],
            )
            .await
            .map_err(database)?;
        if found.is_none() {
            return Err(StoreError::Schema);
        }
        let shared = Shared {
            namespace: namespace.into(),
            client: Mutex::new(client),
        };
        Self::bind(namespace, Arc::new(shared), clock)
    }
}

fn database(_: tokio_postgres::Error) -> StoreError {
    StoreError::Database
}

fn identity(key: Key) -> String {
    format!("{}:{}", format::domain(key.domain), key.id)
}

async fn current(
    db: &impl GenericClient,
    ns: &str,
    keys: impl Iterator<Item = Key>,
) -> Result<BTreeMap<Key, Head>> {
    let names: BTreeMap<_, _> = keys.map(|key| (identity(key), key)).collect();
    let ids: Vec<_> = names.keys().collect();
    let rows = db.query_typed(
        "SELECT identity,head FROM htlk_authority_heads WHERE namespace=$1 AND identity=ANY($2)",
        &[(&ns,Type::TEXT),(&ids,Type::TEXT_ARRAY)]).await.map_err(database)?;
    let mut heads = BTreeMap::new();
    for row in rows {
        let name: &str = row.try_get(0).map_err(database)?;
        let bytes: &[u8] = row.try_get(1).map_err(database)?;
        let key = names.get(name).ok_or(StoreError::Corrupt)?;
        heads.insert(
            *key,
            format::decode_head(&cbor::decode(bytes, &Limits::default())?)?,
        );
    }
    Ok(heads)
}

async fn lookup(db: &impl GenericClient, ns: &str, id: Digest) -> Result<Option<Receipt>> {
    let row = db
        .query_typed_opt(
            "SELECT control FROM htlk_authority_commits WHERE namespace=$1 AND request_id=$2",
            &[(&ns, Type::TEXT), (&id.to_string(), Type::TEXT)],
        )
        .await
        .map_err(database)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let commit = format::decode(ns, None, row.try_get(0).map_err(database)?)?;
    require(commit.receipt.request.id == id)?;
    Ok(Some(commit.receipt))
}

async fn lock(tx: &Transaction<'_>, ns: &str) -> Result<Clock> {
    let row = tx
        .query_typed_one(
            "SELECT serial,position,time_ms,set_config('synchronous_commit','on',true)
             FROM htlk_authority WHERE namespace=$1 FOR UPDATE",
            &[(&ns, Type::TEXT)],
        )
        .await
        .map_err(database)?;
    Ok(Clock {
        serial: row.try_get(0).map_err(database)?,
        position: row.try_get(1).map_err(database)?,
        time_ms: row.try_get(2).map_err(database)?,
    })
}

async fn accept(
    client: &mut Client,
    ns: &str,
    p: Publication,
    clock: &dyn CoordinatorClock,
) -> Result<Receipt> {
    let tx = client.transaction().await.map_err(database)?;
    let watermark = lock(&tx, ns).await?;
    // Both reads must start after the lock statement: its original snapshot
    // could precede the release of a concurrent publisher's row lock.
    let (receipt, heads) = tokio::join!(
        lookup(&tx, ns, p.request.id),
        current(&tx, ns, p.changes.keys().copied())
    );
    if let Some(receipt) = receipt? {
        return super::decision::reconcile(Some(receipt), p.request)?.ok_or(StoreError::Corrupt);
    }
    let view = View {
        clock: watermark,
        heads: heads?,
        ..View::default()
    };
    let commit = prepare(&view, &p, clock)?;
    write(&tx, ns, &commit).await?;
    tx.commit().await.map_err(|_| StoreError::CommitUnknown)?;
    Ok(commit.receipt)
}

async fn write(tx: &Transaction<'_>, ns: &str, commit: &Commit) -> Result<()> {
    let mut keys = Vec::new();
    let mut heads = Vec::new();
    let mut times = Vec::new();
    let mut created = Vec::new();
    for (key, head) in &commit.heads {
        created.push(head.generation == 1);
        keys.push(identity(*key));
        heads.push(cbor::encode(
            &format::encode_head(*head),
            &Limits::default(),
        )?);
        times.push(head.eligible_ms);
    }
    let r = commit.receipt;
    let control = format::encode(ns, None, commit)?;
    tx.query_typed_one("WITH changes AS (
            SELECT * FROM unnest($2::text[],$3::bytea[],$4::bigint[],$5::boolean[])
            WITH ORDINALITY AS c(identity,head,eligible_ms,created,n)
        ), history AS (
            INSERT INTO htlk_authority_history(namespace,position,identity,head,created)
            SELECT $1,$6,identity,head,created FROM changes WHERE identity LIKE 'run:%' ORDER BY n
        ), heads AS (
            INSERT INTO htlk_authority_heads SELECT $1,identity,head,eligible_ms FROM changes
            ON CONFLICT(namespace,identity) DO UPDATE SET head=excluded.head,eligible_ms=excluded.eligible_ms
        ), receipt AS (
            INSERT INTO htlk_authority_commits VALUES($1,$7,$6,$8,$9)
        )
        UPDATE htlk_authority SET serial=$7,position=$6,time_ms=$10 WHERE namespace=$1 RETURNING serial",
        &[
            (&ns,Type::TEXT), (&keys,Type::TEXT_ARRAY), (&heads,Type::BYTEA_ARRAY),
            (&times,Type::INT8_ARRAY), (&created,Type::BOOL_ARRAY), (&r.position,Type::INT8),
            (&r.serial,Type::INT8), (&r.request.id.to_string(),Type::TEXT),
            (&control,Type::BYTEA), (&r.time_ms,Type::INT8),
        ],
    )
    .await
    .map_err(database)?;
    Ok(())
}

impl super::Feed for Shared {
    fn watermark(&self) -> Result<(i64, i64, i64)> {
        let client = self.client.lock().map_err(|_| StoreError::Closed)?;
        let row = Handle::current()
            .block_on(client.query_typed_one(
                "SELECT serial,position,time_ms FROM htlk_authority WHERE namespace=$1",
                &[(&self.namespace, Type::TEXT)],
            ))
            .map_err(database)?;
        Ok((
            row.try_get(0).map_err(database)?,
            row.try_get(1).map_err(database)?,
            row.try_get(2).map_err(database)?,
        ))
    }

    fn event(&self, serial: i64) -> Result<Option<Commit>> {
        let client = self.client.lock().map_err(|_| StoreError::Closed)?;
        let row=Handle::current().block_on(client.query_one("SELECT a.serial,c.control FROM htlk_authority a LEFT JOIN htlk_authority_commits c ON a.namespace=c.namespace AND c.serial=$2 WHERE a.namespace=$1",&[&self.namespace,&serial])).map_err(database)?;
        if serial > row.try_get::<_, i64>(0).map_err(database)? {
            return Ok(None);
        }
        let commit = format::decode(&self.namespace, None, row.try_get(1).map_err(database)?)?;
        require(commit.receipt.serial == serial)?;
        Ok(Some(commit))
    }

    fn offset(&self, consumer: super::Offset, expected: Option<i64>) -> Result<i64> {
        let mut client = self.client.lock().map_err(|_| StoreError::Closed)?;
        Handle::current().block_on(offset(
            &mut client,
            &self.namespace,
            &consumer.to_string(),
            expected,
        ))
    }
}

async fn offset(
    client: &mut Client,
    ns: &str,
    consumer: &str,
    expected: Option<i64>,
) -> Result<i64> {
    let Some(n) = expected else {
        let row=client.query_one("SELECT COALESCE((SELECT serial FROM htlk_authority_offsets WHERE namespace=$1 AND consumer=$2),0)",&[&ns,&consumer]).await.map_err(database)?;
        return row.try_get(0).map_err(database);
    };
    let tx = client.transaction().await.map_err(database)?;
    tx.batch_execute("SET LOCAL synchronous_commit = on")
        .await
        .map_err(database)?;
    let updated = tx
        .execute(
            "INSERT INTO htlk_authority_offsets AS o
        SELECT $1,$2,$3 FROM htlk_authority_commits
        WHERE namespace=$1 AND serial=$3 AND ($4::bigint=0 OR EXISTS
            (SELECT 1 FROM htlk_authority_offsets WHERE namespace=$1 AND consumer=$2))
        ON CONFLICT(namespace,consumer) DO UPDATE SET serial=excluded.serial
        WHERE o.serial IN ($4,$3)",
            &[&ns, &consumer, &(n + 1), &n],
        )
        .await
        .map_err(database)?;
    if updated != 1 {
        return Err(StoreError::Conflict);
    }
    tx.commit().await.map_err(|_| StoreError::CommitUnknown)?;
    Ok(n + 1)
}

impl Backend for Shared {
    fn history(&self, query: History, position: i64) -> Result<Vec<Boundary>> {
        let client = self.client.lock().map_err(|_| StoreError::Closed)?;
        let select = "SELECT identity,head,ordinal,position FROM htlk_authority_history
            WHERE namespace=$1 AND ";
        let rows = Handle::current()
            .block_on(async {
                match query {
                    History::Run(key) => {
                        let sql = format!("{select}position<=$2 AND identity=$3 ORDER BY position DESC LIMIT 1");
                        client
                            .query_typed(&sql, &[(&self.namespace,Type::TEXT), (&position,Type::INT8), (&identity(key),Type::TEXT)])
                            .await
                    },
                    History::Created(after) | History::Changed(after) => {
                        let filter = if matches!(query, History::Created(_)) {
                            "created AND "
                        } else {
                            ""
                        };
                        // Limit before filtering: the first future ordinal ends the
                        // requested prefix, even with millions of later commits.
                        let sql = format!("SELECT * FROM ({select}{filter}ordinal>$3
                            ORDER BY ordinal LIMIT 128) candidates WHERE position<=$2 ORDER BY ordinal");
                        client
                            .query_typed(&sql, &[(&self.namespace,Type::TEXT), (&position,Type::INT8), (&after,Type::INT8)])
                            .await
                    },
                }
            })
            .map_err(database)?;
        rows.into_iter()
            .map(|row| {
                let ordinal = row.try_get(2).map_err(database)?;
                let position = row.try_get(3).map_err(database)?;
                let (key, head) = page_entry(super::Domain::Run, "run:", row)?;
                Ok(Boundary {
                    ordinal,
                    position,
                    key,
                    head,
                })
            })
            .collect()
    }

    fn page(&self, domain: super::Domain, after: Option<Digest>) -> Result<Vec<(Key, Head)>> {
        let client = self.client.lock().map_err(|_| StoreError::Closed)?;
        let prefix = format!("{}:", format::domain(domain));
        let start = after.map_or_else(|| prefix.clone(), |id| format!("{prefix}{id}"));
        let end = format!("{prefix}~");
        let rows=Handle::current().block_on(client.query_typed(
            "SELECT identity,head FROM htlk_authority_heads WHERE namespace=$1 AND identity COLLATE \"C\">$2 AND identity COLLATE \"C\"<$3 ORDER BY identity COLLATE \"C\" LIMIT 128",
            &[(&self.namespace,Type::TEXT),(&start,Type::TEXT),(&end,Type::TEXT)])).map_err(database)?;
        rows.into_iter()
            .map(|row| page_entry(domain, &prefix, row))
            .collect()
    }

    fn head(&self, key: Key) -> Result<Option<Head>> {
        let client = self.client.lock().map_err(|_| StoreError::Closed)?;
        Ok(Handle::current()
            .block_on(current(&*client, &self.namespace, std::iter::once(key)))?
            .remove(&key))
    }

    fn receipt(&self, id: Digest) -> Result<Option<Receipt>> {
        let client = self.client.lock().map_err(|_| StoreError::Closed)?;
        Handle::current().block_on(lookup(&*client, &self.namespace, id))
    }

    fn publish(&self, proposal: Publication, clock: &dyn CoordinatorClock) -> Result<Receipt> {
        let mut client = self.client.lock().map_err(|_| StoreError::Closed)?;
        Handle::current().block_on(accept(&mut client, &self.namespace, proposal, clock))
    }
}

fn page_entry(
    domain: super::Domain,
    prefix: &str,
    row: tokio_postgres::Row,
) -> Result<(Key, Head)> {
    let name: &str = row.try_get(0).map_err(database)?;
    let id = name
        .strip_prefix(prefix)
        .ok_or(StoreError::Corrupt)?
        .parse()
        .map_err(|_| StoreError::Corrupt)?;
    let bytes: &[u8] = row.try_get(1).map_err(database)?;
    Ok((
        Key { domain, id },
        format::decode_head(&cbor::decode(bytes, &Limits::default())?)?,
    ))
}
