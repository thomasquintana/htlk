use super::*;
use crate::HostContext;
use std::path::PathBuf;

struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("htlk-runs-{}", getrandom::u64().unwrap()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    async fn open(&self) -> ExecutionDirectory {
        ExecutionDirectory::open(&self.0, StoreConfig::default(), 2)
            .await
            .unwrap()
    }

    fn file(&self) -> PathBuf {
        std::fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| {
                p.extension().is_some_and(|s| s == "sqlite")
                    && p.file_name().unwrap() != "catalog.sqlite"
            })
            .unwrap()
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

async fn open(dir: &ExecutionDirectory, key: &str) -> Result<Store, StoreError> {
    let host = HostContext::new("host".into(), &Limits::default()).unwrap();
    let graph = registration::tests::executable().0.fingerprint();
    dir.for_start(&host, graph, key).await
}

async fn start(store: Store, key: &str) -> RunId {
    let (store, prepared, mut request) = prepare(store).await;
    request.key = key.into();
    store
        .initialize_run(prepared, request, AdmissionTime::Relative(10), 100)
        .await
        .unwrap()
}

#[tokio::test]
async fn competing_starts_share_one_receipt_and_recovery_fences_the_loser() {
    let root = Root::new();
    let dir = root.open().await;
    let other = root.open().await;
    let (a, b) = tokio::join!(open(&dir, "request"), open(&other, "request"));
    let (a, b) = (a.unwrap(), b.unwrap());
    let (x, y) = tokio::join!(start(a.clone(), "request"), start(b.clone(), "request"));
    assert_eq!(x, y);
    assert_eq!(a.run_header(&x).await.unwrap().sequence, 2);
    let old = a.acquire(&x, "old".into(), 20, 30).await.unwrap();
    assert!(matches!(
        b.acquire(&y, "new".into(), 29, 40).await,
        Err(StoreError::Fenced)
    ));
    let next = b.acquire(&y, "new".into(), 30, 40).await.unwrap();
    assert!(next.fence() > old.fence());
    assert_eq!(a.renew(&old, 31, 50).await, Err(StoreError::Fenced));
    let (_, prepared, mut request) = prepare(a.clone()).await;
    request.digest = Digest::from_bytes([9; 32]);
    assert_eq!(
        a.initialize_run(prepared, request, AdmissionTime::Relative(31), 100)
            .await,
        Err(StoreError::IdempotencyConflict)
    );
    let (_, prepared, request) = prepare(a.clone()).await;
    assert_eq!(
        a.initialize_run(prepared, request, AdmissionTime::Relative(110), 100)
            .await,
        Err(StoreError::Expired)
    );
    let header = b.run_header(&y).await.unwrap();
    a.close().await.unwrap();
    b.close().await.unwrap();
    assert!(dir.runs(None, 1).await.unwrap().is_empty());
    assert_eq!(dir.rebuild().await.unwrap(), 1);
    let reopened = other.reopen(&x).await.unwrap();
    assert_eq!(reopened.run_header(&x).await.unwrap(), header);
    reopened.close().await.unwrap();
    assert!(matches!(
        Store::open(root.file(), Default::default()).await,
        Err(StoreError::Schema)
    ));
    dir.close().await.unwrap();
    other.close().await.unwrap();
}

#[tokio::test]
async fn catalog_loss_does_not_merge_histories_or_lose_a_run() {
    let root = Root::new();
    let dir = root.open().await;
    let a = open(&dir, "request").await.unwrap();
    let b = open(&dir, "../other").await.unwrap();
    assert!(matches!(
        open(&dir.clone(), "third").await,
        Err(StoreError::Budget)
    ));
    let (_, prepared, request) = prepare(b.clone()).await;
    assert_eq!(
        b.initialize_run(prepared, request, AdmissionTime::Relative(10), 100)
            .await,
        Err(StoreError::IdempotencyConflict)
    );
    let (x, y) = tokio::join!(start(a.clone(), "request"), start(b.clone(), "../other"));
    assert_ne!(x, y);
    assert_eq!(a.run_header(&y).await.err(), Some(StoreError::Missing));
    assert_eq!(b.run_header(&x).await.err(), Some(StoreError::Missing));
    dir.index(&a, &x).await.unwrap();
    dir.index(&a, &x).await.unwrap();
    dir.index(&b, &y).await.unwrap();
    a.close().await.unwrap();
    b.close().await.unwrap();
    dir.close().await.unwrap();
    std::fs::remove_file(root.0.join("catalog.sqlite")).unwrap();
    let dir = root.open().await;
    assert!(matches!(dir.reopen(&x).await, Err(StoreError::Missing)));
    assert_eq!(dir.rebuild().await.unwrap(), 2);
    let mut runs = [x, y];
    runs.sort();
    assert_eq!(dir.runs(None, 1).await.unwrap(), runs[..1]);
    assert_eq!(dir.runs(Some(&runs[0]), 1).await.unwrap(), runs[1..]);
    let bad = root.0.join("run-broken.sqlite");
    std::fs::write(&bad, b"").unwrap();
    assert!(dir.rebuild().await.is_err());
    assert_eq!(dir.runs(None, 2).await.unwrap(), runs);
    dir.close().await.unwrap();
}

#[tokio::test]
async fn stale_catalog_cannot_initialize_missing_or_substituted_files() {
    let root = Root::new();
    let dir = root.open().await;
    let a = open(&dir, "request").await.unwrap();
    let x = start(a.clone(), "request").await;
    dir.index(&a, &x).await.unwrap();
    a.close().await.unwrap();
    let first = root.file();
    std::fs::remove_file(&first).unwrap();
    assert!(dir.reopen(&x).await.is_err());
    assert!(!first.exists());
    open(&dir, "another").await.unwrap().close().await.unwrap();
    std::fs::rename(root.file(), &first).unwrap();
    assert_eq!(dir.reopen(&x).await.err(), Some(StoreError::Corrupt));
    dir.close().await.unwrap();
}
