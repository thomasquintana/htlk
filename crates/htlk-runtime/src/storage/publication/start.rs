//! Host start bindings and immutable artifact references.
use super::{
    Change, Domain, Key, Ownership, PortableStore, Prepared, Result, RunId, StoreError, require,
};
use crate::{
    identity::ArtifactId,
    storage::codec::{digest, fields, number, reference, string, text},
    store::runs::HostRequest,
};
use htlk_executable::{
    cbor::{self, Value},
    digest::{Digest, hash_bytes},
};

#[test]
fn a_start_receipt_cannot_cross_identity_or_version() {
    struct Clock;
    impl crate::clock::CoordinatorClock for Clock {
        fn now_ms(&self) -> std::result::Result<i64, crate::failure::RuntimeFailure> {
            Ok(0)
        }
    }
    let store =
        PortableStore::ephemeral("receipts", std::sync::Arc::new(Clock), Default::default())
            .unwrap();
    let key = store.host_key("alice", "start", "g", "a").unwrap();
    let other = store.host_key("bob", "start", "g", "a").unwrap();
    let make = |kind: &str| {
        Value::Array(vec![
            text(kind),
            reference(Some(key.id)),
            text("run"),
            reference(Some(hash_bytes(b"request"))),
            Value::Integer(100),
        ])
    };
    let valid = make("htlk.start/0.1");
    assert_eq!(store.decode_binding(key, &valid).unwrap().0.as_str(), "run");
    assert_eq!(
        store.decode_binding(other, &valid),
        Err(StoreError::Corrupt)
    );
    assert_eq!(
        store.decode_binding(key, &make("htlk.start/0.2")),
        Err(StoreError::Corrupt)
    );
}

impl PortableStore {
    fn host_key(&self, principal: &str, method: &str, target: &str, key: &str) -> Result<Key> {
        Key::new(
            Domain::Binding,
            &Value::Array(vec![
                text("host"),
                text(principal),
                text(method),
                text(target),
                text(key),
            ]),
            &self.limits,
        )
    }

    async fn binding(&self, key: Key, object: Digest) -> Result<(RunId, Digest, i64)> {
        let bytes = self.blobs.get(object, None).await?;
        let data = cbor::decode(&bytes, &self.limits)?;
        self.decode_binding(key, &data)
    }

    fn decode_binding(&self, key: Key, data: &Value) -> Result<(RunId, Digest, i64)> {
        let [kind, identity, run, request, expires] = fields(data)?;
        require(kind == &text("htlk.start/0.1") && digest(identity)? == key.id)?;
        Ok((
            RunId::new(string(run)?.into(), &self.limits).map_err(|_| StoreError::Corrupt)?,
            digest(request)?,
            number(expires)?,
        ))
    }

    pub(crate) async fn start_receipt(
        &self,
        r: &HostRequest,
        now: i64,
        absolute: bool,
    ) -> Result<Option<RunId>> {
        let key = self.host_key(&r.principal, &r.method, &r.target, &r.key)?;
        let Some(head) = self.authority.head(key).await? else {
            return Ok(None);
        };
        let (run, digest, expires) = self.binding(key, head.object).await?;
        if now >= expires && !absolute {
            return Ok(None);
        }
        if digest != r.digest {
            return Err(StoreError::IdempotencyConflict);
        }
        if now >= expires {
            return Err(StoreError::Expired);
        }
        Ok(Some(run))
    }

    pub(crate) async fn artifact_reference(&self, id: ArtifactId) -> Result<Digest> {
        let key = super::references::reference(self, &id.to_string())?;
        let h = self.authority.head(key).await?.ok_or(StoreError::Missing)?;
        if h.object == hash_bytes(b"htlk.expired/0.1") {
            return Err(StoreError::Expired);
        }
        Ok(h.object)
    }
}

impl Prepared {
    pub(super) async fn bind_start(&mut self, store: &PortableStore) -> Result<()> {
        let r = self.state.start_receipt().ok_or(StoreError::Invalid)?;
        let key = store.host_key(
            &r.principal,
            "start_run",
            &r.fingerprint.to_string(),
            &r.idempotency_key,
        )?;
        let expected = store.authority.head(key).await?;
        if let Some(head) = expected {
            let (_, _, expiry) = store.binding(key, head.object).await?;
            if expiry > self.manifest.timestamp_ms || self.proposal.deadline_ms.is_some() {
                return Err(StoreError::Conflict);
            }
        }
        let binding = Value::Array(vec![
            text("htlk.start/0.1"),
            reference(Some(key.id)),
            text(self.manifest.stream.run.as_str()),
            reference(Some(r.request_digest)),
            Value::Integer(r.expires_at_ms),
        ]);
        let object = store
            .blobs
            .stage_dependency(cbor::encode(&binding, &store.limits)?)
            .await?;
        self.proposal.changes.insert(
            key,
            Change {
                expected,
                ownership: Ownership::Unowned,
                object,
            },
        );
        Ok(())
    }
}
