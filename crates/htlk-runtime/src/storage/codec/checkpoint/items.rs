//! Canonical order across page boundaries, independent of page size.
use super::{Dependencies, Snapshot};
use crate::{
    storage::codec::{
        INVALID, Result, bytes, digest, fields, list, number, positive, reference, require, string,
        text,
    },
    store::{RecordFamily, RecordKey, ReplayState, ReplayedStartReceipt, StoredRecord},
};
use htlk_executable::{
    cbor::{
        self, Limits, Value,
        Value::{Array, Bool, Bytes, Integer},
    },
    digest::Digest,
};

impl Dependencies {
    pub(super) fn check_size(&self, limits: &Limits) -> Result<()> {
        let count = self.origins.len().saturating_add(self.objects.len());
        require(count.saturating_mul(64) <= limits.max_document_bytes)?;
        let size = self.objects.keys().fold(0usize, |size, (kind, id)| {
            size.saturating_add(kind.len()).saturating_add(id.len())
        });
        require(size <= limits.max_document_bytes)
    }

    pub(super) fn check(&self, state: &ReplayState) -> Result<()> {
        require(self.origins.contains_key(&state.header().fingerprint))?;
        if let Some(receipt) = state.start_receipt() {
            require(self.origins.contains_key(&receipt.fingerprint))?;
        }
        Ok(())
    }
}

fn domain(value: &str) -> Result<()> {
    require(matches!(value, "artifact" | "provenance" | "late" | "mcp"))
}

pub(super) fn encode<'a>(
    state: &'a ReplayState,
    dependencies: &'a Dependencies,
    limits: &'a Limits,
) -> impl Iterator<Item = Result<Value>> + 'a {
    let records = state.records().map(|record| {
        Ok(Array(vec![
            text("record"),
            text(record.key.family.as_str()),
            text(&record.key.id),
            Integer(record.revision),
            Bool(record.final_record),
            Bytes(cbor::encode(&record.payload, limits)?),
        ]))
    });
    let commands = state.commands().map(|(id, digest, sequence)| {
        Ok(Array(vec![
            text("command"),
            text(id),
            reference(Some(digest)),
            Integer(sequence),
        ]))
    });
    let start = state.start_receipt().map(|receipt| {
        Ok(Array(vec![
            text("start"),
            text(&receipt.principal),
            text("start_run"),
            reference(Some(receipt.fingerprint)),
            text(&receipt.idempotency_key),
            reference(Some(receipt.request_digest)),
            Integer(receipt.expires_at_ms),
        ]))
    });
    let origins = dependencies.origins.iter().map(|(graph, envelope)| {
        Ok(Array(vec![
            text("origin"),
            reference(Some(*graph)),
            reference(Some(*envelope)),
        ]))
    });
    let deps = dependencies.objects.iter().map(|((kind, id), object)| {
        domain(kind)?;
        Ok(Array(vec![
            text("dependency"),
            text(kind),
            text(id),
            reference(Some(*object)),
        ]))
    });
    records
        .chain(commands)
        .chain(start)
        .chain(origins)
        .chain(deps)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Record(RecordKey),
    Command(String),
    Start,
    Origin(Digest),
    Dependency(String, String),
}

#[derive(Default)]
pub(super) struct Order {
    previous: Option<Key>,
    dependency_bytes: usize,
}

impl Order {
    pub(super) fn restore(
        &mut self,
        result: &mut Snapshot,
        value: &Value,
        page_items: usize,
        limits: &Limits,
    ) -> Result<()> {
        let items = list(value)?;
        require((1..=page_items).contains(&items.len()))?;
        for item in items.iter().rev() {
            let key = restore_item(result, item, limits)?;
            require(self.previous.as_ref().is_none_or(|old| old > &key))?;
            self.previous = Some(key);
            let dependencies = &result.dependencies;
            let count = dependencies.origins.len() + dependencies.objects.len();
            require(count.saturating_mul(64) <= limits.max_document_bytes)?;
            if let Some(Key::Dependency(kind, id)) = &self.previous {
                self.dependency_bytes = self.dependency_bytes.saturating_add(kind.len() + id.len());
                require(self.dependency_bytes <= limits.max_document_bytes)?;
            }
        }
        Ok(())
    }
}

fn restore_item(result: &mut Snapshot, item: &Value, limits: &Limits) -> Result<Key> {
    let [tag, parts @ ..] = list(item)? else {
        return Err(INVALID);
    };
    match string(tag)? {
        "record" => restore_record(&mut result.state, item, limits),
        "command" => restore_command(&mut result.state, parts, limits),
        "start" => restore_start(&mut result.state, item, limits),
        "origin" | "dependency" => restore_dependency(&mut result.dependencies, item),
        _ => Err(INVALID),
    }
}

fn restore_dependency(deps: &mut Dependencies, item: &Value) -> Result<Key> {
    match list(item)? {
        [Value::Text(kind), graph, envelope] if kind == "origin" => {
            let graph = digest(graph)?;
            deps.origins.insert(graph, digest(envelope)?);
            Ok(Key::Origin(graph))
        },
        [Value::Text(tag), Value::Text(kind), Value::Text(id), object] if tag == "dependency" => {
            domain(kind)?;
            deps.objects
                .insert((kind.clone(), id.clone()), digest(object)?);
            Ok(Key::Dependency(kind.clone(), id.clone()))
        },
        _ => Err(INVALID),
    }
}

fn restore_record(state: &mut ReplayState, item: &Value, limits: &Limits) -> Result<Key> {
    let [_, family, id, revision, Bool(final_record), payload] = fields(item)? else {
        return Err(INVALID);
    };
    let key = RecordKey {
        family: RecordFamily::parse(string(family)?)?,
        id: string(id)?.into(),
    };
    let revision = positive(revision)?;
    require(revision <= state.header().sequence)?;
    let payload = cbor::decode(bytes(payload)?, limits)?;
    state.restore_record(
        StoredRecord {
            key: key.clone(),
            revision,
            final_record: *final_record,
            payload,
        },
        limits,
    )?;
    Ok(Key::Record(key))
}

fn restore_command(state: &mut ReplayState, parts: &[Value], limits: &Limits) -> Result<Key> {
    let [Value::Text(id), request, sequence] = parts else {
        return Err(INVALID);
    };
    let sequence = positive(sequence)?;
    require(sequence <= state.header().sequence && sequence > 1)?;
    state.restore_command(id.clone(), digest(request)?, sequence, limits)?;
    Ok(Key::Command(id.clone()))
}

fn restore_start(state: &mut ReplayState, item: &Value, limits: &Limits) -> Result<Key> {
    let [
        _,
        Value::Text(principal),
        method,
        graph,
        Value::Text(id),
        request,
        expiry,
    ] = fields(item)?
    else {
        return Err(INVALID);
    };
    require(method == &text("start_run") && state.header().sequence >= 2)?;
    let receipt = ReplayedStartReceipt {
        principal: principal.clone(),
        fingerprint: digest(graph)?,
        idempotency_key: id.clone(),
        request_digest: digest(request)?,
        expires_at_ms: number(expiry)?,
    };
    state.restore_start(receipt, limits)?;
    Ok(Key::Start)
}
