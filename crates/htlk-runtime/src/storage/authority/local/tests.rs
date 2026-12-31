use super::*;
use crate::{
    clock::SystemClock,
    storage::authority::{Change, Domain, Ownership, Request},
};

fn proposal(n: u8, slot: u8) -> Pending {
    let id = Digest::from_bytes([n; 32]);
    let key = Key {
        domain: Domain::Run,
        id: Digest::from_bytes([slot; 32]),
    };
    let change = Change {
        expected: None,
        ownership: Ownership::Unowned,
        object: id,
    };
    Pending {
        proposal: Publication {
            request: Request { id, digest: id },
            observed_ms: 0,
            deadline_ms: None,
            processing: None,
            changes: std::collections::BTreeMap::from([(key, change)]),
        },
        result: Arc::default(),
    }
}

#[test]
fn grouped_commit_preserves_order_replay_conflicts_and_deadlines() {
    use super::super::Feed;
    let root = std::env::temp_dir().join(format!("htlk-group-{}", getrandom::u64().unwrap()));
    let local = Local::open(root.clone(), "ns".into(), true).unwrap();
    let mut expired = proposal(4, 3);
    expired.proposal.deadline_ms = Some(1);
    let requests = [
        proposal(1, 1),
        proposal(2, 1),
        proposal(1, 1),
        expired,
        proposal(3, 2),
    ];
    let replies = local.group(&requests, &SystemClock).unwrap();
    assert_eq!(replies[0].unwrap().serial, 1);
    assert_eq!(replies[1], Err(StoreError::Conflict));
    assert_eq!(replies[2], replies[0]);
    assert_eq!(replies[3], Err(StoreError::Fenced));
    assert_eq!(replies[4].unwrap().position, 2);
    drop(local);
    let restored = Local::open(root.clone(), "ns".into(), false).unwrap();
    for (serial, index) in [(1, 0), (2, 4)] {
        let commit = restored.event(serial).unwrap().unwrap();
        assert_eq!(commit.receipt, replies[index].unwrap());
        assert_eq!(
            restored.receipt(commit.receipt.request.id).unwrap(),
            Some(commit.receipt)
        );
    }
    assert_eq!(restored.event(3).unwrap(), None);
    drop(restored);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failure_after_first_control_file_leaves_entire_group_unpublished() {
    let root = std::env::temp_dir().join(format!("htlk-abort-{}", getrandom::u64().unwrap()));
    let local = Local::open(root.clone(), "ns".into(), true).unwrap();
    let requests = [proposal(1, 1), proposal(2, 2)];
    fs::create_dir(root.join(name(2))).unwrap();
    assert!(local.group(&requests, &SystemClock).is_err());
    assert!(root.join(name(1)).is_file());
    assert_eq!(local.pointer().unwrap(), (0, None));
    for p in &requests {
        assert_eq!(local.receipt(p.proposal.request.id).unwrap(), None);
        assert_eq!(
            local
                .head(*p.proposal.changes.keys().next().unwrap())
                .unwrap(),
            None
        );
    }
    drop(local);
    fs::remove_dir(root.join(name(2))).unwrap();
    let restored = Local::open(root.clone(), "ns".into(), false).unwrap();
    let accepted = restored
        .publish(requests[1].proposal.clone(), &SystemClock)
        .unwrap();
    assert_eq!(accepted.serial, 1);
    assert_eq!(
        restored.receipt(requests[0].proposal.request.id).unwrap(),
        None
    );
    drop(restored);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn final_handle_releases_exclusion_even_with_an_inherited_descriptor() {
    let path = std::env::temp_dir().join(format!(
        "htlk-lock-{}-{}",
        std::process::id(),
        getrandom::u64().unwrap()
    ));
    let local = Local::open(path.clone(), "lock".into(), true).unwrap();
    let inherited = local.directory.try_clone().unwrap();
    let other = || Local::open(path.clone(), "lock".into(), false);
    assert!(matches!(other(), Err(StoreError::Conflict)));
    drop(local);
    let reopened = other().unwrap();
    drop(inherited);
    assert!(matches!(other(), Err(StoreError::Conflict)));
    drop(reopened);
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn committed_redo_recovers_before_exposure_and_cannot_revive_a_deleted_body() {
    use super::super::Feed;
    use crate::storage::{BlobError, Blobs, Creation, FileBlobs};
    let root = std::env::temp_dir().join(format!("htlk-redo-{}", getrandom::u64().unwrap()));
    let objects = root.join("objects");
    fs::create_dir_all(&objects).unwrap();
    let files = Arc::new(FileBlobs::open(&objects).await.unwrap());
    let disk = Blobs::new("ns", files.clone(), 64).unwrap();
    let path = root.join("authority");
    let id = hash_bytes(b"object root");
    let open =
        |create| Local::initialize(path.clone(), "ns".into(), create, Some((files.clone(), id)));
    let mut local = open(true).unwrap();
    let log = local.log.as_mut().unwrap();
    // Simulate a process that never schedules its materializer.
    log.stop();
    let body = b"new dependency";
    let key = hash_bytes(body);
    assert!(matches!(
        log.insert(key, body.to_vec()),
        Ok(Creation::Created)
    ));
    let group = [proposal(1, 1), proposal(2, 2)];
    let answers = local.group(&group, &SystemClock).unwrap();
    assert_eq!(answers[1].unwrap().serial, 2);
    let first = local.event(1).unwrap();
    assert_eq!(disk.get(key, None).await, Err(BlobError::Missing));
    drop(local);
    assert!(Local::open(path.clone(), "ns".into(), false).is_err());
    let file = path.join(name(1));
    let frame = fs::read(&file).unwrap();
    fs::write(&file, &frame[..frame.len() - 1]).unwrap();
    assert!(open(false).is_err());
    assert_eq!(disk.get(key, None).await, Err(BlobError::Missing));
    fs::write(&file, &frame).unwrap();
    // A crash may leave a link before retirement of the redo tail. Only an
    // exact duplicate can be reused, even if the length is unchanged.
    use crate::storage::BlobProvider;
    files
        .create(&disk.key(key), vec![0; body.len()])
        .await
        .unwrap();
    assert!(open(false).is_err());
    assert_eq!(fs::read(&file).unwrap(), frame);
    disk.remove(key).await.unwrap();
    disk.put(body.to_vec()).await.unwrap();
    let restored = open(false).unwrap();
    assert_eq!(restored.event(1).unwrap(), first);
    assert_eq!(
        restored.event(2).unwrap().unwrap().receipt,
        answers[1].unwrap()
    );
    assert_eq!(disk.get(key, None).await.unwrap(), body);
    drop(restored);
    disk.remove(key).await.unwrap();
    let again = open(false).unwrap();
    assert_eq!(again.event(1).unwrap(), first);
    assert_eq!(disk.get(key, None).await, Err(BlobError::Missing));
    drop(again);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn acknowledged_run_replays_from_log_without_materialized_objects() {
    use crate::storage::{
        BlobError, BlobProvider, Blobs, FileBlobs, PortableStore,
        publication::tests::{Fixed, start},
    };
    let root = std::env::temp_dir().join(format!("htlk-joint-{}", getrandom::u64().unwrap()));
    let objects = root.join("objects");
    fs::create_dir_all(&objects).unwrap();
    let disk = Arc::new(FileBlobs::open(&objects).await.unwrap());
    let path = root.join("authority");
    let id = hash_bytes(b"paired");
    let open =
        |create| Local::initialize(path.clone(), "ns".into(), create, Some((disk.clone(), id)));
    let bind = |local: Local| {
        let local = Arc::new(local);
        let auth = ExecutionAuthority::bind("ns", local.clone(), Arc::new(Fixed)).unwrap();
        let provider = Arc::new(paired::Paired(local));
        assert!(provider.shares_log(&auth));
        assert!(
            !provider.shares_log(&ExecutionAuthority::ephemeral("ns", Arc::new(Fixed)).unwrap())
        );
        let blobs = Blobs::new("ns", provider, Limits::default().max_document_bytes).unwrap();
        PortableStore::new(auth, blobs, Limits::default()).unwrap()
    };
    let mut local = open(true).unwrap();
    local.log.as_mut().unwrap().stop();
    let store = bind(local);
    let view = start(&store).await;
    let head = view.head();
    let run = view.manifest().stream.run.clone();
    let raw = Blobs::new("ns", disk.clone(), Limits::default().max_document_bytes).unwrap();
    assert_eq!(raw.get(head.object, None).await, Err(BlobError::Missing));
    assert_eq!(store.open(run.clone(), 10).await.unwrap().head(), head);
    drop(view);
    drop(store);
    fs::write(path.join(name(3)), b"uncommitted tail").unwrap();
    let recovered = bind(open(false).unwrap());
    let replay = recovered.open(run, 10).await.unwrap();
    assert_eq!(replay.head(), head);
    assert_eq!(replay.state().header().sequence, 2);
    assert_eq!(recovered.authority().watermark().await.unwrap(), (2, 2));
    assert!(raw.get(head.object, None).await.is_ok());
    drop(replay);
    drop(recovered);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn logged_handles_share_exclusion_and_reject_swapped_roots_and_excess_staging() {
    use crate::storage::{BlobError, Blobs, FileBlobs};
    let root = std::env::temp_dir().join(format!("htlk-bounds-{}", getrandom::u64().unwrap()));
    let objects = root.join("objects");
    fs::create_dir_all(&objects).unwrap();
    let (authority, provider) =
        ExecutionAuthority::create_logged(&root, "ns", Arc::new(SystemClock))
            .await
            .unwrap();
    let open = || ExecutionAuthority::open_logged(&root, "ns", Arc::new(SystemClock));
    let disk = Blobs::new(
        "ns",
        Arc::new(FileBlobs::open(&objects).await.unwrap()),
        segment::MAX_BYTES,
    )
    .unwrap();
    let body = vec![7; segment::MAX_BYTES];
    let id = hash_bytes(&body);
    provider.prepare(&disk.key(id), body).await.unwrap();
    assert_eq!(disk.length(id).await, Err(BlobError::Missing));
    let spill = hash_bytes(b"x");
    provider
        .prepare(&disk.key(spill), vec![b'x'])
        .await
        .unwrap();
    assert_eq!(disk.get(spill, None).await.unwrap(), b"x");
    drop(authority);
    assert!(matches!(open().await, Err(StoreError::Conflict)));
    provider.flush().await.unwrap();
    assert_eq!(disk.length(id).await.unwrap(), segment::MAX_BYTES);
    drop(provider);
    drop(open().await.unwrap());
    let wrong = reference(Some(hash_bytes(b"foreign")));
    fs::write(
        objects.join(".partition"),
        cbor::encode(&wrong, &Limits::default()).unwrap(),
    )
    .unwrap();
    assert!(open().await.is_err());
    fs::remove_dir_all(root).unwrap();
}
