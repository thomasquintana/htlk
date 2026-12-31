//! Canonical, payload-free control log shared by authority adapters.
use super::{Commit, Domain, Head, Key, Receipt, Request, Result, StoreError};
use crate::storage::codec::{
    digest, fields, list, number, optional, positive, reference, require, string, text,
};
use htlk_executable::{
    cbor::{
        self, Limits, Value,
        Value::{Array, Integer},
    },
    digest::Digest,
};
use std::collections::BTreeMap;

pub(super) fn encode(ns: &str, prior: Option<Digest>, commit: &Commit) -> Result<Vec<u8>> {
    let receipt = commit.receipt;
    let changes = commit
        .heads
        .iter()
        .map(|(key, head)| {
            Array(vec![
                text(domain(key.domain)),
                reference(Some(key.id)),
                encode_head(*head),
            ])
        })
        .collect();
    let data = Array(vec![
        text("htlk.control"),
        text("0.1"),
        text(ns),
        reference(prior),
        Array(vec![
            reference(Some(receipt.request.id)),
            reference(Some(receipt.request.digest)),
            Integer(receipt.serial),
            Integer(receipt.position),
            Integer(receipt.time_ms),
        ]),
        Array(changes),
    ]);
    Ok(cbor::encode(&data, &Limits::default())?)
}

pub(super) fn decode(ns: &str, prior: Option<Digest>, bytes: &[u8]) -> Result<Commit> {
    let value = cbor::decode(bytes, &Limits::default())?;
    let [kind, version, name, prev, receipt, changes] = fields(&value)?;
    require(kind == &text("htlk.control") && version == &text("0.1") && name == &text(ns))?;
    require(prev == &reference(prior))?;
    Ok(Commit {
        receipt: decode_receipt(receipt)?,
        heads: decode_heads(changes)?,
    })
}

fn decode_receipt(value: &Value) -> Result<Receipt> {
    let [id, request, serial, position, time] = fields(value)?;
    Ok(Receipt {
        request: Request {
            id: digest(id)?,
            digest: digest(request)?,
        },
        serial: positive(serial)?,
        position: number(position)?,
        time_ms: number(time)?,
    })
}

fn decode_heads(value: &Value) -> Result<BTreeMap<Key, Head>> {
    let entries = list(value)?;
    require((1..=4096).contains(&entries.len()))?;
    let mut heads = BTreeMap::new();
    for entry in entries {
        let [kind, id, head] = fields(entry)?;
        let key = Key {
            domain: parse_domain(string(kind)?)?,
            id: digest(id)?,
        };
        require(heads.insert(key, decode_head(head)?).is_none())?;
    }
    Ok(heads)
}

pub(super) fn encode_head(head: Head) -> Value {
    Array(vec![
        Integer(head.generation),
        reference(Some(head.object)),
        Integer(head.fence),
        reference(head.owner),
        Integer(head.eligible_ms),
    ])
}

pub(super) fn decode_head(value: &Value) -> Result<Head> {
    let [generation, object, fence, owner, eligible] = fields(value)?;
    Ok(Head {
        generation: positive(generation)?,
        object: digest(object)?,
        fence: number(fence)?,
        owner: optional(owner, digest)?,
        eligible_ms: number(eligible)?,
    })
}

pub(super) fn domain(kind: Domain) -> &'static str {
    match kind {
        Domain::Run => "run",
        Domain::Owner => "owner",
        Domain::Object => "object",
        Domain::Registration => "registration",
        Domain::Reference => "reference",
        Domain::Binding => "binding",
    }
}

fn parse_domain(kind: &str) -> Result<Domain> {
    [
        Domain::Run,
        Domain::Owner,
        Domain::Object,
        Domain::Registration,
        Domain::Reference,
        Domain::Binding,
    ]
    .into_iter()
    .find(|d| domain(*d) == kind)
    .ok_or(StoreError::Corrupt)
}
