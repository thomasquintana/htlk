use super::*;
use crate::storage::{BlobKey, BlobProvider, BlobSink, Creation, Durability, Transfer};
use htlk_executable::digest::hash_bytes;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Paused {
    started: Notify,
    proceed: Notify,
    count: AtomicUsize,
}

impl BlobProvider for Paused {
    fn durability(&self) -> Durability {
        Durability::Ephemeral
    }

    fn create<'a>(&'a self, _: &'a BlobKey, _: Vec<u8>) -> Transfer<'a, Creation> {
        unreachable!()
    }

    fn remove<'a>(&'a self, _: &'a BlobKey) -> Transfer<'a, ()> {
        unreachable!()
    }

    fn length<'a>(&'a self, _: &'a BlobKey) -> Transfer<'a, u64> {
        unreachable!()
    }

    fn read<'a>(&'a self, _: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        Box::pin(async move {
            self.count.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            self.proceed.notified().await;
            sink.push(b"value")
        })
    }
}

#[tokio::test]
async fn one_transfer_for_overlapping_requests_and_capacity_recovered_on_abort() {
    tokio::time::timeout(std::time::Duration::from_secs(5), overlap())
        .await
        .unwrap();
}

async fn overlap() {
    let provider = Arc::new(Paused::default());
    assert_eq!(provider.durability(), Durability::Ephemeral);
    let blobs = Blobs::new("ns", provider.clone(), 10).unwrap();
    let pool = Arc::new(Downloads::new(blobs, None, 1).unwrap());
    let digest = hash_bytes(b"value");
    let owner = pool.clone();
    let task = tokio::spawn(async move { owner.get(digest).await });
    provider.started.notified().await;
    let mut second = Box::pin(pool.get(digest));
    let mut unrelated = Box::pin(pool.get(hash_bytes(b"other")));
    tokio::select! {
        biased;
        _ = &mut second => panic!("not yet released"),
        _ = &mut unrelated => panic!("over capacity"),
        _ = std::future::ready(()) => {}
    }
    assert_eq!(provider.count.load(Ordering::SeqCst), 1);
    provider.proceed.notify_one();
    let a = task.await.unwrap().unwrap();
    assert!(Arc::ptr_eq(&a, &second.await.unwrap()));
    drop(unrelated);
    let owner = pool.clone();
    let task = tokio::spawn(async move { owner.get(digest).await });
    provider.started.notified().await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(pool.active.lock().unwrap().is_empty());
}

#[tokio::test]
async fn warm_disk_hits_obey_each_reader_limit_and_invalidation() {
    use crate::storage::MemoryBlobs;
    use std::time::Duration;
    let root = std::env::temp_dir().join(format!("htlk-warm-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let disk = DiskCache::open(&root, 16, Duration::from_secs(60))
        .await
        .unwrap();
    let provider = Arc::new(MemoryBlobs::default());
    let blobs = |n| Blobs::new("ns", provider.clone(), n).unwrap();
    let open = |n| Downloads::new(blobs(n), Some(disk.clone()), 1).unwrap();
    assert!(matches!(
        Downloads::new(blobs(5), None, 0),
        Err(BlobError::Invalid)
    ));
    let id = blobs(5).put(b"value".to_vec()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        assert_eq!(&*open(6).get(id).await.unwrap(), b"value");
        blobs(5).remove(id).await.unwrap();
        assert_eq!(open(4).get(id).await, Err(BlobError::Limit));
        for n in [5, 6] {
            assert_eq!(&*open(n).get(id).await.unwrap(), b"value");
        }
        open(5).invalidate(id).await;
        assert_eq!(open(5).get(id).await, Err(BlobError::Missing));
    })
    .await
    .unwrap();
    drop(disk);
    std::fs::remove_dir_all(root).unwrap();
}
