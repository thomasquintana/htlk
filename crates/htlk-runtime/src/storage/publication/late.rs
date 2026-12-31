//! Late responses are protected evidence, never executable response records.
use super::*;
use crate::storage::codec::{reference, text};
use htlk_executable::cbor;

impl PortableStore {
    pub(super) fn late_key(&self, run: &RunId) -> Result<Key> {
        Key::new(
            Domain::Binding,
            &Value::Array(vec![text("late"), text(run.as_str())]),
            &self.limits,
        )
    }

    pub(crate) async fn late_response(
        &self,
        run: &RunId,
        attempt: &str,
        payload: Vec<u8>,
        protection: Vec<u8>,
    ) -> Result<()> {
        self.current(run).await?;
        self.stage()
            .await?
            .stage_late(run, attempt, payload, protection)
            .await
    }

    async fn stage_late(
        &self,
        run: &RunId,
        attempt: &str,
        payload: Vec<u8>,
        protection: Vec<u8>,
    ) -> Result<()> {
        let stream = self.stream(run.clone());
        let key = self.late_key(run)?;
        let index = Index::new(&stream, &self.blobs, &self.limits, 64, 32)?;
        let body = self.blobs.put(payload).await?;
        let labels = self.blobs.put(protection).await?;
        let fact = Value::Array(vec![
            text("htlk.late/0.1"),
            text(&stream.namespace),
            text(run.as_str()),
            text(attempt),
            reference(Some(body)),
            reference(Some(labels)),
        ]);
        let object = self.blobs.put(cbor::encode(&fact, &self.limits)?).await?;
        let identity = format!("{attempt}:{body}");
        self.bind_late(key, index, &identity, object).await
    }

    async fn bind_late(
        &self,
        key: Key,
        index: Index<'_>,
        identity: &str,
        object: Digest,
    ) -> Result<()> {
        for _ in 0..16 {
            let expected = self.authority.head(key).await?;
            let root = expected.map(|h| h.object);
            let next = index
                .insert(root, IndexKey::Evidence("late", identity), object)
                .await?;
            if Some(next) == root {
                return Ok(());
            }
            let change = Change {
                expected,
                ownership: Ownership::Unowned,
                object: next,
            };
            match self.update(key, change).await {
                Err(StoreError::Conflict) => continue,
                result => return result,
            }
        }
        Err(StoreError::Conflict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{records::SecurityLabels, storage::codec::fields, store::Store};

    #[tokio::test]
    async fn concurrent_late_results_survive_reopen_without_advancing_the_run() {
        let clock = std::sync::Arc::new(super::super::tests::Fixed);
        let storage = PortableStore::ephemeral("ns", clock, Limits::default()).unwrap();
        let view = super::super::tests::start(&storage).await;
        let stream = &view.manifest().stream;
        let run = &stream.run;
        let limits = storage.limits();
        let store =
            Store::portable(storage.clone(), Default::default(), Default::default()).unwrap();
        let labels = SecurityLabels::new(vec!["private".into()], limits).unwrap();
        let attempt = hash_bytes(b"attempt").to_string();
        let save = async |v| {
            store
                .save_late_response(run, &attempt, &Value::Integer(v), &labels)
                .await
        };
        let (a, b) = tokio::join!(save(1), save(2));
        a.unwrap();
        b.unwrap();
        let watermark = storage.authority.watermark().await.unwrap();
        save(1).await.unwrap();
        assert_eq!(storage.authority.watermark().await.unwrap(), watermark);
        assert_eq!(watermark, (4, 2));
        store.close().await.unwrap();
        let recovered = storage.open(run.clone(), 2).await.unwrap();
        assert_eq!(recovered.state().records().count(), 0);
        let head = storage
            .authority
            .head(storage.late_key(run).unwrap())
            .await
            .unwrap();
        let root = head.unwrap().object;
        let index = Index::new(stream, &storage.blobs, limits, 64, 32).unwrap();
        for n in [1, 2] {
            let bytes = cbor::encode(&Value::Integer(n), limits).unwrap();
            let id = format!("{attempt}:{}", hash_bytes(&bytes));
            let object = index
                .get(root, IndexKey::Evidence("late", &id))
                .await
                .unwrap()
                .unwrap();
            let fact =
                cbor::decode(&storage.blobs.get(object, None).await.unwrap(), limits).unwrap();
            let [_, ns, origin, operation, body, protection] = fields(&fact).unwrap();
            assert_eq!(
                (ns, origin, operation),
                (&text("ns"), &text(run.as_str()), &text(&attempt))
            );
            let read = async |v| {
                storage
                    .blobs
                    .get(crate::storage::codec::digest(v).unwrap(), None)
                    .await
                    .unwrap()
            };
            assert_eq!(read(body).await, bytes);
            assert_eq!(
                cbor::decode(&read(protection).await, limits).unwrap(),
                labels.to_value(limits).unwrap()
            );
        }
    }
}
