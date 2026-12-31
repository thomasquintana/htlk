//! The deletion has reached the provider but its response may still be lost.
use super::*;
use crate::storage::{
    BlobError, BlobKey, BlobPage, BlobProvider, BlobSink, Creation, MemoryBlobs, Transfer,
};
use tokio::sync::Notify;

struct BlockedUploads {
    backend: MemoryBlobs,
    entered: tokio::sync::Semaphore,
    release: tokio::sync::Semaphore,
}

impl BlobProvider for BlockedUploads {
    fn durability(&self) -> Durability {
        self.backend.durability()
    }

    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        Box::pin(async move {
            self.entered.add_permits(1);
            tokio::time::timeout(std::time::Duration::from_secs(10), self.release.acquire())
                .await
                .expect("upload was never released")
                .unwrap()
                .forget();
            self.backend.create(key, bytes).await
        })
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        self.backend.length(key)
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        self.backend.read(key, sink)
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        self.backend.remove(key)
    }
}

#[tokio::test]
async fn a_slow_upload_cannot_serialize_or_unbound_the_projection_queue() {
    use tokio::sync::Semaphore;
    let backend = Arc::new(BlockedUploads {
        backend: MemoryBlobs::default(),
        entered: Semaphore::new(0),
        release: Semaphore::new(40),
    });
    let authority = ExecutionAuthority::ephemeral("uploads", Arc::new(Fixed)).unwrap();
    let blobs = Blobs::new("uploads", backend.clone(), 64).unwrap();
    let store = PortableStore::bind(authority, blobs, Limits::default()).unwrap();
    let staged = store.stage().await.unwrap();
    for i in 0..20 {
        staged.blobs.stage_dependency(vec![i]).await.unwrap();
        staged.blobs.stage_dependency(vec![i]).await.unwrap();
    }
    assert!(staged.blobs.stage_dependency(vec![0; 65]).await.is_err());
    assert_eq!(backend.entered.available_permits(), 0, "premature upload");
    assert_eq!(backend.release.forget_permits(40), 40);
    let writer = tokio::spawn(async move { staged.blobs.flush_indexes().await });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        backend.entered.acquire_many(8),
    )
    .await
    .unwrap()
    .unwrap()
    .forget();
    tokio::task::yield_now().await;
    assert_eq!(backend.entered.available_permits(), 0);
    assert_eq!(store.authority.watermark().await.unwrap(), (0, 0));
    backend.release.add_permits(40);
    writer.await.unwrap().unwrap();
    assert_eq!(backend.entered.available_permits(), 12);
    for i in 0..20 {
        assert_eq!(
            store.blobs.get(hash_bytes(&[i]), Some(1)).await.unwrap(),
            [i]
        );
    }
}

#[tokio::test]
async fn projection_spill_begins_only_after_the_count_or_byte_budget_is_full() {
    let store = PortableStore::ephemeral("spill", Arc::new(Fixed), Limits::default()).unwrap();
    for count in [1_u32, 4096] {
        let staged = store.stage().await.unwrap();
        let mut last = None;
        for i in 0..count {
            let data = if count == 1 {
                vec![7; 4 << 20]
            } else {
                i.to_be_bytes().to_vec()
            };
            last = Some(staged.blobs.stage_dependency(data).await.unwrap());
        }
        assert_eq!(
            store.blobs.length(last.unwrap()).await,
            Err(BlobError::Missing)
        );
        let spill = count.to_string().into_bytes();
        let id = staged.blobs.stage_dependency(spill.clone()).await.unwrap();
        assert_eq!(store.blobs.get(id, None).await.unwrap(), spill);
    }
    assert_eq!(store.authority.watermark().await.unwrap(), (0, 0));
}

#[tokio::test]
async fn published_dependency_reuse_avoids_create_but_detects_changed_bytes() {
    use tokio::sync::Semaphore;
    let backend = Arc::new(BlockedUploads {
        backend: MemoryBlobs::default(),
        entered: Semaphore::new(0),
        release: Semaphore::new(32),
    });
    let authority = ExecutionAuthority::ephemeral("reuse", Arc::new(Fixed)).unwrap();
    let blobs = Blobs::new("reuse", backend.clone(), 4096).unwrap();
    let store = PortableStore::bind(authority, blobs, Default::default()).unwrap();
    let data = b"retained metadata".to_vec();
    let id = hash_bytes(&data);
    store
        .register(id, Some(data.clone()), b"origin".to_vec())
        .await
        .unwrap();
    let before = backend.entered.available_permits();
    let stage = store.stage().await.unwrap();
    stage.blobs.stage_dependency(data.clone()).await.unwrap();
    stage.blobs.flush_indexes().await.unwrap();
    assert_eq!(backend.entered.available_permits(), before);
    let key = store.blobs.key(id);
    backend.backend.remove(&key).await.unwrap();
    backend
        .backend
        .create(&key, vec![0; data.len()])
        .await
        .unwrap();
    stage.blobs.stage_dependency(data).await.unwrap();
    assert!(matches!(
        stage.blobs.flush_indexes().await,
        Err(StoreError::Corrupt)
    ));
    assert_eq!(store.authority.watermark().await.unwrap(), (1, 0));
}

#[tokio::test]
async fn corrupt_segment_collision_blocks_the_manifest_and_the_entire_publication() {
    let store = PortableStore::ephemeral("collision", Arc::new(Fixed), Limits::default()).unwrap();
    let view = start(&store).await;
    let before = store.authority.watermark().await.unwrap();
    let next = batch(decision(3, Null, true));
    let stage = store.stage().await.unwrap();
    let mut prepared = stage
        .prepare(
            view.manifest.stream.clone(),
            Some((view.head, view.manifest.clone(), view.state)),
            next.clone(),
            Default::default(),
        )
        .await
        .unwrap();
    let manifest = hash_bytes(&prepared.manifest.encode(&store.limits).unwrap());
    let segment = prepared.manifest.segment;
    let key = store.blobs.key(segment);
    assert!(store.blobs.provider.create(&key, vec![0]).await.unwrap() == Creation::Created);
    assert!(prepared.seal(&stage, None, false).await.is_err());
    assert_eq!(store.blobs.length(manifest).await, Err(BlobError::Missing));
    let prior = store.open(run(), 2).await.unwrap();
    assert_eq!(prior.head(), view.head);
    assert!(prior.append(next, Default::default()).await.is_err());
    assert_eq!(store.authority.watermark().await.unwrap(), before);
    assert_eq!(
        store
            .open(run(), 2)
            .await
            .unwrap()
            .state()
            .header()
            .sequence,
        2
    );
}

struct Paused {
    backend: Arc<dyn BlobProvider>,
    deletion: std::sync::OnceLock<Digest>,
    started: Notify,
    finish: Notify,
    reject_flush: std::sync::atomic::AtomicBool,
}

impl BlobProvider for Paused {
    fn durability(&self) -> Durability {
        self.backend.durability()
    }

    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.backend.create(key, bytes)
    }

    fn flush(&self) -> Transfer<'_, ()> {
        if self.reject_flush.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(async { Err(BlobError::Unavailable) });
        }
        self.backend.flush()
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
async fn failed_media_flush_never_advances_a_head_or_receipt() {
    use std::sync::atomic::Ordering::SeqCst;
    let provider = Arc::new(Paused {
        backend: Arc::new(MemoryBlobs::default()),
        deletion: Default::default(),
        started: Notify::new(),
        finish: Notify::new(),
        reject_flush: true.into(),
    });
    let authority = ExecutionAuthority::ephemeral("flush", Arc::new(Fixed)).unwrap();
    let blobs = Blobs::new(
        "flush",
        provider.clone(),
        Limits::default().max_document_bytes,
    )
    .unwrap();
    let store = PortableStore::bind(authority, blobs, Limits::default()).unwrap();
    let id = hash_bytes(b"origin");
    let register = || store.register(id, Some(b"origin".to_vec()), b"source".to_vec());
    assert_eq!(register().await, Err(StoreError::Closed));
    assert_eq!(store.authority.watermark().await.unwrap(), (0, 0));
    assert_eq!(store.graph_bytes(id).await, Err(StoreError::Missing));
    provider.reject_flush.store(false, SeqCst);
    register().await.unwrap();
    let view = start(&store).await;
    let before = store.authority.watermark().await.unwrap();
    provider.reject_flush.store(true, SeqCst);
    assert!(matches!(
        view.append(batch(decision(3, Null, true)), Default::default())
            .await,
        Err(StoreError::Closed)
    ));
    assert_eq!(store.authority.watermark().await.unwrap(), before);
    assert_eq!(store.open(run(), 2).await.unwrap().manifest.through, 2);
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
        reject_flush: false.into(),
    });
    let limits = Limits::default();
    let blobs = Blobs::new(a.namespace(), paused.clone(), limits.max_document_bytes).unwrap();
    let collector = PortableStore::bind(a, blobs.clone(), limits.clone()).unwrap();
    let writer = PortableStore::bind(b, blobs, limits).unwrap();
    let data = b"reused across uploads";
    let id = writer.blobs.put(data.to_vec()).await.unwrap();
    let reader = collector.clone();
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
    delivery(reader, writer).await;
}

async fn delivery(a: PortableStore, b: PortableStore) {
    use crate::store::Store;
    let authority = a.authority().clone();
    let before = authority.watermark().await.unwrap();
    let bind = |s| Store::portable(s, Default::default(), Default::default()).unwrap();
    let (reader, writer) = (bind(a), bind(b));
    let notices = reader.pending_outbox(10).await.unwrap();
    assert_eq!(notices.len(), 2);
    assert_eq!(writer.pending_outbox(10).await.unwrap(), notices);
    let (a, b) = tokio::join!(
        reader.acknowledge(&notices[1]),
        writer.acknowledge(&notices[1])
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(reader.pending_outbox(10).await.unwrap(), notices[..1]);
    reader.acknowledge(&notices[0]).await.unwrap();
    let (a, b) = tokio::join!(reader.pending_outbox(10), writer.pending_outbox(10));
    assert!(a.unwrap().is_empty());
    assert!(b.unwrap().is_empty());
    assert_eq!(authority.watermark().await.unwrap(), before);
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
    race(a.clone(), b, backend.clone()).await;
    let inspector = connect().await;
    inspector.batch_execute(&set).await.unwrap();
    inspect_control_rows(a, backend, &inspector).await;
    inspector
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "postgres")]
async fn inspect_control_rows(
    authority: ExecutionAuthority,
    provider: Arc<dyn BlobProvider>,
    db: &tokio_postgres::Client,
) {
    let limits = Limits::default();
    let blobs = Blobs::new(authority.namespace(), provider, limits.max_document_bytes).unwrap();
    let store = PortableStore::bind(authority, blobs, limits).unwrap();
    let graph = b"PRIVATE executable".repeat(2048);
    let fp = hash_bytes(&graph);
    store
        .register(fp, Some(graph.clone()), b"PRIVATE source".to_vec())
        .await
        .unwrap();
    let mut entry = decision(3, Null, true);
    entry.causation = "PRIVATE decision".repeat(1024);
    let view = store.open(run(), 2).await.unwrap();
    view.append(batch(entry.clone()), Default::default())
        .await
        .unwrap();
    store
        .late_response(
            &run(),
            "PRIVATE attempt",
            b"PRIVATE reply".repeat(1024),
            b"PRIVATE protection".to_vec(),
        )
        .await
        .unwrap();
    assert_eq!(store.graph_bytes(fp).await.unwrap(), graph);
    assert_eq!(store.journal(&run(), 2, 3, 1).await.unwrap(), [entry]);
    // Escape format keeps printable ASCII visible in BYTEA, including CBOR
    // fields. Read every column through a separate database connection.
    db.batch_execute("SET bytea_output TO 'escape'")
        .await
        .unwrap();
    let tables = db
        .query(
            "SELECT tablename FROM pg_tables WHERE schemaname=current_schema() ORDER BY tablename",
            &[],
        )
        .await
        .unwrap();
    let names: Vec<&str> = tables.iter().map(|r| r.get(0)).collect();
    assert_eq!(
        names,
        [
            "htlk_authority",
            "htlk_authority_commits",
            "htlk_authority_heads",
            "htlk_authority_history",
            "htlk_authority_offsets"
        ]
    );
    for table in names {
        let rows = db
            .query(&format!("SELECT row_to_json(r)::text FROM {table} r"), &[])
            .await
            .unwrap();
        assert!(!rows.is_empty());
        for row in rows {
            let data: &str = row.get(0);
            assert!(
                !data.contains("PRIVATE"),
                "{table} contains execution bytes"
            );
        }
    }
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
