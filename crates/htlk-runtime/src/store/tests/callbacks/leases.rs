use super::*;

#[tokio::test]
async fn host_renewal_never_shortens_a_lease_or_revives_an_old_session() {
    let r = Run::portable(|_| {}).await;
    let acquire = |until| r.db.acquire_mcp_owner(r.owner.host(), "host", 1, until);
    assert_eq!(acquire(10).await.err(), Some(StoreError::Invalid));
    let owner = acquire(50).await.unwrap();
    let epoch =
        r.db.open_mcp_epoch(&owner, hash_bytes(b"server"), 10)
            .await
            .unwrap();
    assert_eq!(acquire(60).await.err(), Some(StoreError::Fenced));
    for invalid in [10, 49] {
        assert_eq!(
            r.db.renew_mcp_owner(&owner, 1, invalid).await,
            Err(StoreError::Invalid)
        );
    }
    r.db.renew_mcp_owner(&owner, 10, 60).await.unwrap();
    r.time.0.store(50, Ordering::SeqCst);
    r.db.validate_mcp_owner(&owner, 50).await.unwrap();
    r.db.release_mcp_owner(&owner, 50).await.unwrap();
    let next = acquire(100).await.unwrap();
    assert_eq!(next.generation(), owner.generation() + 1);
    assert_eq!(
        r.db.close_mcp_epoch(&next, epoch.id, 50).await,
        Err(StoreError::Fenced)
    );
    assert_eq!(
        r.db.release_mcp_owner(&owner, 50).await,
        Err(StoreError::Fenced)
    );
    assert!(!r.db.mcp_session(&next, epoch.id).await.unwrap().closed);
}

impl Run {
    pub(super) async fn alter(&self, sql: &'static str) {
        let changed = self
            .db
            .connection
            .call(move |db| db.execute(sql, []))
            .await
            .unwrap();
        assert_eq!(changed, 1);
    }
}

#[actix::test]
async fn stale_registration_and_expiry_cannot_allocate_an_epoch_or_fence_the_current_owner() {
    expiry(Run::new(|_| {}).await).await;
    expiry(Run::portable(|_| {}).await).await;
}

async fn expiry(r: Run) {
    let server = hash_bytes(b"server");
    let existing = r.db.mcp_session(&r.owner, r.session).await.unwrap();
    let future = McpOwner::new(
        r.owner.host().clone(),
        r.owner.scope().clone(),
        2,
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(
        r.db.open_mcp_epoch(&future, server, 4).await.unwrap_err(),
        StoreError::Fenced
    );
    r.time.0.store(99, Ordering::SeqCst);
    r.db.validate_mcp_owner(&r.owner, 99).await.unwrap();
    let next = r.db.open_mcp_epoch(&r.owner, server, 99).await.unwrap();
    assert_eq!(next.epoch, existing.epoch + 1);
    r.time.0.store(100, Ordering::SeqCst);
    assert_eq!(
        r.db.open_mcp_epoch(&r.owner, server, 100)
            .await
            .unwrap_err(),
        StoreError::Fenced
    );
    let successor =
        r.db.acquire(&r.origin.run_id, "replacement".into(), 100, 200)
            .await
            .unwrap();
    assert_eq!(successor.fence(), future.generation());
    r.time.0.store(102, Ordering::SeqCst);
    assert_eq!(
        r.db.validate_mcp_owner(&r.owner, 101).await,
        Err(StoreError::Fenced)
    );
    let current = r.db.open_mcp_epoch(&future, server, 102).await.unwrap();
    assert_eq!(current.generation, successor.fence());
    assert_eq!(
        r.db.close_mcp_epoch(&future, r.session, 102).await,
        Err(StoreError::Fenced)
    );
    for _ in 0..2 {
        r.db.close_mcp_epoch(&future, current.id, 102)
            .await
            .unwrap();
    }
    assert_eq!(
        r.db.mcp_session(&future, r.session)
            .await
            .unwrap()
            .generation,
        1
    );
}

#[actix::test]
async fn owner_key_alone_cannot_override_conflicting_identity_or_a_newer_generation() {
    let r = Run::new(|_| {}).await;
    for sql in [
        "UPDATE mcp_owners SET principal='other'",
        "UPDATE mcp_owners SET principal='principal',name='foreign'",
        "UPDATE mcp_owners SET name='callbacks',generation=2",
    ] {
        r.alter(sql).await;
        assert_eq!(
            r.db.validate_mcp_owner(&r.owner, 4).await,
            Err(StoreError::Fenced)
        );
    }
    assert_eq!(
        r.db.open_mcp_epoch(&r.owner, hash_bytes(b"server"), 5)
            .await
            .unwrap_err(),
        StoreError::Fenced
    );
    r.alter("UPDATE mcp_owners SET generation=1").await;
    r.db.validate_mcp_owner(&r.owner, 6).await.unwrap();
}
