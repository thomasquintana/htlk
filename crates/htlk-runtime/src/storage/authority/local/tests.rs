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
