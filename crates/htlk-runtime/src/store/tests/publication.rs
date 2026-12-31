use super::*;
mod admission;
mod responses;

async fn active() -> (SqliteStore, RunLease) {
    let store = SqliteStore::in_memory(StoreConfig::default())
        .await
        .unwrap();
    let run = seed("publication");
    store.create_run(run.clone()).await.unwrap();
    let lease = store
        .acquire(&run.run_id, "owner".into(), 0, 100)
        .await
        .unwrap();
    (store, lease)
}

async fn resident() -> (Store, RunLease) {
    let store = portable::partition(&["publication"]).await;
    let lease = store
        .acquire(&seed("publication").run_id, "owner".into(), 0, 100)
        .await
        .unwrap();
    (store, lease)
}

fn reply(actor: &str, answer: bool) -> RecordWrite {
    let mut record = write("cancel", None, true, 0);
    record.key.family = RecordFamily::Reply;
    record.payload = Value::Map(
        cbor::Map::try_from_entries([
            ("principal".into(), Value::Text(actor.into())),
            ("method".into(), Value::Text("cancel_run".into())),
            ("response".into(), Value::Bool(answer)),
        ])
        .unwrap(),
    );
    record
}

#[actix::test]
async fn terminal_journal_cannot_reassign_a_receipt_to_another_caller_method_or_command() {
    let (store, lease) = active().await;
    let run = lease.run_id();
    let mut finish = transition("finish", vec![], 5);
    finish.next_status = Some(RunStatus::Succeeded);
    store.commit(&lease, finish).await.unwrap();
    let receipt = reply("host", false);
    store
        .terminal_receipt(run, receipt.clone(), 7)
        .await
        .unwrap();
    let events = store.journal(run, 0, 8).await.unwrap();
    let (last, prefix) = events.split_last().unwrap();
    let limits = &Limits::default();
    let replay = |event: &JournalEntry| {
        let mut state = ReplayState::begin(&prefix[0], limits)?;
        for item in &prefix[1..] {
            state.apply(item, limits)?;
        }
        state.apply(event, limits)?;
        Ok::<_, StoreError>(state)
    };
    let state = replay(last).unwrap();
    assert_eq!(state.header(), &store.run_header(run).await.unwrap());
    assert_eq!(state.record(&receipt.key).unwrap().payload, receipt.payload);
    let mut changed = vec![last.clone(); 5];
    changed[0].actor = "other".into();
    changed[1].causation = "other".into();
    changed[2].command_id = Some("other".into());
    changed[3].event = JournalEvent::ArtifactExpired;
    changed[4].command_id = None;
    for event in changed {
        assert!(matches!(replay(&event), Err(StoreError::Corrupt)));
    }
}

#[actix::test]
async fn terminal_receipts_publish_once_without_reopening_or_changing_the_outcome() {
    let (store, lease) = active().await;
    terminal(&store, &lease).await;
    assert_eq!(counts(&store).await, (1, 4, 4));
    let (store, lease) = resident().await;
    terminal(&store, &lease).await;
    assert_eq!(
        store
            .partition()
            .unwrap()
            .unwrap()
            .storage
            .authority()
            .watermark()
            .await
            .unwrap(),
        (4, 4)
    );
}

async fn terminal(store: &Store, lease: &RunLease) {
    let run = lease.run_id();
    let original = reply("host", false);
    let submit = |record, now| store.terminal_receipt(run, record, now);
    assert_eq!(submit(original.clone(), 1).await, Err(StoreError::Conflict));
    let mut finish = transition("finish", vec![], 5);
    finish.next_status = Some(RunStatus::Succeeded);
    store.commit(lease, finish).await.unwrap();
    let before = store.run_header(run).await.unwrap();
    let mut bad = vec![original.clone(); 5];
    bad[0].key.family = RecordFamily::Wait;
    bad[1].final_record = false;
    bad[2].expected_revision = Some(1);
    bad[3].payload = Value::Null;
    bad[4].payload = Value::Map(cbor::Map::try_from_entries([]).unwrap());
    for record in bad {
        assert_eq!(submit(record, 7).await, Err(StoreError::Invalid));
    }
    assert_eq!(store.run_header(run).await.unwrap(), before);
    assert_eq!(
        submit(original.clone(), 2).await.unwrap(),
        Value::Bool(false)
    );
    let after = store.run_header(run).await.unwrap();
    assert_eq!(after.status, RunStatus::Succeeded);
    assert_eq!(after.last_time_ms, before.last_time_ms);
    assert_eq!(after.sequence, before.sequence + 1);
    assert_eq!(submit(original, 8).await.unwrap(), Value::Bool(false));
    for altered in [reply("other", false), reply("host", true)] {
        assert_eq!(
            submit(altered, 9).await,
            Err(StoreError::IdempotencyConflict)
        );
    }
    assert_eq!(store.run_header(run).await.unwrap(), after);
    let events = store.journal(run, before.sequence, 8).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, JournalEvent::TerminalReceipt);
    assert_eq!(events[0].actor, "host");
}

#[tokio::test]
async fn portable_batch_checks_private_revisions_and_retains_each_logical_receipt() {
    let (store, lease) = resident().await;
    let run = lease.run_id();
    let submit = |steps, sequence, deadline| {
        store.commit_pure_batch(
            &lease,
            PureBatch {
                steps,
                sequence,
                deadline,
                observed: 7,
                blobs: vec![],
            },
        )
    };
    let a = transition("a", vec![write("key", None, false, 1)], 1);
    let next = |command, rev| transition(command, vec![write("key", rev, true, 2)], 2);
    let b = next("b", Some(1));
    assert_eq!(submit(steps(1), 1, 20).await, Err(StoreError::Conflict));
    assert_eq!(
        submit(steps(1), 2, 7).await,
        Err(StoreError::Deadline(FailureCode::Timeout))
    );
    for (step, error) in [
        (a.clone(), StoreError::Conflict),
        (next("a", Some(1)), StoreError::IdempotencyConflict),
        (next("b", None), StoreError::Conflict),
    ] {
        assert_eq!(submit(vec![a.clone(), step], 2, 20).await, Err(error));
    }
    assert_eq!(store.run_header(run).await.unwrap().sequence, 2);
    assert_eq!(submit(vec![a.clone(), b.clone()], 2, 20).await.unwrap(), 4);
    assert_eq!(store.journal(run, 2, 8).await.unwrap().len(), 2);
    assert_eq!(store.journal_until(run, 2, 3, 8).await.unwrap().len(), 1);
    assert!(store.journal(run, 4, 1).await.unwrap().is_empty());
    assert_eq!(store.commit(&lease, a.clone()).await.unwrap().sequence, 3);
    assert_eq!(store.commit(&lease, b).await.unwrap().sequence, 4);
    assert_eq!(submit(vec![a], 4, 20).await, Err(StoreError::Conflict));
    reject_after_batch(&store, &lease).await;
}

async fn reject_after_batch(store: &Store, lease: &RunLease) {
    let next = |command, rev| transition(command, vec![write("key", rev, true, 2)], 2);
    assert_eq!(
        store.commit(lease, next("c", Some(2))).await,
        Err(StoreError::Terminal)
    );
    assert_eq!(
        store.commit(lease, next("a", None)).await,
        Err(StoreError::IdempotencyConflict)
    );
    assert_eq!(
        store
            .commit(
                lease,
                transition("c", vec![write("new", Some(1), true, 1)], 1)
            )
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .commit_execution(lease, steps(1).remove(0), Some(3), vec![], None)
            .await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        store
            .partition()
            .unwrap()
            .unwrap()
            .storage
            .authority()
            .watermark()
            .await
            .unwrap(),
        (3, 3)
    );
}

fn steps(count: usize) -> Vec<Transition> {
    (0..count)
        .map(|i| {
            let id = format!("step{i}");
            transition(&id, vec![write(&id, None, true, i as i64)], 1 + i as i64)
        })
        .collect()
}

#[actix::test]
async fn pure_batches_reject_control_changes_and_stale_or_expired_snapshots_atomically() {
    let (store, lease) = active().await;
    let run = lease.run_id();
    let before = store.run_header(run).await.unwrap();
    let seq = before.sequence;
    let submit = |steps, sequence, deadline| {
        store.commit_pure_batch(
            &lease,
            PureBatch {
                steps,
                sequence,
                deadline,
                observed: 0,
                blobs: vec![],
            },
        )
    };
    let mut terminal = steps(2);
    terminal[1].next_status = Some(RunStatus::Failed);
    let mut replacement = steps(2);
    replacement[1].root = Some(RootReplacement {
        fingerprint: before.fingerprint,
        root_scope: before.root_scope,
    });
    for batch in [steps(0), steps(9), terminal, replacement] {
        assert_eq!(submit(batch, seq, 20).await, Err(StoreError::Invalid));
    }
    assert_eq!(
        submit(steps(1), seq - 1, 20).await,
        Err(StoreError::Conflict)
    );
    assert_eq!(
        submit(steps(8), seq, 8).await,
        Err(StoreError::Deadline(FailureCode::Timeout))
    );
    let mut duplicate = steps(7);
    duplicate.push(duplicate[0].clone());
    assert_eq!(submit(duplicate, seq, 9).await, Err(StoreError::Conflict));
    assert_eq!(store.run_header(run).await.unwrap(), before);
    assert_eq!(counts(&store).await, (1, 2, 2));
    assert_eq!(submit(steps(8), seq, 9).await.unwrap(), seq + 8);
    let after = store.run_header(run).await.unwrap();
    assert_eq!(after.last_time_ms, 8);
    assert_eq!(after.sequence, seq + 8);
    assert_eq!(after.status, before.status);
    assert_eq!(store.journal(run, seq, 10).await.unwrap().len(), 8);
    let pending = store.pending_outbox(16).await.unwrap();
    let sequences: Vec<_> = pending.iter().map(|n| n.sequence).collect();
    assert_eq!(sequences, (1..=seq + 8).collect::<Vec<_>>());
}

#[actix::test]
async fn conflicting_checkpoint_bytes_abort_the_whole_decision_before_retry() {
    let (store, lease) = active().await;
    let run = lease.run_id();
    let before = store.run_header(run).await.unwrap();
    let mut proposed = steps(1).remove(0);
    proposed.writes.push(write("later", None, true, 17));
    proposed.expected_fingerprint = Some(Digest::from_bytes([2; 32]));
    assert_eq!(
        store.commit(&lease, proposed.clone()).await,
        Err(StoreError::Conflict)
    );
    proposed.expected_fingerprint = Some(before.fingerprint);
    let bytes = cbor::encode(&Value::Integer(17), &Limits::default()).unwrap();
    let key = htlk_executable::digest::hash_bytes(&bytes).to_string();
    let corrupt = key.clone();
    store
        .connection
        .call(move |db| -> Result<_, StoreError> {
            db.execute(
                "INSERT INTO checkpoint_payloads(payload_digest,payload) VALUES(?1,?2)",
                params![corrupt, vec![0u8]],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        store.commit(&lease, proposed.clone()).await,
        Err(StoreError::Corrupt)
    );
    assert_eq!(store.run_header(run).await.unwrap(), before);
    assert_eq!(
        store.record(run, &proposed.writes[0].key).await,
        Err(StoreError::Missing)
    );
    store
        .connection
        .call(move |db| -> Result<_, StoreError> {
            db.execute(
                "UPDATE checkpoint_payloads SET payload=?2 WHERE payload_digest=?1",
                params![key, bytes],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let receipt = store.commit(&lease, proposed.clone()).await.unwrap();
    assert_eq!(receipt.sequence, before.sequence + 1);
    for record in proposed.writes {
        assert_eq!(
            store.record(run, &record.key).await.unwrap().payload,
            record.payload
        );
    }
}
