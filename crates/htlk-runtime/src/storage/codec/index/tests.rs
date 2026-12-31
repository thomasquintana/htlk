use super::*;
use crate::{
    identity::RunId,
    storage::{MemoryBlobs, codec::Manifest},
    store::JournalEntry,
};
use htlk_executable::digest::hash_bytes;
use std::sync::Arc;

#[tokio::test]
async fn replacing_an_owner_projection_preserves_older_pins_and_bounded_continuations() {
    let limits = Limits::default();
    let stream = Stream {
        namespace: "ns".into(),
        run: RunId::new("owner".into(), &limits).unwrap(),
    };
    let store = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 4096).unwrap();
    let index = Index::new(&stream, &store, &limits, 3, 16).unwrap();
    let mut root = None;
    for id in ["01", "02", "03", "05", "07", "09", "10", "11", "12", "13"] {
        root = Some(
            index
                .project(root, "owner", id, hash_bytes(id.as_bytes()))
                .await
                .unwrap(),
        );
    }
    let original = root.unwrap();
    let current = index
        .project(root, "owner", "07", hash_bytes(b"changed"))
        .await
        .unwrap();
    let page = index
        .evidence(current, "owner", "04", "10", 3)
        .await
        .unwrap();
    assert_eq!(
        page,
        vec![
            ("05".into(), hash_bytes(b"05")),
            ("07".into(), hash_bytes(b"changed")),
            ("09".into(), hash_bytes(b"09"))
        ]
    );
    assert_eq!(
        index
            .evidence(original, "owner", "07", "07", 3)
            .await
            .unwrap(),
        vec![("07".into(), hash_bytes(b"07"))]
    );
    assert!(
        index
            .evidence(current, "owner", "14", "99", 3)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        index
            .evidence(current, "owner", "01", "13", 11)
            .await
            .unwrap()
            .len(),
        10
    );
    assert_eq!(
        index
            .evidence(current, "owner", "12", "99", 4)
            .await
            .unwrap(),
        [
            ("12".into(), hash_bytes(b"12")),
            ("13".into(), hash_bytes(b"13"))
        ]
    );
    assert!(
        index
            .evidence(current, "owner", "04", "04", 1)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn coincident_identifiers_are_disjoint_across_record_versions_and_index_domains() {
    let limits = Limits::default();
    let stream = Stream {
        namespace: "ns".into(),
        run: RunId::new("r".into(), &limits).unwrap(),
    };
    let store = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 4096).unwrap();
    let index = Index::new(&stream, &store, &limits, 2, 16).unwrap();
    let key = RecordKey {
        family: RecordFamily::Scope,
        id: "1".into(),
    };
    let keys = || {
        [
            IndexKey::Record(&key, 1),
            IndexKey::Record(&key, 2),
            IndexKey::Artifact("1"),
            IndexKey::Evidence("late", "1"),
            IndexKey::Evidence("mcp", "1"),
            IndexKey::Origin(hash_bytes(b"1")),
            IndexKey::Checkpoint(1),
            IndexKey::Journal(1),
        ]
    };
    let mut root = None;
    for (n, k) in keys().into_iter().enumerate() {
        root = Some(
            index
                .insert(root, k, hash_bytes(&n.to_be_bytes()))
                .await
                .unwrap(),
        );
    }
    let root = root.unwrap();
    for (n, k) in keys().into_iter().enumerate() {
        assert_eq!(
            index.get(root, k).await.unwrap(),
            Some(hash_bytes(&n.to_be_bytes()))
        );
    }
    assert!(index.get(root, IndexKey::Record(&key, 0)).await.is_err());
    assert!(index.get(root, IndexKey::Checkpoint(-1)).await.is_err());
    assert_eq!(
        index.get(root, IndexKey::Record(&key, 3)).await.unwrap(),
        None
    );
}

#[tokio::test]
async fn immutable_splits_preserve_old_roots_and_skip_unselected_pages() {
    let limits = Limits::default();
    let stream = Stream {
        namespace: "ns".into(),
        run: RunId::new("r".into(), &limits).unwrap(),
    };
    let store = Blobs::new("ns", Arc::new(MemoryBlobs::default()), 4096).unwrap();
    let index = Index::new(&stream, &store, &limits, 3, 10).unwrap();
    let target = |n: i64| hash_bytes(&n.to_be_bytes());
    let first = index
        .insert(None, IndexKey::Journal(1), target(1))
        .await
        .unwrap();
    let mut root = first;
    for n in (2..=60).rev() {
        root = index
            .insert(Some(root), IndexKey::Journal(n), target(n))
            .await
            .unwrap();
    }
    for n in 1..=60 {
        assert_eq!(
            index.get(root, IndexKey::Journal(n)).await.unwrap(),
            Some(target(n))
        );
    }
    assert!(
        index
            .get(first, IndexKey::Journal(2))
            .await
            .unwrap()
            .is_none()
    );
    assert!(index.get(first, IndexKey::Journal(-1)).await.is_err());
    assert!(
        index
            .insert(Some(root), IndexKey::Journal(2), target(1))
            .await
            .is_err()
    );
    assert_eq!(
        index
            .insert(Some(root), IndexKey::Journal(1), target(1))
            .await
            .unwrap(),
        root
    );
    let (_, mut path) = index
        .path(root, &IndexKey::Journal(1).encode(&limits).unwrap())
        .await
        .unwrap();
    let (page, _) = path.pop().unwrap();
    store.remove(page.slots[0].1).await.unwrap();
    assert!(index.get(root, IndexKey::Journal(1)).await.is_err());
    assert_eq!(
        index.get(root, IndexKey::Journal(60)).await.unwrap(),
        Some(target(60))
    );
}

#[test]
fn manifest_matches_exact_replay_boundary() {
    use crate::store::{JournalEvent, ReplayState};
    let limits = Limits::default();
    let run = RunId::new("r".into(), &limits).unwrap();
    let id = hash_bytes(b"graph");
    let root = hash_bytes(b"scope");
    let segment = hash_bytes(b"segment");
    let entry = JournalEntry {
        run_id: run.clone(),
        sequence: 1,
        event: JournalEvent::RunCreated,
        record_version: "0.1",
        actor: "owner".into(),
        causation: "initial".into(),
        command_id: None,
        timestamp_ms: 1,
        payload: Array(vec![reference(Some(id)), reference(Some(root))]),
    };
    let replay = ReplayState::begin(&entry, &limits).unwrap();
    let stream = Stream {
        namespace: "ns".into(),
        run,
    };
    let mut manifest = Manifest {
        stream: stream.clone(),
        generation: 1,
        previous: None,
        fingerprint: id,
        root: replay.header().root_scope,
        status: replay.header().status,
        through: 1,
        timestamp_ms: 1,
        segment,
        checkpoint: None,
        index: hash_bytes(b"index"),
    };
    let data = manifest.encode(&limits).unwrap();
    assert_eq!(Manifest::decode(&stream, &data, &limits).unwrap(), manifest);
    manifest.verify(replay.header(), segment).unwrap();
    terminal_states(&manifest, &replay);
    let other = Manifest {
        fingerprint: hash_bytes(b"other"),
        ..manifest.clone()
    };
    assert!(other.verify(replay.header(), segment).is_err());
    for change in [
        |m: &mut Manifest| m.through = 0,
        |m: &mut Manifest| m.timestamp_ms = -1,
        |m: &mut Manifest| m.stream.namespace = "../other".into(),
    ] {
        let mut bad = manifest.clone();
        change(&mut bad);
        assert!(bad.encode(&limits).is_err());
    }
    assert!(manifest.verify(replay.header(), root).is_err());
    manifest.through = 2;
    assert!(manifest.verify(replay.header(), segment).is_err());
    manifest.generation = 2;
    assert!(manifest.encode(&limits).is_err());
}

fn terminal_states(manifest: &Manifest, replay: &crate::store::ReplayState) {
    let limits = Limits::default();
    for status in [
        crate::records::RunStatus::Succeeded,
        crate::records::RunStatus::Failed,
        crate::records::RunStatus::Cancelled,
    ] {
        let end = Manifest {
            status,
            ..manifest.clone()
        };
        assert_eq!(
            Manifest::decode(&manifest.stream, &end.encode(&limits).unwrap(), &limits).unwrap(),
            end
        );
        assert!(end.verify(replay.header(), manifest.segment).is_err());
    }
}

#[test]
fn unknown_index_domains_cannot_alias_known_key_shapes() {
    let graph = reference(Some(hash_bytes(b"graph")));
    for key in [
        vec![text("future"), text("id")],
        vec![text("future"), graph],
        vec![text("future"), text("domain"), text("id")],
        vec![text("future"), text("observation"), text("id"), Integer(1)],
    ] {
        assert!(validate(&key).is_err());
    }
}

#[tokio::test]
async fn child_maximum_lower_separator_depth_and_slot_uniqueness_are_independent() {
    let limits = Limits::default();
    let stream = Stream {
        namespace: "test".into(),
        run: RunId::new("r".into(), &limits).unwrap(),
    };
    let blobs = Blobs::new("test", Arc::new(MemoryBlobs::default()), 4096).unwrap();
    let index = Index::new(&stream, &blobs, &limits, 3, 3).unwrap();
    let slot = |n| {
        (
            IndexKey::Journal(n).encode(&limits).unwrap(),
            hash_bytes(&n.to_be_bytes()),
        )
    };
    let leaf = index.write(0, &[slot(2), slot(3)]).await.unwrap().1;
    let get = async |level, low, high| {
        let root = index
            .write(level, &[slot(low), (slot(high).0, leaf)])
            .await
            .unwrap()
            .1;
        index.get(root, IndexKey::Journal(3)).await
    };
    assert_eq!(get(1, 1, 3).await.unwrap(), Some(slot(3).1));
    for (level, low, high) in [(2, 1, 3), (1, 2, 3), (1, 1, 4)] {
        assert_eq!(get(level, low, high).await, Err(StoreError::Corrupt));
    }
    let duplicate = index.write(0, &[slot(2), slot(2)]).await.unwrap().1;
    assert_eq!(
        index.get(duplicate, IndexKey::Journal(2)).await,
        Err(StoreError::Corrupt)
    );
    let shallow = Index::new(&stream, &blobs, &limits, 2, 1).unwrap();
    let branch = index.write(1, &[(slot(3).0, leaf)]).await.unwrap().1;
    assert_eq!(
        shallow.get(branch, IndexKey::Journal(2)).await,
        Err(StoreError::Corrupt)
    );
    assert_eq!(
        shallow
            .insert(Some(leaf), IndexKey::Journal(4), slot(4).1)
            .await,
        Err(StoreError::Corrupt)
    );
}
