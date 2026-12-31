//! The deletion has reached the provider but its response may still be lost.
use super::*;
use crate::storage::{
    BlobError, BlobKey, BlobPage, BlobProvider, BlobSink, Creation, MemoryBlobs, Transfer,
};
use tokio::sync::Notify;

struct Paused {
    backend: Arc<dyn BlobProvider>,
    deletion: std::sync::OnceLock<Digest>,
    started: Notify,
    finish: Notify,
}

impl BlobProvider for Paused {
    fn durability(&self) -> Durability {
        self.backend.durability()
    }

    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.backend.create(key, bytes)
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        self.backend.length(key)
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        self.backend.read(key, sink)
    }

    fn candidates<'a>(&'a self, page: &'a BlobPage) -> Transfer<'a, Vec<Digest>> {
        self.backend.candidates(page)
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        Box::pin(async move {
            self.deletion
                .set(key.digest())
                .expect("unexpected second deletion");
            self.started.notify_one();
            self.finish.notified().await;
            self.backend.remove(key).await?;
            Err(BlobError::Unavailable)
        })
    }
}

#[tokio::test]
async fn delayed_delete_excludes_only_reserved_addresses_and_survives_uncertainty() {
    let authority = ExecutionAuthority::ephemeral("gc", Arc::new(Fixed)).unwrap();
    race(
        authority.clone(),
        authority,
        Arc::new(MemoryBlobs::default()),
    )
    .await;
}

async fn race(a: ExecutionAuthority, b: ExecutionAuthority, backend: Arc<dyn BlobProvider>) {
    let paused = Arc::new(Paused {
        backend,
        deletion: Default::default(),
        started: Notify::new(),
        finish: Notify::new(),
    });
    let limits = Limits::default();
    let blobs = Blobs::new(a.namespace(), paused.clone(), limits.max_document_bytes).unwrap();
    let collector = PortableStore::bind(a, blobs.clone(), limits.clone()).unwrap();
    let writer = PortableStore::bind(b, blobs, limits).unwrap();
    let data = b"reused across uploads";
    let id = writer.blobs.put(data.to_vec()).await.unwrap();
    let task = tokio::spawn(async move { collector.collect(None, 16).await });
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        paused.started.notified(),
    )
    .await
    .unwrap();
    assert_eq!(paused.deletion.get(), Some(&id));
    let reservation = writer.pending_collection().await.unwrap().unwrap();
    let reuse = || writer.register(id, Some(data.to_vec()), b"evidence".to_vec());
    assert_eq!(reuse().await, Err(StoreError::Closed));
    assert_eq!(writer.collect(None, 16).await, Err(StoreError::Conflict));
    let view = start(&writer).await;
    paused.finish.notify_one();
    assert_eq!(task.await.unwrap(), Err(StoreError::Closed));
    assert_eq!(writer.blobs.length(id).await, Err(BlobError::Missing));
    assert_eq!(reuse().await, Err(StoreError::Closed));
    assert_eq!(
        writer.pending_collection().await.unwrap(),
        Some(reservation)
    );
    writer.reconcile_collection(reservation).await.unwrap();
    reuse().await.unwrap();
    assert_eq!(
        writer.reconcile_collection(reservation).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(writer.collect(None, 128).await.unwrap().removed, 0);
    assert_eq!(writer.graph_bytes(id).await.unwrap(), data);
    assert_eq!(writer.open(run(), 2).await.unwrap().head, view.head);
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn two_postgres_clients_arbitrate_delayed_deletion() {
    let schema = format!(
        "gc_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let first = connect().await;
    let second = connect().await;
    let set = format!("SET search_path TO {schema}");
    first
        .batch_execute(&format!("CREATE SCHEMA {schema}; {set}"))
        .await
        .unwrap();
    second.batch_execute(&set).await.unwrap();
    let a = ExecutionAuthority::create_postgres(first, &schema, Arc::new(Fixed))
        .await
        .unwrap();
    let b = ExecutionAuthority::open_postgres(second, &schema, Arc::new(Fixed))
        .await
        .unwrap();
    let backend: Arc<dyn BlobProvider> = Arc::new(MemoryBlobs::default());
    #[cfg(feature = "s3")]
    let backend = std::env::var("HTLK_TEST_MINIO_PORT").map_or(backend, |port| {
        crate::storage::tests::s3(port.parse().unwrap())
    });
    race(a, b, backend).await;
    connect()
        .await
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "postgres")]
async fn connect() -> tokio_postgres::Client {
    let url = std::env::var("HTLK_TEST_POSTGRES_URL").unwrap();
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(async move { connection.await.unwrap() });
    client
}
