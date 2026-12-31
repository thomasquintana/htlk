//! Independent, deterministic checks over the exact immutable predecessor.
//! The authority rechecks that predecessor and all time-dependent predicates.
use super::{Batch, Head, Ownership, PublicationWindow, Result, require};
use crate::{
    storage::{
        authority::Lease,
        codec::{fields, list, number, positive, string},
    },
    store::{JournalEntry, JournalEvent, RecordFamily, RecordKey, ReplayState, StoreError},
};
use htlk_executable::{
    cbor::{Limits, Value},
    digest::{Digest, hash_bytes},
};

pub(super) struct Validation {
    pub state: ReplayState,
    pub ownership: Ownership,
    pub window: PublicationWindow,
}

impl Validation {
    pub fn apply(
        mut state: Option<ReplayState>,
        batch: &Batch,
        limits: &Limits,
        mut window: PublicationWindow,
        claim_start: bool,
    ) -> Result<Self> {
        let ownership = ownership(batch, claim_start)?;
        for entry in &batch.entries {
            match &mut state {
                Some(current) => current.apply(entry, limits)?,
                None => state = Some(ReplayState::begin(entry, limits)?),
            }
            window.check_entry(entry)?;
        }
        Ok(Self {
            state: state.ok_or(StoreError::Invalid)?,
            ownership,
            window,
        })
    }
}

pub(super) fn owner(name: &str) -> Digest {
    hash_bytes(name.as_bytes())
}

pub(super) fn verify_owner(head: Head, state: &ReplayState) -> Result<()> {
    let header = state.header();
    require(header.owner.as_deref().map(owner) == head.owner && header.fence == head.fence)?;
    require(state.eligible_at_ms() == head.eligible_ms)
}

fn ownership(batch: &Batch, claim_start: bool) -> Result<Ownership> {
    use JournalEvent::*;
    let first = batch.entries.first().ok_or(StoreError::Invalid)?;
    match first.event {
        RunCreated => initial(&batch.entries[1..], claim_start),
        RunInitialized => Err(StoreError::Invalid),
        TerminalReceipt | ArtifactExpired => {
            require(batch.entries.len() == 1)?;
            Ok(Ownership::TerminalEvidence)
        },
        RecordsCommitted => held_batch(batch),
        _ => {
            require(batch.entries.len() == 1)?;
            claim(first)
        },
    }
}

fn initial(entries: &[JournalEntry], claim_start: bool) -> Result<Ownership> {
    use JournalEvent::*;
    match entries {
        [] => Ok(Ownership::Unowned),
        [init] if init.event == RunInitialized => Ok(Ownership::Unowned),
        [init, acquired] if claim_start => {
            require(init.event == RunInitialized && acquired.event == OwnershipAcquired)?;
            require(
                acquired.timestamp_ms == init.timestamp_ms && acquired.causation == "ownership",
            )?;
            claim(acquired)
        },
        _ => Err(StoreError::Invalid),
    }
}

fn claim(event: &JournalEntry) -> Result<Ownership> {
    let [name, fence, time] = fields(&event.payload)?;
    let lease = Lease {
        owner: owner(string(name)?),
        fence: positive(fence)?,
    };
    let time = number(time)?;
    Ok(match event.event {
        JournalEvent::OwnershipAcquired => Ownership::Acquire {
            owner: lease.owner,
            until_ms: time,
        },
        JournalEvent::OwnershipParked => Ownership::Park(lease, time),
        _ => Ownership::Renew(lease, time),
    })
}

pub(super) fn waking(expected: Option<Head>, claim: Ownership) -> Ownership {
    match claim {
        Ownership::Acquire { owner, until_ms }
            if expected.is_some_and(|h| h.owner.is_none() && h.eligible_ms > 0) =>
        {
            Ownership::Wake { owner, until_ms }
        },
        other => other,
    }
}

fn held_batch(batch: &Batch) -> Result<Ownership> {
    require(
        batch
            .entries
            .iter()
            .all(|entry| entry.event == JournalEvent::RecordsCommitted),
    )?;
    let [name, fence, _] = fields(&batch.entries[0].payload)?;
    Ok(Ownership::Held(Lease {
        owner: owner(string(name)?),
        fence: positive(fence)?,
    }))
}

pub(super) fn replaces_root(batch: &Batch) -> Result<bool> {
    for entry in &batch.entries {
        if entry.event == JournalEvent::RecordsCommitted {
            let body = &fields::<3>(&entry.payload)?[2];
            if !matches!(fields::<4>(body)?[2], Value::Null) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn writes(entry: &JournalEntry) -> Result<&[Value]> {
    use JournalEvent::*;
    let body = match entry.event {
        RunInitialized => &fields::<2>(&entry.payload)?[0],
        RecordsCommitted => &fields::<3>(&entry.payload)?[2],
        TerminalReceipt | ArtifactExpired => &entry.payload,
        _ => return Ok(&[]),
    };
    list(&fields::<4>(body)?[0])
}

pub(super) fn record(write: &Value) -> Result<(RecordKey, i64, &Value)> {
    let [family, id, previous, _, payload] = fields(write)?;
    let key = RecordKey {
        family: RecordFamily::parse(string(family)?)?,
        id: string(id)?.to_owned(),
    };
    let revision = match previous {
        Value::Null => 1,
        _ => positive(previous)?
            .checked_add(1)
            .ok_or(StoreError::Invalid)?,
    };
    Ok((key, revision, payload))
}

impl PublicationWindow {
    fn check_entry(&mut self, entry: &JournalEntry) -> Result<()> {
        for write in writes(entry)? {
            let (key, _, _) = record(write)?;
            if key.family == RecordFamily::Tombstone {
                require(entry.event == JournalEvent::ArtifactExpired)?;
            }
            self.constrain(write)?;
        }
        Ok(())
    }

    fn constrain(&mut self, write: &Value) -> Result<()> {
        let (key, _, value) = record(write)?;
        let Value::Map(map) = value else {
            return if key.family == RecordFamily::Wait {
                Err(StoreError::Invalid)
            } else {
                Ok(())
            };
        };
        let deadline = match key.family {
            RecordFamily::Invocation | RecordFamily::Scope
                if map.get("status") == Some(&Value::Text("succeeded".into())) =>
            {
                map.get("deadline_ms").filter(|v| !matches!(v, Value::Null))
            },
            RecordFamily::Wait if map.get("state") == Some(&Value::Text("accepted".into())) => {
                Some(map.get("expires_at").ok_or(StoreError::Invalid)?)
            },
            _ => None,
        };
        if let Some(deadline) = deadline {
            let expiry = number(deadline)?;
            self.deadline_ms = Some(expiry.min(self.deadline_ms.unwrap_or(i64::MAX)));
        }
        Ok(())
    }
}
