//! Follow only the accepted suffix; retain digests, not decoded history.
use super::{Checkpoint, INVALID, Result, require};
use crate::{
    storage::codec::{Manifest, Segment},
    store::ReplayState,
};
use htlk_executable::digest::Digest;

impl Checkpoint<'_> {
    /// Reconstruct a pinned manifest from a committed checkpoint and its suffix,
    /// or from creation. No authorization, effect dispatch or lease acquisition.
    ///
    /// # Errors
    /// Rejects broken ancestry, a checkpoint inside a batch, invalid decisions,
    /// excessive segment count, missing dependencies or a mismatched final head.
    pub async fn replay(&self, manifest: &Manifest, max_segments: usize) -> Result<ReplayState> {
        let base = self.base(manifest).await?;
        self.suffix(manifest, max_segments, base).await
    }

    pub(crate) async fn suffix(
        &self,
        manifest: &Manifest,
        max_segments: usize,
        base: Option<super::Snapshot>,
    ) -> Result<ReplayState> {
        let stop = base.as_ref().map(|s| s.segment);
        let chain = self.ancestry(manifest.segment, stop, max_segments).await?;
        let mut state = base.map(|s| s.state);
        for id in chain.into_iter().rev() {
            let segment = self.segment(id).await?;
            self.apply(&mut state, &segment, Some(id) == stop)?;
        }
        let state = state.ok_or(INVALID)?;
        manifest.verify(state.header(), manifest.segment)?;
        Ok(state)
    }

    pub(crate) async fn base(&self, manifest: &Manifest) -> Result<Option<super::Snapshot>> {
        require(self.stream == &manifest.stream)?;
        match manifest.checkpoint {
            Some(id) => self.restore(id).await.map(Some),
            None => Ok(None),
        }
    }

    async fn segment(&self, id: Digest) -> Result<Segment> {
        let data = self.blobs.get(id, None).await?;
        Segment::parse(self.stream, &data, self.limits)
    }

    async fn ancestry(
        &self,
        head: Digest,
        stop: Option<Digest>,
        max: usize,
    ) -> Result<Vec<Digest>> {
        let mut chain = Vec::new();
        let mut current = Some(head);
        while let Some(id) = current {
            require(chain.len() < max)?;
            chain.push(id);
            if Some(id) == stop {
                return Ok(chain);
            }
            current = self.segment(id).await?.previous;
        }
        require(stop.is_none())?;
        Ok(chain)
    }

    fn apply(
        &self,
        state: &mut Option<ReplayState>,
        segment: &Segment,
        at_base: bool,
    ) -> Result<()> {
        let skip = if at_base {
            boundary(segment, state.as_ref().ok_or(INVALID)?)?
        } else {
            0
        };
        for batch in &segment.batches[skip..] {
            for entry in &batch.entries {
                match state {
                    Some(current) => current.apply(entry, self.limits)?,
                    None => *state = Some(ReplayState::begin(entry, self.limits)?),
                }
            }
        }
        Ok(())
    }
}

fn boundary(segment: &Segment, state: &ReplayState) -> Result<usize> {
    let header = state.header();
    let position = segment.batches.iter().position(|batch| {
        batch.entries.last().is_some_and(|entry| {
            entry.sequence == header.sequence && entry.timestamp_ms == header.last_time_ms
        })
    });
    Ok(position.ok_or(INVALID)? + 1)
}
