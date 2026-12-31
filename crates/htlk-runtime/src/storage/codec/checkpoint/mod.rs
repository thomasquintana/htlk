//! Stream checkpoint pages into an immutable reverse chain, root last.
use super::{
    INVALID, Result, Stream, digest, optional, positive, reference, require, status, string, text,
};
use crate::{
    storage::Blobs,
    store::{ReplayState, RunHeader},
};
use htlk_executable::{
    cbor::{
        self, Limits, Value,
        Value::{Array, Integer, Null},
    },
    digest::Digest,
};
use std::collections::BTreeMap;

mod items;
mod replay;

/// References retained outside the run's revisioned records.
#[derive(Default, Debug, Eq, PartialEq)]
pub struct Dependencies {
    /// Every executable fingerprint and its verified envelope digest.
    pub origins: BTreeMap<Digest, Digest>,
    /// Protected artifacts or evidence keyed by domain and logical identity.
    pub objects: BTreeMap<(String, String), Digest>,
}

/// Reconstructed checkpoint before applying the journal suffix.
pub struct Snapshot {
    /// Capability-free recovered state.
    pub state: ReplayState,
    /// Digest of the segment covering the checkpoint.
    pub segment: Digest,
    /// Immutable dependency inventory.
    pub dependencies: Dependencies,
}

/// A bounded checkpoint reader/writer. One page is buffered at a time.
pub struct Checkpoint<'a> {
    stream: &'a Stream,
    blobs: &'a Blobs,
    limits: &'a Limits,
    page_items: usize,
    max_pages: i64,
}

#[derive(Default)]
struct Chain {
    head: Option<Digest>,
    count: i64,
}

impl<'a> Checkpoint<'a> {
    /// Bind to a stream and budgets for encoded bytes, item count and chain length.
    ///
    /// # Errors
    /// Invalid budgets or mismatched namespace.
    pub fn new(
        stream: &'a Stream,
        blobs: &'a Blobs,
        limits: &'a Limits,
        page_items: usize,
        max_pages: i64,
    ) -> Result<Self> {
        require(stream.namespace == *blobs.namespace && page_items > 0 && max_pages > 0)?;
        Ok(Self {
            stream,
            blobs,
            limits,
            page_items,
            max_pages,
        })
    }

    /// Stream an already pinned, validated batch boundary. The returned digest
    /// must be attached to a matching accepted history by the authority.
    ///
    /// # Errors
    /// Rejects incomplete origins, invalid dependencies or exhausted budgets.
    pub async fn write(
        &self,
        state: &ReplayState,
        segment: Digest,
        dependencies: &Dependencies,
    ) -> Result<Digest> {
        let header = state.header();
        require(self.stream.run == header.run_id)?;
        dependencies.check(state)?;
        dependencies.check_size(self.limits)?;
        let chain = self.pages(state, dependencies).await?;
        let mut root = self.stream.prefix("htlk.checkpoint").to_vec();
        root.extend([
            Integer(header.sequence),
            reference(Some(segment)),
            encode_header(state),
            reference(chain.head),
            Integer(chain.count),
        ]);
        self.put(root).await
    }

    async fn pages(&self, state: &ReplayState, dependencies: &Dependencies) -> Result<Chain> {
        let mut chain = Chain::default();
        let mut page = Vec::new();
        let mut size = 0usize;
        let through = state.header().sequence;
        let budget = self.blobs.limit().min(self.limits.max_document_bytes);
        let overhead = self.stream.run.as_str().len() + self.stream.namespace.len() + 160;
        for item in items::encode(state, dependencies, self.limits) {
            let item = item?;
            let len = cbor::encode(&item, self.limits)?.len();
            if !page.is_empty()
                && (page.len() == self.page_items
                    || size.saturating_add(len).saturating_add(overhead) > budget)
            {
                self.flush(through, &mut chain, std::mem::take(&mut page))
                    .await?;
                size = 0;
            }
            size = size.saturating_add(len);
            page.push(item);
        }
        self.flush(through, &mut chain, page).await?;
        Ok(chain)
    }

    async fn flush(&self, through: i64, chain: &mut Chain, items: Vec<Value>) -> Result<()> {
        require(chain.count < self.max_pages && !items.is_empty())?;
        chain.count += 1;
        let mut page = self.stream.prefix("htlk.chunk").to_vec();
        page.extend([
            Integer(through),
            Integer(chain.count),
            reference(chain.head),
            Array(items),
        ]);
        chain.head = Some(self.put(page).await?);
        Ok(())
    }

    async fn put(&self, fields: Vec<Value>) -> Result<Digest> {
        Ok(self
            .blobs
            .put_transient(cbor::encode(&Array(fields), self.limits)?)
            .await?)
    }

    async fn load(&self, id: Digest) -> Result<Value> {
        Ok(cbor::decode(&self.blobs.get(id, None).await?, self.limits)?)
    }

    /// Trace only structural links, one verified chunk at a time. Artifact
    /// grants are evaluated separately against current producer references.
    pub(crate) async fn visit_chain(
        &self,
        root: Digest,
        mut visit: impl FnMut(Digest, usize) -> Result<()>,
    ) -> Result<()> {
        let value = self.visit_object(root, &mut visit).await?;
        let [through, _, _, first, count] = self.stream.fields("htlk.checkpoint", &value)?;
        let count = positive(count)?;
        require(count <= self.max_pages)?;
        let mut next = Some(digest(first)?);
        for ordinal in (1..=count).rev() {
            let id = next.ok_or(INVALID)?;
            let page = self.visit_object(id, &mut visit).await?;
            next = self.previous_chunk(&page, through, ordinal)?;
        }
        require(next.is_none())
    }

    async fn visit_object(
        &self,
        id: Digest,
        visit: &mut impl FnMut(Digest, usize) -> Result<()>,
    ) -> Result<Value> {
        let data = self.blobs.get(id, None).await?;
        visit(id, data.len())?;
        Ok(cbor::decode(&data, self.limits)?)
    }

    fn previous_chunk(
        &self,
        page: &Value,
        through: &Value,
        ordinal: i64,
    ) -> Result<Option<Digest>> {
        let [end, n, next, _] = self.stream.fields("htlk.chunk", page)?;
        require(end == through && positive(n)? == ordinal)?;
        optional(next, digest)
    }

    /// Restore a trusted committed root without dispatch or reading artifact data.
    ///
    /// # Errors
    /// Missing, corrupt, unordered, mismatched or over-budget pages.
    pub async fn restore(&self, root: Digest) -> Result<Snapshot> {
        let value = self.load(root).await?;
        let [through, segment, header, first, count] =
            self.stream.fields("htlk.checkpoint", &value)?;
        let state = decode_header(self.stream, positive(through)?, header)?;
        let mut result = Snapshot {
            state,
            segment: digest(segment)?,
            dependencies: Dependencies::default(),
        };
        let chain = Chain {
            head: Some(digest(first)?),
            count: positive(count)?,
        };
        self.restore_pages(chain, &mut result).await?;
        result.dependencies.check(&result.state)?;
        Ok(result)
    }

    async fn restore_pages(&self, mut chain: Chain, result: &mut Snapshot) -> Result<()> {
        require(chain.count <= self.max_pages)?;
        let mut order = items::Order::default();
        while let Some(id) = chain.head {
            let page = self.load(id).await?;
            let [through, ordinal, next, items] = self.stream.fields("htlk.chunk", &page)?;
            check_link(result, &chain, through, ordinal)?;
            order.restore(result, items, self.page_items, self.limits)?;
            chain.head = optional(next, digest)?;
            chain.count -= 1;
        }
        require(chain.count == 0)
    }
}

fn check_link(result: &Snapshot, chain: &Chain, through: &Value, ordinal: &Value) -> Result<()> {
    require(
        positive(through)? == result.state.header().sequence && positive(ordinal)? == chain.count,
    )
}

pub(in crate::storage) fn encode_header(state: &ReplayState) -> Value {
    let header = state.header();
    Array(vec![
        reference(Some(header.fingerprint)),
        text(&header.root_scope.to_string()),
        text(header.status.as_str()),
        header.owner.as_deref().map_or(Null, text),
        Integer(header.fence),
        header.expires_at_ms.map_or(Null, Integer),
        Integer(header.last_time_ms),
        Integer(state.eligible_at_ms()),
    ])
}

pub(in crate::storage) fn decode_header(
    stream: &Stream,
    sequence: i64,
    value: &Value,
) -> Result<ReplayState> {
    let [
        graph,
        Value::Text(root),
        state,
        owner,
        Integer(fence),
        expiry,
        Integer(time),
        Integer(eligible),
    ] = super::fields(value)?
    else {
        return Err(INVALID);
    };
    require([fence, time, eligible].into_iter().all(|n| *n >= 0))?;
    let header = RunHeader {
        run_id: stream.run.clone(),
        sequence,
        fingerprint: digest(graph)?,
        root_scope: root.parse().map_err(|_| INVALID)?,
        status: status(state)?,
        owner: optional(owner, string)?.map(str::to_owned),
        fence: *fence,
        expires_at_ms: optional(expiry, positive)?,
        last_time_ms: *time,
    };
    validate_owner(&header, *eligible)?;
    Ok(ReplayState::from_header(header, *eligible))
}

fn validate_owner(header: &RunHeader, eligible: i64) -> Result<()> {
    require(header.owner.is_some() == header.expires_at_ms.is_some())?;
    if let Some(expiry) = header.expires_at_ms {
        require(header.fence > 0 && expiry == eligible)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
