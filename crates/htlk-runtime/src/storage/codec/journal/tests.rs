use super::*;
use crate::identity::RunId;
use htlk_executable::digest::hash_bytes;

fn creation() -> Segment {
    let run = RunId::new("r".into(), &Limits::default()).unwrap();
    Segment {
        stream: Stream {
            namespace: "ns".into(),
            run: run.clone(),
        },
        previous: None,
        batches: vec![Batch {
            id: "b".into(),
            entries: vec![JournalEntry {
                run_id: run,
                sequence: 1,
                event: JournalEvent::RunCreated,
                record_version: "0.1",
                actor: "a".into(),
                timestamp_ms: 0,
                causation: "call".into(),
                command_id: None,
                payload: Array(vec![
                    reference(Some(Digest::from_bytes([0; 32]))),
                    reference(Some(Digest::from_bytes([17; 32]))),
                ]),
            }],
        }],
    }
}

#[tokio::test]
async fn snapshot_only_restores_at_committed_batch_end() {
    use crate::storage::{
        Blobs, MemoryBlobs,
        codec::{Checkpoint, Dependencies, Manifest},
    };
    use std::sync::Arc;
    let limits = Limits::default();
    let blobs = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 4096).unwrap();
    let mut segment = creation();
    let initial = &segment.batches[0].entries[0];
    let state = ReplayState::begin(initial, &limits).unwrap();
    let mut claim = initial.clone();
    claim.sequence = 2;
    claim.event = JournalEvent::OwnershipAcquired;
    claim.causation = "ownership".into();
    claim.payload = Array(vec![text("a"), Integer(1), Integer(10)]);
    segment.batches.push(Batch {
        id: "next".into(),
        entries: vec![claim],
    });
    let id = blobs.put(segment.encode(&limits).unwrap()).await.unwrap();
    let codec = Checkpoint::new(&segment.stream, &blobs, &limits, 4, 10).unwrap();
    let mut deps = Dependencies::default();
    deps.origins
        .insert(state.header().fingerprint, hash_bytes(b"origin"));
    let mut head = Manifest {
        stream: segment.stream.clone(),
        generation: 1,
        previous: None,
        fingerprint: state.header().fingerprint,
        root: state.header().root_scope,
        status: state.header().status,
        timestamp_ms: 0,
        through: 2,
        segment: id,
        checkpoint: None,
        index: id,
    };
    let full = codec.replay(&head, 1).await.unwrap();
    head.checkpoint = Some(codec.write(&full, id, &deps).await.unwrap());
    assert_eq!(
        codec.replay(&head, 1).await.unwrap().header(),
        full.header()
    );
    let mut wrong_time = segment.clone();
    wrong_time.batches[1].entries[0].timestamp_ms = 1;
    head.segment = blobs
        .put(wrong_time.encode(&limits).unwrap())
        .await
        .unwrap();
    head.checkpoint = Some(codec.write(&full, head.segment, &deps).await.unwrap());
    assert!(codec.replay(&head, 1).await.is_err());
    head.segment = id;
    head.checkpoint = Some(codec.write(&state, id, &deps).await.unwrap());
    let tail = codec.replay(&head, 1).await.unwrap();
    assert_eq!(tail.header(), full.header());
    assert_eq!(tail.eligible_at_ms(), 10);
    assert!(codec.replay(&head, 0).await.is_err());
    let next = segment.batches.pop().unwrap();
    segment.batches[0].entries.extend(next.entries);
    head.segment = blobs.put(segment.encode(&limits).unwrap()).await.unwrap();
    head.checkpoint = Some(codec.write(&state, head.segment, &deps).await.unwrap());
    assert!(codec.replay(&head, 1).await.is_err());
}

#[test]
fn independent_creation_vector_and_invalid_framing() {
    let segment = creation();
    let limits = Limits::default();
    let data = segment.encode(&limits).unwrap();
    assert_eq!(
        hash_bytes(&data).to_string(),
        "sha256:69a3c0fcad7562728f9221af572e7bdf021155ebbb4059975d34770b8965040e"
    );
    let decode = |data: &[u8]| Segment::decode(&segment.stream, None, data, &limits);
    assert_eq!(decode(&data).unwrap(), segment);
    for i in 0..data.len() {
        assert!(decode(&data[..i]).is_err());
    }
    let Array(values) = cbor::decode(&data, &limits).unwrap() else {
        unreachable!()
    };
    for (i, value) in values.iter().enumerate() {
        let mut invalid = values.clone();
        invalid[i] = if value == &Value::Null {
            Integer(0)
        } else {
            Value::Null
        };
        assert!(decode(&cbor::encode(&Array(invalid), &limits).unwrap()).is_err());
    }
}

#[test]
fn predecessor_sequence_time_and_batch_identity_are_checked() {
    let mut segment = creation();
    let limits = Limits::default();
    let previous = hash_bytes(&segment.encode(&limits).unwrap());
    segment.previous = Some(previous);
    let entry = &mut segment.batches[0].entries[0];
    entry.sequence = 2;
    entry.event = JournalEvent::OwnershipAcquired;
    entry.timestamp_ms = 3;
    entry.causation = "ownership".into();
    entry.payload = Array(vec![text("a"), Integer(1), Integer(10)]);
    let data = segment.encode(&limits).unwrap();
    let decode = |after| Segment::decode(&segment.stream, Some(after), &data, &limits);
    assert_eq!(decode((1, previous, 3)).unwrap(), segment);
    assert!(decode((1, previous, 4)).is_err());
    assert!(decode((2, previous, 3)).is_err());
    assert!(decode((1, hash_bytes(&data), 3)).is_err());
    segment.batches.push(segment.batches[0].clone());
    segment.batches[1].entries[0].sequence = 3;
    assert!(segment.encode(&limits).is_err());
    segment.batches[1].id = "c".into();
    segment.batches[1].entries[0].event = JournalEvent::OwnershipRenewed;
    assert!(segment.encode(&limits).is_ok());
}

#[test]
fn a_batch_cannot_skip_a_sequence_or_change_version_actor_time_or_run() {
    let limits = Limits::default();
    let mut segment = creation();
    let batch = &mut segment.batches[0];
    batch.entries[0].timestamp_ms = 5;
    let mut next = batch.entries[0].clone();
    next.event = JournalEvent::OwnershipAcquired;
    next.sequence = 2;
    next.payload = Array(vec![text("a"), Integer(1), Integer(10)]);
    batch.entries.push(next);
    assert_eq!(batch.check(&segment.stream, (0, 0), &limits), Ok((2, 5)));
    for change in [
        |b: &mut Batch| b.id.clear(),
        |b: &mut Batch| b.entries.clear(),
        |b: &mut Batch| b.entries[1].sequence = 3,
        |b: &mut Batch| b.entries[1].record_version = "unknown",
        |b: &mut Batch| b.entries[1].timestamp_ms = 4,
        |b: &mut Batch| b.entries[1].actor = "other".into(),
        |b: &mut Batch| {
            b.entries[1].run_id = RunId::new("foreign".into(), &Limits::default()).unwrap()
        },
        |b: &mut Batch| b.entries[1].command_id = Some("command".into()),
    ] {
        let mut bad = batch.clone();
        change(&mut bad);
        assert!(bad.check(&segment.stream, (0, 0), &limits).is_err());
    }
    batch.entries[0].sequence = 0;
    assert!(batch.bounds().is_err());
}

#[test]
fn immediate_eligibility_is_exclusive_to_parking_and_never_retroactive() {
    let limits = Limits::default();
    let mut s = creation();
    let mut e = s.batches[0].entries[0].clone();
    e.sequence = 2;
    e.timestamp_ms = 5;
    for (event, immediate) in [
        (JournalEvent::OwnershipAcquired, false),
        (JournalEvent::OwnershipRenewed, false),
        (JournalEvent::OwnershipParked, true),
    ] {
        e.event = event;
        for (time, valid) in [(-1, false), (4, false), (5, immediate), (6, true)] {
            e.payload = Array(vec![text("a"), Integer(1), Integer(time)]);
            s.batches[0].entries.truncate(1);
            s.batches[0].entries.push(e.clone());
            assert_eq!(s.encode(&limits).is_ok(), valid);
        }
    }
}

#[test]
fn event_specific_payloads_reject_foreign_receipts_and_duplicate_writes() {
    use Value::{Bool, Null};
    let limits = Limits::default();
    let mut s = creation();
    let mut e = s.batches[0].entries[0].clone();
    e.sequence = 2;
    let write = Array(vec![
        text("observation"),
        text("key"),
        Null,
        Bool(true),
        Null,
    ]);
    let body = |writes| Array(vec![Array(writes), Null, Null, Null]);
    let mut valid = |event, command: Option<&str>, payload| {
        e.event = event;
        e.command_id = command.map(String::from);
        e.payload = payload;
        s.batches[0].entries.truncate(1);
        s.batches[0].entries.push(e.clone());
        s.encode(&limits).is_ok()
    };
    let graph = reference(Some(hash_bytes(b"graph")));
    let init = |method| {
        Array(vec![
            body(vec![]),
            Array(vec![
                text("principal"),
                text(method),
                graph.clone(),
                text("claim"),
                graph.clone(),
                Integer(7),
            ]),
        ])
    };
    assert!(valid(JournalEvent::RunInitialized, None, init("start_run")));
    assert!(!valid(JournalEvent::RunInitialized, None, init("resume")));
    let decision = |writes| Array(vec![text("worker"), Integer(1), body(writes)]);
    assert!(valid(
        JournalEvent::RecordsCommitted,
        Some("ok"),
        decision(vec![write.clone()])
    ));
    assert!(!valid(
        JournalEvent::RecordsCommitted,
        None,
        decision(vec![])
    ));
    assert!(!valid(
        JournalEvent::RecordsCommitted,
        Some("bad"),
        decision(vec![write.clone(), write])
    ));
    assert!(!valid(
        JournalEvent::TerminalReceipt,
        Some("bad"),
        Array(vec![Array(vec![]), text("running"), Null, Null])
    ));
    assert!(!valid(JournalEvent::ArtifactExpired, None, Null));
}
