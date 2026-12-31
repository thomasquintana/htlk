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
