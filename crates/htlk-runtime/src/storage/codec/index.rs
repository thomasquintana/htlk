//! Persistent copy-on-write tree. Internal separator keys are child maxima.
use super::{
    INVALID, Result, Stream, bytes, digest, fields, list, number, positive, reference, require,
    text,
};
use crate::{
    storage::Blobs,
    store::{RecordFamily, RecordKey, StoreError},
};
use htlk_executable::{
    cbor::{
        self, Limits, Value,
        Value::{Array, Bytes, Integer},
    },
    digest::Digest,
};

/// Typed exact lookup keys. Numeric fields must be positive.
pub enum IndexKey<'a> {
    /// Segment ending at this sequence.
    Journal(i64),
    /// Checkpoint through this sequence.
    Checkpoint(i64),
    /// Complete version of a record.
    Record(&'a RecordKey, i64),
    /// Artifact metadata.
    Artifact(&'a str),
    /// Admitted executable origin.
    Origin(Digest),
    /// Protected evidence in one domain.
    Evidence(&'a str, &'a str),
}

impl IndexKey<'_> {
    fn encode(&self, limits: &Limits) -> Result<Vec<u8>> {
        let parts = match self {
            Self::Journal(n) => vec![text("journal"), Integer(*n)],
            Self::Checkpoint(n) => vec![text("checkpoint"), Integer(*n)],
            Self::Record(key, n) => vec![
                text("record"),
                text(key.family.as_str()),
                text(&key.id),
                Integer(*n),
            ],
            Self::Artifact(id) => vec![text("artifact"), text(id)],
            Self::Origin(d) => vec![text("origin"), reference(Some(*d))],
            Self::Evidence(domain, id) => vec![text("evidence"), text(domain), text(id)],
        };
        validate(&parts)?;
        Ok(cbor::encode(&Array(parts), limits)?)
    }
}

fn validate(parts: &[Value]) -> Result<()> {
    match parts {
        [Value::Text(kind), n] if matches!(kind.as_str(), "journal" | "checkpoint") => {
            positive(n)?;
        },
        [Value::Text(kind), Value::Text(family), Value::Text(_), n] if kind == "record" => {
            return validate_record(family, n);
        },
        [Value::Text(kind), Value::Text(_)] if kind == "artifact" => {},
        [Value::Text(kind), d] if kind == "origin" => {
            digest(d)?;
        },
        [Value::Text(kind), Value::Text(_), Value::Text(_)] if kind == "evidence" => {},
        _ => return Err(INVALID),
    }
    Ok(())
}

fn validate_record(family: &str, revision: &Value) -> Result<()> {
    RecordFamily::parse(family)?;
    positive(revision)?;
    Ok(())
}

type Slot = (Vec<u8>, Digest);

struct Page {
    id: Digest,
    level: i64,
    slots: Vec<Slot>,
}

struct Child {
    lower: Option<Vec<u8>>,
    maximum: Vec<u8>,
    level: i64,
}

/// Index operations bound to one stream and resource budget. Each lookup
/// downloads at most one verified page per level. Roots are immutable.
pub struct Index<'a> {
    stream: &'a Stream,
    blobs: &'a Blobs,
    limits: &'a Limits,
    fanout: usize,
    depth: i64,
}

impl<'a> Index<'a> {
    /// Bound page fan-out and maximum number of pages per descent.
    ///
    /// # Errors
    /// Rejects invalid namespace or budgets.
    pub fn new(
        stream: &'a Stream,
        blobs: &'a Blobs,
        limits: &'a Limits,
        fanout: usize,
        depth: i64,
    ) -> Result<Self> {
        require(stream.namespace == *blobs.namespace)?;
        require(fanout >= 2 && (1..=64).contains(&depth))?;
        Ok(Self {
            stream,
            blobs,
            limits,
            fanout,
            depth,
        })
    }

    pub(crate) async fn check_root(&self, root: Digest) -> Result<()> {
        self.read(root, None).await.map(|_| ())
    }

    async fn read(&self, root: Digest, child: Option<Child>) -> Result<Page> {
        let data = self.blobs.index_page(root).await?;
        let value = cbor::decode(&data, self.limits)?;
        let [level, slots] = self.stream.fields("htlk.index", &value)?;
        let level = number(level)?;
        require(level < self.depth)?;
        let slots = self.decode_slots(list(slots)?)?;
        if let Some(bounds) = child {
            bounds.verify(level, &slots)?;
        }
        Ok(Page { id: root, level, slots })
    }

    fn decode_slots(&self, entries: &[Value]) -> Result<Vec<Slot>> {
        require((1..=self.fanout).contains(&entries.len()))?;
        let mut slots: Vec<Slot> = Vec::new();
        for item in entries {
            let [key, target] = fields(item)?;
            let key = bytes(key)?;
            validate(list(&cbor::decode(key, self.limits)?)?)?;
            require(slots.last().is_none_or(|(prior, _)| prior.as_slice() < key))?;
            slots.push((key.to_owned(), digest(target)?));
        }
        Ok(slots)
    }

    async fn write(&self, level: i64, slots: &[Slot]) -> Result<Slot> {
        require(level < self.depth)?;
        let mut values = self.stream.prefix("htlk.index").to_vec();
        let entries = slots
            .iter()
            .map(|(key, target)| Array(vec![Bytes(key.clone()), reference(Some(*target))]))
            .collect();
        values.extend([Integer(level), Array(entries)]);
        let data = cbor::encode(&Array(values), self.limits)?;
        let digest = self.blobs.write_index(data).await?;
        Ok((slots.last().ok_or(INVALID)?.0.clone(), digest))
    }

    async fn path(&self, mut root: Digest, key: &[u8]) -> Result<(Page, Vec<(Page, usize)>)> {
        let mut path = Vec::new();
        let mut child = None;
        let mut lower = None;
        loop {
            let page = self.read(root, child).await?;
            if page.level == 0 {
                return Ok((page, path));
            }
            let i = page
                .slots
                .partition_point(|(k, _)| k.as_slice() < key)
                .min(page.slots.len() - 1);
            if i > 0 {
                lower = Some(page.slots[i - 1].0.clone());
            }
            let (maximum, target) = &page.slots[i];
            root = *target;
            child = Some(Child {
                lower: lower.clone(),
                maximum: maximum.clone(),
                level: page.level - 1,
            });
            path.push((page, i));
        }
    }

    pub(crate) async fn journal_segment(
        &self,
        root: Digest,
        sequence: i64,
    ) -> Result<super::Segment> {
        let key = IndexKey::Journal(sequence).encode(self.limits)?;
        let (leaf, _) = self.path(root, &key).await?;
        let (last, object) = leaf
            .slots
            .into_iter()
            .find(|(k, _)| k >= &key)
            .ok_or(INVALID)?;
        let data = self.blobs.get(object, None).await?;
        let segment = super::Segment::parse(self.stream, &data, self.limits)?;
        let end = segment
            .batches
            .last()
            .and_then(|b| b.entries.last())
            .ok_or(INVALID)?
            .sequence;
        require(IndexKey::Journal(end).encode(self.limits)? == last)?;
        require(segment.batches[0].entries[0].sequence <= sequence)?;
        Ok(segment)
    }

    /// Find the exact target digest without reading its content.
    ///
    /// # Errors
    /// Fails on missing or malformed pages, invalid keys or budget exhaustion.
    pub async fn get(&self, root: Digest, key: IndexKey<'_>) -> Result<Option<Digest>> {
        let key = key.encode(self.limits)?;
        let (leaf, _) = self.path(root, &key).await?;
        Ok(leaf
            .slots
            .into_iter()
            .find(|(k, _)| k == &key)
            .map(|(_, d)| d))
    }

    /// Add an immutable binding. Reads and rewrites only the affected path.
    ///
    /// # Errors
    /// Rejects conflicting bindings, invalid pages and exhausted budgets.
    pub async fn insert(
        &self,
        root: Option<Digest>,
        key: IndexKey<'_>,
        target: Digest,
    ) -> Result<Digest> {
        self.bind(root, key, target, false).await
    }

    /// Replace only the current projection in a new root. The old root and
    /// every journal/record binding remain immutable.
    pub(crate) async fn project(
        &self,
        root: Option<Digest>,
        domain: &str,
        id: &str,
        target: Digest,
    ) -> Result<Digest> {
        self.bind(root, IndexKey::Evidence(domain, id), target, true)
            .await
    }

    async fn bind(
        &self,
        root: Option<Digest>,
        key: IndexKey<'_>,
        target: Digest,
        replace: bool,
    ) -> Result<Digest> {
        let key = key.encode(self.limits)?;
        let Some(root) = root else {
            return Ok(self.write(0, &[(key, target)]).await?.1);
        };
        let (mut page, path) = self.path(root, &key).await?;
        match page.slots.binary_search_by(|(k, _)| k.cmp(&key)) {
            Ok(i) if page.slots[i].1 == target => return Ok(root),
            Ok(i) if replace => page.slots[i].1 = target,
            Ok(_) => return Err(StoreError::Conflict),
            Err(i) => page.slots.insert(i, (key, target)),
        }
        self.rewrite(page, path).await
    }

    /// Inclusive range of fixed-width evidence IDs, in canonical key order.
    pub(crate) async fn evidence(
        &self,
        root: Digest,
        domain: &str,
        first: &str,
        last: &str,
        count: usize,
    ) -> Result<Vec<(String, Digest)>> {
        let (mut lower, upper) = self.evidence_bounds(domain, first, last, count)?;
        let mut result = Vec::new();
        // Every descent must yield at least one new item or end the scan.
        // Beyond the final separator path() returns the rightmost leaf.
        for _ in 0..count {
            let (page, _) = self.path(root, &lower).await?;
            let range = &lower..=&upper;
            let mut next = None;
            for (key, target) in page.slots.into_iter().filter(|(k, _)| range.contains(&k)) {
                result.push((self.evidence_id(domain, &key)?, target));
                if result.len() == count || key == upper {
                    return Ok(result);
                }
                next = Some(key);
            }
            let Some(mut next) = next else {
                break;
            };
            next.push(0);
            lower = next;
        }
        Ok(result)
    }

    fn evidence_bounds(
        &self,
        domain: &str,
        first: &str,
        last: &str,
        count: usize,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        require(first.len() == last.len() && first <= last && count > 0)?;
        Ok((
            IndexKey::Evidence(domain, first).encode(self.limits)?,
            IndexKey::Evidence(domain, last).encode(self.limits)?,
        ))
    }

    fn evidence_id(&self, domain: &str, key: &[u8]) -> Result<String> {
        let decoded = cbor::decode(key, self.limits)?;
        let [_, kind, id] = fields(&decoded)?;
        require(kind == &text(domain))?;
        Ok(super::string(id)?.to_owned())
    }

    async fn rewrite(&self, mut page: Page, mut path: Vec<(Page, usize)>) -> Result<Digest> {
        loop {
            self.blobs.supersede(page.id)?;
            let mut replacements = vec![];
            let stride = if page.slots.len() > self.fanout {
                page.slots.len().div_ceil(2)
            } else {
                self.fanout
            };
            for group in page.slots.chunks(stride) {
                replacements.push(self.write(page.level, group).await?);
            }
            if let Some((mut parent, offset)) = path.pop() {
                parent.slots.splice(offset..=offset, replacements);
                page = parent;
            } else if replacements.len() == 1 {
                return Ok(replacements[0].1);
            } else {
                return Ok(self.write(page.level + 1, &replacements).await?.1);
            }
        }
    }
}

impl Child {
    fn verify(self, level: i64, slots: &[Slot]) -> Result<()> {
        require(level == self.level && slots.last().ok_or(INVALID)?.0 == self.maximum)?;
        require(self.lower.is_none_or(|low| slots[0].0 > low))
    }
}

#[cfg(test)]
mod tests;
