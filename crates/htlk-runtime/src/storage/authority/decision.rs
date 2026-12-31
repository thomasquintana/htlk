//! Pure arbitration over the locked read set and a trusted time observation.
use super::{
    Change, Commit, CoordinatorClock, Domain, Head, Lease, Ownership, Publication, Receipt,
    Request, Result, StoreError, View,
};
use std::{collections::BTreeMap, time::Instant};

pub(super) fn reconcile(receipt: Option<Receipt>, request: Request) -> Result<Option<Receipt>> {
    if receipt.is_some_and(|r| r.request != request) {
        return Err(StoreError::IdempotencyConflict);
    }
    Ok(receipt)
}

pub(super) fn prepare(
    view: &View,
    proposal: &Publication,
    clock: &dyn CoordinatorClock,
) -> Result<Commit> {
    let request = proposal.request;
    if let Some(receipt) = reconcile(view.receipts.get(&request.id).copied(), request)? {
        return Ok(Commit {
            receipt,
            heads: BTreeMap::new(),
        });
    }
    let time_ms = checked_time(view, proposal, clock)?;
    let heads = validate_heads(view, proposal, time_ms)?;
    let serial = increment(view.clock.serial)?;
    let position = if heads.keys().any(|key| key.domain == Domain::Run) {
        increment(view.clock.position)?
    } else {
        view.clock.position
    };
    Ok(Commit {
        receipt: Receipt {
            request,
            serial,
            position,
            time_ms,
        },
        heads,
    })
}

fn validate_heads(
    view: &View,
    proposal: &Publication,
    time_ms: i64,
) -> Result<BTreeMap<super::Key, Head>> {
    let mut heads = BTreeMap::new();
    for (key, change) in &proposal.changes {
        let change = expected_change(view, key, *change)?;
        match change.ownership {
            Ownership::Verify(lease) => verify(key.domain, &change, lease, time_ms)?,
            Ownership::Staged if key.domain == Domain::Object => continue,
            _ => {
                validate_wake(&change, proposal.observed_ms)?;
                heads.insert(*key, next(&change, time_ms)?);
            },
        }
    }
    (!heads.is_empty())
        .then_some(heads)
        .ok_or(StoreError::Invalid)
}

fn verify(domain: Domain, change: &Change, lease: Lease, time_ms: i64) -> Result<()> {
    let current = change.expected.ok_or(StoreError::Missing)?;
    if domain != Domain::Run || change.object != current.object {
        return Err(StoreError::Invalid);
    }
    held(&current, lease, time_ms)
}

fn expected_change(view: &View, key: &super::Key, mut change: Change) -> Result<Change> {
    // A full serial comparison covers every slot in the bounded reservation
    // page. Carry forward the exact locked predecessor without N round trips.
    if let Ownership::Collect(serial) = change.ownership {
        if key.domain != Domain::Object || serial != view.clock.serial {
            return Err(StoreError::Conflict);
        }
        change.expected = view.heads.get(key).copied();
    }
    if view.heads.get(key) != change.expected.as_ref() {
        return Err(StoreError::Conflict);
    }
    if let Ownership::Expire(position) = change.ownership
        && (key.domain != Domain::Reference || position != view.clock.position)
    {
        return Err(StoreError::Conflict);
    }
    Ok(change)
}

fn validate_wake(change: &Change, observed: i64) -> Result<()> {
    if matches!(change.ownership,Ownership::Park(_,wake) if wake<observed) {
        return Err(StoreError::Fenced);
    }
    Ok(())
}

fn increment(n: i64) -> Result<i64> {
    n.checked_add(1).ok_or(StoreError::Invalid)
}

fn checked_time(view: &View, proposal: &Publication, clock: &dyn CoordinatorClock) -> Result<i64> {
    let observed = clock.now_ms().map_err(|_| StoreError::Closed)?;
    let now = observed.max(view.clock.time_ms);
    if observed < 0 || proposal.observed_ms > now {
        return Err(StoreError::Invalid);
    }
    if proposal.deadline_ms.is_some_and(|deadline| now >= deadline)
        || proposal
            .processing
            .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(StoreError::Fenced);
    }
    Ok(now)
}

fn held(head: &Head, lease: Lease, now: i64) -> Result<()> {
    if head.owner != Some(lease.owner) || head.fence != lease.fence || now >= head.eligible_ms {
        return Err(StoreError::Fenced);
    }
    Ok(())
}

fn next(change: &Change, now: i64) -> Result<Head> {
    let mut head = change.expected.unwrap_or(Head {
        generation: 0,
        object: change.object,
        fence: 0,
        owner: None,
        eligible_ms: 0,
    });
    head.generation = increment(head.generation)?;
    head.object = change.object;
    match change.ownership {
        Ownership::Unowned | Ownership::Expire(_) | Ownership::Collect(_)
            if head.owner.is_none() => {},
        Ownership::TerminalEvidence if change.expected.is_some() => {},
        Ownership::Acquire { owner, until_ms } if now >= head.eligible_ms => {
            acquire(&mut head, owner, until_ms, now)?
        },
        ownership => update_lease(&mut head, ownership, now)?,
    }
    Ok(head)
}

fn acquire(head: &mut Head, owner: super::Digest, until: i64, now: i64) -> Result<()> {
    if until <= now {
        return Err(StoreError::Fenced);
    }
    head.fence = increment(head.fence)?;
    head.owner = Some(owner);
    head.eligible_ms = until;
    Ok(())
}

fn update_lease(head: &mut Head, ownership: Ownership, now: i64) -> Result<()> {
    match ownership {
        Ownership::Wake { owner, until_ms } if head.owner.is_none() && head.eligible_ms > 0 => {
            acquire(head, owner, until_ms, now)
        },
        Ownership::Held(lease) => held(head, lease, now),
        Ownership::Park(lease, wake) => {
            held(head, lease, now)?;
            head.owner = None;
            head.eligible_ms = wake;
            Ok(())
        },
        Ownership::Renew(lease, expiry) if expiry >= head.eligible_ms => {
            held(head, lease, now)?;
            head.eligible_ms = expiry;
            Ok(())
        },
        _ => Err(StoreError::Fenced),
    }
}
