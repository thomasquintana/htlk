use super::*;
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
