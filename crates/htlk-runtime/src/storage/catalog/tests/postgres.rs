use super::*;
use crate::storage::catalog::CatalogWorker;
use tokio_postgres::{Client, NoTls};

async fn connect(schema: &str, create: bool) -> Client {
    let url = std::env::var("HTLK_TEST_POSTGRES_URL").unwrap();
    let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
    tokio::spawn(async move { connection.await.unwrap() });
    if create {
        client
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
    }
    client
        .batch_execute(&format!("SET search_path TO {schema}"))
        .await
        .unwrap();
    client
}

async fn fresh(schema: &str, source: &PortableStore) -> CatalogWorker<PostgresCatalog> {
    let sink = PostgresCatalog::create(connect(schema, true).await, "reports")
        .await
        .unwrap();
    CatalogWorker::new(source.clone(), sink, hash_bytes(b"catalog"))
}

async fn inspect(db: &Client) {
    let query = "SELECT row_to_json(r)::text FROM htlk_catalog_runs r
               UNION ALL SELECT row_to_json(r)::text FROM htlk_catalog_registrations r
               UNION ALL SELECT row_to_json(r)::text FROM htlk_catalog_progress r";
    let rows = db.query(query, &[]).await.unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows {
        let data: String = row.get(0);
        assert!(!data.contains("PRIVATE"));
        assert!(!data.contains(&hash_bytes(b"PRIVATE response").to_string()));
    }
    let row = db
        .query_one("SELECT sources FROM htlk_catalog_registrations", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    let row = db
        .query_one("SELECT generation FROM htlk_catalog_runs", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 3);
}

async fn renew(view: crate::storage::RunView) -> crate::storage::RunView {
    use crate::{
        storage::codec::Batch,
        store::{JournalEntry, JournalEvent},
    };
    use htlk_executable::cbor::Value::{Array, Integer, Text};
    let entry = JournalEntry {
        sequence: 3,
        event: JournalEvent::OwnershipRenewed,
        record_version: "0.1",
        run_id: view.manifest().stream.run.clone(),
        timestamp_ms: 20,
        actor: "owner".into(),
        causation: "PRIVATE lease".into(),
        command_id: None,
        payload: Array(vec![Text("owner".into()), Integer(1), Integer(200)]),
    };
    let batch = Batch {
        id: "PRIVATE batch".into(),
        entries: vec![entry],
    };
    view.append(batch, Default::default()).await.unwrap().0
}

#[tokio::test]
async fn missing_reporting_tables_never_stop_publication_or_replicate_protected_data() {
    let source = store();
    let schema = format!("failure_{}", getrandom::u64().unwrap());
    let mut worker = fresh(&schema, &source).await;
    let db = connect(&schema, false).await;
    let fp = hash_bytes(b"graph");
    source
        .register(
            fp,
            Some(b"PRIVATE graph".to_vec()),
            b"PRIVATE origin".to_vec(),
        )
        .await
        .unwrap();
    db.batch_execute("DROP TABLE htlk_catalog_runs CASCADE")
        .await
        .unwrap();
    let view = start(&source).await;
    assert_eq!(worker.step(8).await, Err(StoreError::Database));
    let lag = worker.progress().await.unwrap();
    assert_eq!((lag.projected, lag.acknowledged, lag.lag()), (1, 1, 2));
    let run = view.manifest().stream.run.clone();
    let accepted = renew(view).await;
    source
        .register(fp, None, b"PRIVATE other".to_vec())
        .await
        .unwrap();
    source
        .late_response(
            &run,
            "PRIVATE operation",
            b"PRIVATE response".to_vec(),
            b"PRIVATE labels".to_vec(),
        )
        .await
        .unwrap();
    assert_eq!(worker.step(1).await, Err(StoreError::Database));
    drop(worker);
    let original = source.authority().watermark().await.unwrap();
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    let mut rebuilt = fresh(&schema, &source).await;
    assert_eq!(rebuilt.step(16).await.unwrap().lag(), 0);
    let db = connect(&schema, false).await;
    inspect(&db).await;
    assert_eq!(source.open(run, 3).await.unwrap().head(), accepted.head());
    assert_eq!(source.authority().watermark().await.unwrap(), original);
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn invalid_partition_or_regressing_progress_cannot_overwrite_a_catalog() {
    let schema = format!("invalid_{}", getrandom::u64().unwrap());
    let db = connect(&schema, true).await;
    assert!(matches!(
        PostgresCatalog::create(connect(&schema, false).await, "../").await,
        Err(StoreError::Invalid)
    ));
    let mut sink = PostgresCatalog::create(connect(&schema, false).await, "reports")
        .await
        .unwrap();
    assert!(matches!(
        PostgresCatalog::open(connect(&schema, false).await, "").await,
        Err(StoreError::Schema)
    ));
    assert!(matches!(
        PostgresCatalog::open(connect(&schema, false).await, "foreign").await,
        Err(StoreError::Schema)
    ));
    let source = store();
    start(&source).await;
    let mut first = source.catalog_event(1).await.unwrap().unwrap();
    let mut oversized = first.clone();
    oversized.updates.resize(4097, first.updates[0].clone());
    assert_eq!(sink.apply(&oversized).await, Err(StoreError::Invalid));
    assert_eq!(sink.through("reports").await.unwrap(), 0);
    sink.apply(&first).await.unwrap();
    first.serial = 0;
    assert_eq!(sink.apply(&first).await, Err(StoreError::Invalid));
    first.serial = 2;
    first.time_ms = 0;
    assert_eq!(sink.apply(&first).await, Err(StoreError::Corrupt));
    first.time_ms = 20;
    first.position = 0;
    assert_eq!(sink.apply(&first).await, Err(StoreError::Corrupt));
    first.namespace = "other".into();
    assert_eq!(sink.apply(&first).await, Err(StoreError::Schema));
    assert_eq!(sink.through("reports").await.unwrap(), 1);
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn catalog_serializes_duplicate_delivery_and_rolls_back_partial_updates() {
    let schema = format!("reports_{}", getrandom::u64().unwrap());
    let db = connect(&schema, true).await;
    let mut a = PostgresCatalog::create(connect(&schema, false).await, "reports")
        .await
        .unwrap();
    let mut b = PostgresCatalog::open(connect(&schema, false).await, "reports")
        .await
        .unwrap();
    assert_eq!(a.through("another").await, Err(StoreError::Schema));
    let source = store();
    let graph = hash_bytes(b"graph");
    source
        .register(
            graph,
            Some(b"private graph".to_vec()),
            b"private origin".to_vec(),
        )
        .await
        .unwrap();
    let view = start(&source).await;
    let event = async |n| source.catalog_event(n).await.unwrap().unwrap();
    let mut first = event(1).await;
    assert_eq!(a.apply(&event(2).await).await, Err(StoreError::Conflict));
    first.updates.push(first.updates[0].clone());
    assert_eq!(a.apply(&first).await, Err(StoreError::Corrupt));
    assert_eq!(b.through("reports").await.unwrap(), 0);
    assert!(
        db.query("SELECT * FROM htlk_catalog_registrations", &[])
            .await
            .unwrap()
            .is_empty()
    );
    for n in 1..=3 {
        let projection = event(n).await;
        let (left, right) = tokio::join!(a.apply(&projection), b.apply(&projection));
        left.unwrap();
        right.unwrap();
    }
    a.apply(&event(2).await).await.unwrap();
    assert_eq!(a.through("reports").await.unwrap(), 3);
    let row = db
        .query_one(
            "SELECT manifest::text,sequence,position FROM htlk_catalog_runs",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), view.head().object.to_string());
    assert_eq!(row.get::<_, i64>(1), 2);
    assert_eq!(row.get::<_, i64>(2), 2);
    let row = db
        .query_one(
            "SELECT runs,decisions::bigint,publications::bigint FROM htlk_catalog_totals",
            &[],
        )
        .await
        .unwrap();
    assert_eq!([0, 1, 2].map(|i| row.get::<_, i64>(i)), [1, 2, 2]);
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
