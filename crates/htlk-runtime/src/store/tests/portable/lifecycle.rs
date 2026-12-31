use super::*;

#[tokio::test]
async fn byte_limited_discovery_resumes_without_repeating_active_work() {
    let names: Vec<_> = (0..10).map(|n| n.to_string().repeat(511)).collect();
    let input: Vec<_> = names.iter().map(String::as_str).collect();
    let store = with_limits(
        &input,
        Limits {
            max_document_bytes: 4096,
            ..Default::default()
        },
    )
    .await;
    let ids: Vec<_> = names.iter().map(|n| seed(n).run_id).collect();
    let first = store.due_runs(7, 10, None, vec![]).await.unwrap();
    assert_eq!(first.runs, ids[..8]);
    assert_eq!(store.running_runs(None, 8).await.unwrap(), ids[..8]);
    assert_eq!(store.running_runs(None, 9).await, Err(StoreError::Invalid));
    let second = store.due_runs(7, 10, None, first.runs).await.unwrap();
    assert_eq!(second.runs, ids[8..]);
}

#[tokio::test]
async fn unresolved_provider_state_prevents_automatic_lease_release() {
    let store = partition(&["attempt"]).await;
    let run = &seed("attempt").run_id;
    let lease = store.acquire(run, "owner".into(), 1, 100).await.unwrap();
    let mut attempt = write("in-flight", None, false, 0);
    attempt.key.family = RecordFamily::Attempt;
    store
        .commit(&lease, transition("dispatch", vec![attempt], 2))
        .await
        .unwrap();
    assert_eq!(store.park_run(&lease, 7, 3, 9, false).await.unwrap(), None);
    assert_eq!(store.run_header(run).await.unwrap().sequence, 3);
    assert_eq!(store.parked_deadline(run).await.unwrap(), None);
}

#[tokio::test]
async fn renewal_and_handoff_preserve_exclusive_eligibility() {
    let store = partition(&["r"]).await;
    let id = &seed("r").run_id;
    let claim = |mode| store.acquire_inner(id, "worker".into(), 1, 100, mode);
    assert_eq!(store.parked_deadline(id).await.unwrap(), None);
    assert_eq!(
        claim(Acquisition::Parked).await.err(),
        Some(StoreError::Fenced)
    );
    let lease = claim(Acquisition::Due).await.unwrap();
    for mode in [
        Acquisition::Parked,
        Acquisition::Authority,
        Acquisition::Due,
    ] {
        assert_eq!(claim(mode).await.err(), Some(StoreError::Fenced));
    }
    assert_eq!(store.renew(&lease, 2, 99).await, Err(StoreError::Invalid));
    assert_eq!(
        store.renew_for(&lease, 2, 0).await,
        Err(StoreError::Invalid)
    );
    store.renew(&lease, 3, 110).await.unwrap();
    store.renew_for(&lease, 4, 110).await.unwrap();
    let current = store.run_header(id).await.unwrap();
    assert_eq!((current.sequence, current.expires_at_ms), (4, Some(117)));
    for (seq, wake) in [(3, 20), (4, 5)] {
        assert_eq!(
            store.park_run(&lease, 5, seq, wake, false).await,
            Err(StoreError::Conflict)
        );
    }
    assert_eq!(
        store.park_run(&lease, 5, 4, 20, false).await.unwrap(),
        Some(5)
    );
    assert!(!store.parked_at(id, 4, 19).await.unwrap());
    assert!(store.parked_at(id, 5, 19).await.unwrap());
    assert!(!store.parked_at(id, 5, 20).await.unwrap());
    assert_eq!(
        claim(Acquisition::Due).await.err(),
        Some(StoreError::Fenced)
    );
    let page = store
        .due_runs(19, 1, Some(vec![id.clone()]), vec![])
        .await
        .unwrap();
    assert_eq!(page.next_eligible, Some(20));
    assert!(page.runs.is_empty());
    let second = claim(Acquisition::Parked).await.unwrap();
    assert_eq!(second.fence, lease.fence + 1);
    assert_eq!(store.renew(&lease, 6, 150).await, Err(StoreError::Fenced));
    assert_eq!(
        store.park_run(&second, 7, 6, 6, true).await.unwrap(),
        Some(7)
    );
    assert_eq!(store.parked_deadline(id).await.unwrap(), Some(7));
}

#[tokio::test]
async fn discovery_filters_active_missing_and_terminal_heads_before_limiting() {
    let names = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"];
    let store = partition(&names).await;
    let ids = names.map(|n| seed(n).run_id);
    let id = &ids[1];
    let lease = store.acquire(id, "worker".into(), 1, 100).await.unwrap();
    let mut end = transition("end", vec![write("done", None, true, 1)], 2);
    end.next_status = Some(RunStatus::Succeeded);
    store.commit(&lease, end).await.unwrap();
    assert_eq!(
        store.acquire(id, "other".into(), 100, 200).await.err(),
        Some(StoreError::Terminal)
    );
    assert_eq!(store.renew(&lease, 3, 150).await, Err(StoreError::Terminal));
    assert!(store.deadlines(id, 3, None).await.unwrap().1.is_none());
    let mut selected = ids.to_vec();
    selected.push(seed("absent").run_id);
    let page = store
        .due_runs(3, 12, Some(selected), vec![ids[0].clone()])
        .await
        .unwrap();
    assert_eq!(page.runs, ids[2..]);
    let all = store
        .due_runs(3, 2, None, vec![ids[0].clone()])
        .await
        .unwrap();
    assert_eq!(all.runs, ids[2..4]);
    assert_eq!(
        store.running_runs(Some(&ids[0]), 2).await.unwrap(),
        ids[2..4]
    );
    assert_eq!(store.running_runs(None, 1).await.unwrap(), ids[..1]);
    assert_eq!(
        store.run_header(id).await.unwrap().status,
        RunStatus::Succeeded
    );
}

fn deadline(family: RecordFamily, id: &str, at: i64, done: bool) -> RecordWrite {
    let mut w = write(id, None, done, 0);
    w.key.family = family;
    w.payload = Value::Map(
        cbor::Map::try_from_entries([("deadline_ms".into(), Value::Integer(at))]).unwrap(),
    );
    w
}

#[tokio::test]
async fn a_mount_must_supply_the_new_root_deadline_and_still_be_live_at_publication() {
    let store = partition(&["mount"]).await;
    let run = seed("mount").run_id;
    let lease = store.acquire(&run, "worker".into(), 1, 100).await.unwrap();
    let root = ScopeInstanceId::extended_root(&run, 1, &Limits::default()).unwrap();
    let mount = |write| {
        let mut t = transition("mount", vec![write], 7);
        t.root = Some(RootReplacement {
            fingerprint: Digest::from_bytes([2; 32]),
            root_scope: root,
        });
        t
    };
    let before = store.run_header(&run).await.unwrap();
    let id = root.to_string();
    let wrong = deadline(RecordFamily::Scope, "other", 20, false);
    let mut invalid = deadline(RecordFamily::Scope, &id, 20, false);
    invalid.payload = Value::Null;
    let mut absent = invalid.clone();
    absent.payload = Value::Map(cbor::Map::try_from_entries([]).unwrap());
    for bad in [wrong, invalid, absent] {
        assert_eq!(
            store.commit(&lease, mount(bad)).await,
            Err(StoreError::Invalid)
        );
    }
    let expired = mount(deadline(RecordFamily::Scope, &id, 7, false));
    assert_eq!(store.commit(&lease, expired).await, Err(StoreError::Fenced));
    assert_eq!(store.run_header(&run).await.unwrap(), before);
    let live = mount(deadline(RecordFamily::Scope, &id, 8, false));
    store.commit(&lease, live).await.unwrap();
    assert_eq!(store.run_header(&run).await.unwrap().root_scope, root);
}

#[tokio::test]
async fn sequence_changes_invalidate_deadlines_and_pages_seek_exclusively() {
    use RecordFamily::*;
    let store = partition(&["deadlines"]).await;
    let id = &seed("deadlines").run_id;
    let lease = store.acquire(id, "worker".into(), 1, 100).await.unwrap();
    let (empty, _) = store.deadlines(id, 1, None).await.unwrap();
    let writes = vec![
        deadline(Scope, "a", 4, true),
        deadline(Scope, "b", 12, false),
        deadline(Invocation, "z", 3, true),
        deadline(Invocation, "y", 9, false),
        deadline(Guard, "g", 1, true),
        deadline(Usage, "other", 1, false),
    ];
    store
        .commit(&lease, transition("write", writes, 2))
        .await
        .unwrap();
    let (next, target) = store.deadlines(id, 5, Some(empty)).await.unwrap();
    assert!(target.is_none());
    assert_eq!(next.next, Some(9));
    assert_eq!(
        store.deadlines(id, 8, Some(next)).await.unwrap().0.next,
        Some(9)
    );
    assert!(
        matches!(store.deadlines(id,9,Some(next)).await.unwrap().1,Some(DeadlineTarget::Invocation(r)) if r.key.id=="y")
    );
    assert!(
        matches!(store.deadlines(id,12,Some(next)).await.unwrap().1,Some(DeadlineTarget::Scope(k)) if k=="b")
    );
    assert_eq!(store.guard_keys(id, 96).await.unwrap(), None);
    assert_eq!(
        store.guard_keys(id, 97).await.unwrap().unwrap(),
        ["g".to_string()].into()
    );
    let page = store.records(id, Scope, Some("a"), 2).await.unwrap();
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].key.id, "b");
    assert!(
        store
            .records(id, Scope, Some("b"), 2)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.find_record(Scope, "b").await.err(),
        Some(StoreError::Invalid)
    );
    let usage = deadline(Usage, "run", 7, false);
    store
        .commit(&lease, transition("timeout", vec![usage], 7))
        .await
        .unwrap();
    assert!(matches!(
        store.deadlines(id, 7, Some(next)).await.unwrap().1,
        Some(DeadlineTarget::Run)
    ));
}
