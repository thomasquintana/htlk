use super::*;

#[derive(Default)]
struct LostReply {
    view: Mutex<View>,
    sends: AtomicI64,
}

impl Feed for LostReply {
    fn watermark(&self) -> Result<(i64, i64, i64)> {
        self.view.watermark()
    }

    fn event(&self, serial: i64) -> Result<Option<Commit>> {
        self.view.event(serial)
    }

    fn offset(&self, consumer: Offset, advance: Option<i64>) -> Result<i64> {
        self.view.offset(consumer, advance)
    }
}

impl Backend for LostReply {
    fn history(&self, query: History, position: i64) -> Result<Vec<Boundary>> {
        self.view.history(query, position)
    }

    fn page(&self, domain: Domain, after: Option<Digest>) -> Result<Vec<(Key, Head)>> {
        self.view.page(domain, after)
    }

    fn head(&self, key: Key) -> Result<Option<Head>> {
        self.view.head(key)
    }

    fn receipt(&self, id: Digest) -> Result<Option<Receipt>> {
        self.view.receipt(id)
    }

    fn publish(&self, proposal: Publication, clock: &dyn CoordinatorClock) -> Result<Receipt> {
        if self.sends.fetch_add(1, Ordering::SeqCst) == 0 {
            self.view.publish(proposal, clock)?;
        }
        Err(StoreError::CommitUnknown)
    }
}

#[tokio::test]
async fn only_the_winning_receipt_resolves_uncertainty_without_resubmission() {
    let backend = Arc::new(LostReply::default());
    let auth = ExecutionAuthority::bind("ns", backend.clone(), Arc::new(Time::default())).unwrap();
    let first = publication(1, None, Ownership::Unowned);
    let request = first.request;
    let committed = auth.confirm(first).await.unwrap();
    assert_eq!(committed.request, request);
    let head = auth.head(run()).await.unwrap();
    let second = publication(2, head, Ownership::Unowned);
    assert_eq!(auth.confirm(second).await, Err(StoreError::CommitUnknown));
    let mut conflict = publication(1, head, Ownership::Unowned);
    conflict.request.digest = id(99);
    assert_eq!(auth.confirm(conflict).await, Err(StoreError::CommitUnknown));
    assert_eq!(backend.sends.load(Ordering::SeqCst), 3);
    assert_eq!(auth.watermark().await.unwrap(), (1, 1));
    assert_eq!(auth.head(run()).await.unwrap(), head);
}
