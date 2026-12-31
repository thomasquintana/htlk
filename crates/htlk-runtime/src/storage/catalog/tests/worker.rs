use super::*;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Default)]
struct Reports(Arc<Mutex<Vec<Projection>>>);

impl Catalog for Reports {
    async fn through(&mut self, _: &str) -> Result<i64, StoreError> {
        Ok(self.0.lock().unwrap().len() as i64)
    }

    async fn apply(&mut self, event: &Projection) -> Result<(), StoreError> {
        let mut events = self.0.lock().unwrap();
        assert_eq!(
            events.len() as i64 + 1,
            event.serial,
            "replayed a committed destination update"
        );
        events.push(event.clone());
        Ok(())
    }
}

#[tokio::test]
async fn a_stopped_worker_and_a_catalog_ahead_of_the_source_never_acknowledge_work() {
    let source = store();
    start(&source).await;
    let id = hash_bytes(b"lag");
    let mut reports = Reports::default();
    let mut worker = CatalogWorker::new(source.clone(), reports.clone(), id);
    let (_stop, rx) = tokio::sync::watch::channel(true);
    tokio::time::timeout(
        Duration::from_secs(5),
        worker.run(1, Duration::from_secs(60), rx),
    )
    .await
    .expect("an already stopped worker must return before its idle timer")
    .unwrap();
    assert!(reports.0.lock().unwrap().is_empty());
    assert_eq!(worker.progress().await.unwrap().lag(), 2);
    let foreign = store();
    start(&foreign).await;
    foreign
        .register(hash_bytes(b"new"), Some(vec![1]), vec![2])
        .await
        .unwrap();
    for n in 1..=3 {
        reports
            .apply(&foreign.catalog_event(n).await.unwrap().unwrap())
            .await
            .unwrap();
    }
    assert_eq!(worker.step(1).await, Err(StoreError::Corrupt));
    assert_eq!(source.authority().offset(id, None).await.unwrap(), 0);
}

#[tokio::test]
async fn malformed_registration_inventory_blocks_delivery_without_skipping_the_event() {
    use crate::storage::{
        authority::{Change, Domain, Key, Ownership, Publication, Request},
        codec::{reference, text},
    };
    use htlk_executable::cbor::{self, Value};
    for items in [vec![], vec![reference(Some(hash_bytes(b"origin"))); 2]] {
        let source = store();
        let fp = reference(Some(hash_bytes(b"graph")));
        let key = Key::new(Domain::Registration, &fp, source.limits()).unwrap();
        let inventory = Value::Array(vec![
            text("htlk.registration/0.1"),
            fp,
            reference(Some(hash_bytes(b"envelope"))),
            Value::Array(items),
        ]);
        let object = source
            .blobs()
            .put(cbor::encode(&inventory, source.limits()).unwrap())
            .await
            .unwrap();
        let change = Change {
            expected: None,
            ownership: Ownership::Unowned,
            object,
        };
        source
            .authority()
            .publish(Publication {
                request: Request {
                    id: object,
                    digest: object,
                },
                observed_ms: 0,
                deadline_ms: None,
                processing: None,
                changes: [(key, change)].into(),
            })
            .await
            .unwrap();
        let id = hash_bytes(b"consumer");
        let mut worker = CatalogWorker::new(source.clone(), Reports::default(), id);
        assert_eq!(worker.step(2).await, Err(StoreError::Corrupt));
        assert_eq!(
            worker.progress().await.unwrap(),
            Progress {
                available: 1,
                projected: 0,
                acknowledged: 0
            }
        );
    }
}

#[tokio::test]
async fn independent_offsets_recover_unacknowledged_delivery_and_rebuild_from_empty() {
    let source = store();
    let run = start(&source).await;
    source
        .late_response(&run.manifest().stream.run, "late", vec![0], vec![1])
        .await
        .unwrap();
    let id = hash_bytes(b"reports");
    let original = source.authority().watermark().await.unwrap();
    let mut reports = Reports::default();
    let bind = |sink| CatalogWorker::new(source.clone(), sink, id);
    let mut first = bind(reports.clone());
    for limit in [0, 1025] {
        assert_eq!(first.step(limit).await, Err(StoreError::Invalid));
    }
    assert_eq!(
        first.step(1).await.unwrap(),
        Progress {
            available: 3,
            projected: 1,
            acknowledged: 1
        }
    );
    reports
        .apply(&source.catalog_event(2).await.unwrap().unwrap())
        .await
        .unwrap();
    let mut recovered = bind(reports.clone());
    assert_eq!(recovered.step(1).await.unwrap().lag(), 1);
    assert_eq!(recovered.step(1024).await.unwrap().lag(), 0);
    assert!(reports.0.lock().unwrap()[2].updates.is_empty());
    let rebuilt = Reports::default();
    let mut rebuild = bind(rebuilt.clone());
    assert_eq!(
        rebuild.step(2).await.unwrap(),
        Progress {
            available: 3,
            projected: 2,
            acknowledged: 3
        }
    );
    assert_eq!(rebuild.step(1).await.unwrap().lag(), 0);
    assert_eq!(*rebuilt.0.lock().unwrap(), *reports.0.lock().unwrap());
    assert_eq!(source.authority().watermark().await.unwrap(), original);
    assert_eq!(
        source
            .authority()
            .offset(hash_bytes(b"other"), None)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn a_host_can_stop_delivery_while_idle_and_restart_with_the_same_cursor() {
    let source = store();
    start(&source).await;
    let sink = Reports::default();
    let id = hash_bytes(b"consumer");
    let (stop, rx) = tokio::sync::watch::channel(false);
    let mut worker = CatalogWorker::new(source.clone(), sink.clone(), id);
    assert_eq!(
        worker.run(1, Duration::ZERO, rx.clone()).await,
        Err(StoreError::Invalid)
    );
    let handle = tokio::spawn(async move { worker.run(1, Duration::from_secs(3600), rx).await });
    tokio::time::timeout(Duration::from_secs(10), async {
        while sink.0.lock().unwrap().len() != 2 {
            tokio::task::yield_now().await;
        }
        stop.send(true).unwrap();
        handle.await.unwrap().unwrap();
    })
    .await
    .unwrap();
    assert_eq!(source.authority().offset(id, None).await.unwrap(), 2);
    let (stop, rx) = tokio::sync::watch::channel(false);
    drop(stop);
    let mut next = CatalogWorker::new(source, sink, id);
    tokio::time::timeout(
        Duration::from_secs(5),
        next.run(1, Duration::from_secs(3600), rx),
    )
    .await
    .expect("a closed stop channel must not wait for the next poll")
    .unwrap();
}
