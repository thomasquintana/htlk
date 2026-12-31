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
    let provider = Arc::new(Paused::default());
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
