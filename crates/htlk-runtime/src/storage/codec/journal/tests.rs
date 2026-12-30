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
