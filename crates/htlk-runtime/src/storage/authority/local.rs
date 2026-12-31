//! Single-owner local authority. The durable HEAD selects a hash-linked prefix;
//! a fully synced but unreferenced next file is safe to replace after restart.
use super::{
    Backend, Commit, ExecutionAuthority, Head, Key, Publication, Receipt, Result, StoreError, View,
    format, prepare,
};
use crate::{
    clock::CoordinatorClock,
    storage::{
        codec::{digest, fields, number, optional, reference, require, text},
        valid_namespace,
    },
};
use htlk_executable::{
    cbor::{self, Limits, Value},
    digest::{Digest, hash_bytes},
};
use std::{
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

mod paired;
mod redo;
mod segment;

struct Local {
    root: PathBuf,
    directory: File,
    namespace: String,
    state: Mutex<Option<State>>,
    writer: Mutex<()>,
    queue: Mutex<Vec<Pending>>,
    log: Option<redo::Log>,
}

struct Pending {
    proposal: Publication,
    result: Arc<OnceLock<Result<Receipt>>>,
}

impl Drop for Local {
    fn drop(&mut self) {
        if let Some(log) = &mut self.log {
            log.stop();
        }
        // Unix locks belong to the open file description. A duplicate held
        // across fork/exec must not extend the final authority handle's lease.
        let _ = self.directory.unlock();
    }
}

#[cfg(test)]
mod tests;

#[derive(Default)]
struct State {
    view: View,
    log: Vec<Digest>,
    last: Option<Digest>,
}

impl ExecutionAuthority {
    /// Initialize a new dedicated Unix authority directory. Its parent must
    /// already exist. Do not share it with the object provider or a cache.
    ///
    /// # Errors
    /// Rejects existing directories, unsupported locking or failed durable writes.
    pub async fn create_local(
        root: impl AsRef<Path>,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
    ) -> Result<Self> {
        Self::local(root.as_ref().to_path_buf(), namespace, clock, true).await
    }

    /// Exclusively reopen and check a local authority. Replays only coordination
    /// records. A directory missing its authoritative pointer is never reset.
    ///
    /// # Errors
    /// Wrong namespace, a competing owner or damaged committed history.
    pub async fn open_local(
        root: impl AsRef<Path>,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
    ) -> Result<Self> {
        Self::local(root.as_ref().to_path_buf(), namespace, clock, false).await
    }

    async fn local(
        root: PathBuf,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
        create: bool,
    ) -> Result<Self> {
        if !valid_namespace(namespace) {
            return Err(StoreError::Invalid);
        }
        let name = namespace.to_owned();
        let local = tokio::task::spawn_blocking(move || Local::open(root, name, create))
            .await
            .map_err(|_| StoreError::Closed)??;
        Self::bind(namespace, Arc::new(local), clock)
    }
}

impl State {
    fn participants(&self, requests: &[Pending]) -> View {
        let mut view = View {
            clock: self.view.clock,
            ..Default::default()
        };
        for request in requests {
            let id = request.proposal.request.id;
            if let Some(receipt) = self.view.receipts.get(&id) {
                view.receipts.insert(id, *receipt);
            }
            for key in request.proposal.changes.keys() {
                if let Some(head) = self.view.heads.get(key) {
                    view.heads.insert(*key, *head);
                }
            }
        }
        view
    }
}

impl Local {
    fn open(root: PathBuf, namespace: String, create: bool) -> Result<Self> {
        Self::initialize(root, namespace, create, None)
    }

    fn initialize(
        root: PathBuf,
        namespace: String,
        create: bool,
        pair: Option<(Arc<crate::storage::FileBlobs>, Digest)>,
    ) -> Result<Self> {
        let root = std::path::absolute(root).map_err(io_error)?;
        let directory = lock_directory(&root, create)?;
        let log = pair
            .map(|(files, id)| redo::Log::new(&root, &namespace, files, id))
            .transpose()?;
        let local = Self {
            root,
            directory,
            namespace,
            state: Mutex::new(None),
            writer: Mutex::default(),
            queue: Mutex::default(),
            log,
        };
        let state = local.recover(create)?;
        *local.lock()? = Some(state);
        Ok(local)
    }

    fn lock(&self) -> Result<MutexGuard<'_, Option<State>>> {
        self.state.lock().map_err(|_| StoreError::Closed)
    }

    fn recover(&self, create: bool) -> Result<State> {
        let mut state = State::default();
        if create {
            self.advance(0, None)?;
            return Ok(state);
        }
        self.restore_prefix(&mut state)?;
        if let Some(log) = &self.log {
            log.restore(&state.log)?;
        }
        self.directory.sync_all().map_err(io_error)?;
        Ok(state)
    }

    fn restore_prefix(&self, state: &mut State) -> Result<()> {
        let (through, expected) = self.pointer()?;
        for serial in 1..=through {
            let (bytes, link) = self.record(serial)?;
            let commit = format::decode(&self.namespace, state.last, &bytes)?;
            check(&state.view, serial, &commit)?;
            state.view.apply(commit);
            state.log.push(link);
            state.last = state.log.last().copied();
        }
        require(state.last == expected)
    }

    fn record(&self, serial: i64) -> Result<(Vec<u8>, Digest)> {
        let path = self.root.join(name(serial));
        if self.log.is_some() {
            let (segment, _) = segment::Segment::open(&path)?;
            return Ok((segment.control, hash_bytes(&segment.descriptor)));
        }
        let bytes = read(&path)?;
        let digest = hash_bytes(&bytes);
        Ok((bytes, digest))
    }

    fn profile(&self) -> Value {
        self.log.as_ref().map_or_else(
            || text("htlk.authority/0.1"),
            |log| Value::Array(vec![text("htlk.logged/0.1"), reference(Some(log.identity))]),
        )
    }

    fn pointer(&self) -> Result<(i64, Option<Digest>)> {
        let bytes = read(&self.root.join("HEAD"))?;
        let value = cbor::decode(&bytes, &Limits::default())?;
        let [kind, ns, serial, id] = fields(&value)?;
        require(kind == &self.profile() && ns == &text(&self.namespace))?;
        Ok((number(serial)?, optional(id, digest)?))
    }

    fn advance(&self, serial: i64, id: Option<Digest>) -> Result<()> {
        let pointer = Value::Array(vec![
            self.profile(),
            text(&self.namespace),
            Value::Integer(serial),
            reference(id),
        ]);
        // The complete log prefix, directory entries and pending pointer are
        // on the same volume. Order them together before replacing HEAD.
        self.replace("HEAD", &cbor::encode(&pointer, &Limits::default())?)
    }

    fn replace(&self, target: &str, bytes: &[u8]) -> Result<()> {
        let tmp = self.write_pending(bytes)?;
        order(&self.directory)?;
        self.install(tmp, target)
    }
}

fn order(directory: &File) -> Result<()> {
    // F_BARRIERFSYNC orders all previously fsynced files on this device
    // ahead of the rename. Only install's subsequent full flush can ack.
    #[cfg(target_vendor = "apple")]
    {
        use nix::{
            errno::Errno,
            fcntl::{FcntlArg, fcntl},
        };
        match fcntl(directory, FcntlArg::F_BARRIERFSYNC) {
            Ok(_) => return Ok(()),
            Err(Errno::EINVAL | Errno::ENOTSUP | Errno::ENOTTY) => {},
            Err(e) => return Err(io_error(e.into())),
        }
    }
    directory.sync_all().map_err(io_error)
}

impl Local {
    fn write_pending(&self, bytes: &[u8]) -> Result<PathBuf> {
        let tmp = self.root.join(".pending");
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io_error(e)),
            _ => {},
        }
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(io_error)?;
        file.write_all(bytes)
            .and_then(|()| crate::storage::filesystem::persist(&file))
            .map_err(io_error)?;
        Ok(tmp)
    }

    fn install(&self, tmp: PathBuf, target: &str) -> Result<()> {
        fs::rename(tmp, self.root.join(target)).map_err(io_error)?;
        self.directory
            .sync_all()
            .map_err(|_| StoreError::CommitUnknown)
    }

    fn append(
        &self,
        prior: Option<Digest>,
        commit: &Commit,
        tail: Option<&[u8]>,
    ) -> Result<Digest> {
        let bytes = format::encode(&self.namespace, prior, commit)?;
        let serial = commit.receipt.serial;
        let (bytes, digest) = if self.log.is_some() {
            let frame = segment::Segment::new(bytes, tail)?;
            (frame.frame(tail)?, hash_bytes(&frame.descriptor))
        } else {
            let digest = hash_bytes(&bytes);
            (bytes, digest)
        };
        let tmp = self.write_pending(&bytes)?;
        fs::rename(tmp, self.root.join(name(serial))).map_err(io_error)?;
        Ok(digest)
    }

    // Under the single writer, readers can keep using the old prefix while
    // log files are staged. Recheck every request against its own immediate
    // predecessor. Only the bounded read set is copied, never full history.
    fn group(
        &self,
        requests: &[Pending],
        clock: &dyn CoordinatorClock,
    ) -> Result<Vec<Result<Receipt>>> {
        let (mut view, mut prior) = self.participants(requests)?;
        let mut additions = Vec::new();
        let mut answers = Vec::with_capacity(requests.len());
        let bodies = self
            .log
            .as_ref()
            .map(redo::Log::snapshot)
            .transpose()?
            .unwrap_or_default();
        let mut tail = segment::encode(&bodies)?;
        for pending in requests {
            let decision = prepare(&view, &pending.proposal, clock);
            let answer = decision.as_ref().map(|c| c.receipt).map_err(|e| *e);
            if let Ok(commit) = decision
                && !commit.heads.is_empty()
            {
                let digest = self.append(prior, &commit, tail.take().as_deref())?;
                prior = Some(digest);
                view.apply(commit.clone());
                additions.push((commit, digest));
            }
            answers.push(answer);
        }
        self.finish_group(additions, bodies)?;
        Ok(answers)
    }

    fn participants(&self, requests: &[Pending]) -> Result<(View, Option<Digest>)> {
        let guard = self.lock()?;
        let state = guard.as_ref().ok_or(StoreError::Closed)?;
        Ok((state.participants(requests), state.last))
    }

    fn finish_group(
        &self,
        additions: Vec<(Commit, Digest)>,
        bodies: segment::Bodies,
    ) -> Result<()> {
        if let Some((first, link)) = additions.first() {
            let start = (first.receipt.serial, *link);
            self.publish_prefix(additions)?;
            if let Some(log) = &self.log {
                log.published(start.0, start.1, bodies)
                    .map_err(|_| StoreError::CommitUnknown)?;
            }
        }
        Ok(())
    }

    fn publish_prefix(&self, additions: Vec<(Commit, Digest)>) -> Result<()> {
        let (last, digest) = additions.last().ok_or(StoreError::Invalid)?;
        let mut guard = self.lock()?;
        if let Err(error) = self.advance(last.receipt.serial, Some(*digest)) {
            if error == StoreError::CommitUnknown {
                *guard = None;
            }
            return Err(error);
        }
        let state = guard.as_mut().ok_or(StoreError::Closed)?;
        for (commit, digest) in additions {
            state.view.apply(commit);
            state.log.push(digest);
            state.last = Some(digest);
        }
        Ok(())
    }

    fn drain(&self, requests: Vec<Pending>, clock: &dyn CoordinatorClock) {
        match self.group(&requests, clock) {
            Ok(answers) => {
                for (request, result) in requests.into_iter().zip(answers) {
                    let _ = request.result.set(result);
                }
            },
            Err(error) => {
                for request in requests {
                    let _ = request.result.set(Err(error));
                }
            },
        }
    }
}

impl super::Feed for Local {
    fn watermark(&self) -> Result<(i64, i64, i64)> {
        let clock = self.lock()?.as_ref().ok_or(StoreError::Closed)?.view.clock;
        Ok((clock.serial, clock.position, clock.time_ms))
    }

    fn event(&self, serial: i64) -> Result<Option<Commit>> {
        let index = usize::try_from(serial - 1).map_err(|_| StoreError::Invalid)?;
        let (expected, prior) = {
            let guard = self.lock()?;
            let state = guard.as_ref().ok_or(StoreError::Closed)?;
            let Some(&id) = state.log.get(index) else {
                return Ok(None);
            };
            (id, index.checked_sub(1).map(|i| state.log[i]))
        };
        let (bytes, link) = self.record(serial)?;
        require(link == expected)?;
        format::decode(&self.namespace, prior, &bytes).map(Some)
    }

    fn offset(&self, consumer: super::Offset, expected: Option<i64>) -> Result<i64> {
        let _writer = self.writer.lock().map_err(|_| StoreError::Closed)?;
        let guard = self.lock()?;
        let serial = guard.as_ref().ok_or(StoreError::Closed)?.view.clock.serial;
        let file = format!("offset-{consumer}.cbor");
        let current = self.read_offset(&file, consumer)?;
        let next = super::outbox::advance(current, expected, serial)?;
        if current != next {
            let data = Value::Array(vec![
                text("htlk.offset/0.1"),
                text(&self.namespace),
                offset_id(consumer),
                Value::Integer(next),
            ]);
            self.replace(&file, &cbor::encode(&data, &Limits::default())?)?;
        }
        Ok(next)
    }
}

fn offset_id(consumer: super::Offset) -> Value {
    match consumer {
        super::Offset::Consumer(id) => reference(Some(id)),
        _ => text(&consumer.to_string()),
    }
}

impl Local {
    fn read_offset(&self, file: &str, consumer: super::Offset) -> Result<i64> {
        let path = self.root.join(file);
        if !path.try_exists().map_err(io_error)? {
            return Ok(0);
        }
        let value = cbor::decode(&read(&path)?, &Limits::default())?;
        let [kind, ns, id, n] = fields(&value)?;
        require(
            kind == &text("htlk.offset/0.1")
                && ns == &text(&self.namespace)
                && id == &offset_id(consumer),
        )?;
        number(n)
    }
}

impl Backend for Local {
    fn history(&self, query: super::History, position: i64) -> Result<Vec<super::Boundary>> {
        let guard = self.lock()?;
        let view = &guard.as_ref().ok_or(StoreError::Closed)?.view;
        Ok(view.history.select(query, position))
    }

    fn page(&self, domain: super::Domain, after: Option<Digest>) -> Result<Vec<(Key, Head)>> {
        Ok(self
            .lock()?
            .as_ref()
            .ok_or(StoreError::Closed)?
            .view
            .page(domain, after))
    }

    fn head(&self, key: Key) -> Result<Option<Head>> {
        Ok(self
            .lock()?
            .as_ref()
            .ok_or(StoreError::Closed)?
            .view
            .heads
            .get(&key)
            .copied())
    }

    fn receipt(&self, id: Digest) -> Result<Option<Receipt>> {
        Ok(self
            .lock()?
            .as_ref()
            .ok_or(StoreError::Closed)?
            .view
            .receipts
            .get(&id)
            .copied())
    }

    fn publish(&self, proposal: Publication, clock: &dyn CoordinatorClock) -> Result<Receipt> {
        // Only group already waiting callers. No timer and no additional
        // write worker. A full queue applies backpressure at the state lock.
        let result = Arc::new(OnceLock::new());
        let mut pending = Some(Pending {
            proposal,
            result: result.clone(),
        });
        {
            let mut queue = self.queue.lock().map_err(|_| StoreError::Closed)?;
            if queue.len() < 16 {
                queue.extend(pending.take());
            }
        }
        let _writer = self.writer.lock().map_err(|_| StoreError::Closed)?;
        if let Some(answer) = result.get() {
            return *answer;
        }
        let mut group = std::mem::take(&mut *self.queue.lock().map_err(|_| StoreError::Closed)?);
        group.extend(pending);
        self.drain(group, clock);
        result.get().copied().ok_or(StoreError::CommitUnknown)?
    }
}

fn check(view: &View, serial: i64, commit: &Commit) -> Result<()> {
    require(commit.receipt.serial == serial && commit.receipt.time_ms >= view.clock.time_ms)?;
    require(!view.receipts.contains_key(&commit.receipt.request.id))?;
    let visible = commit.heads.keys().any(|k| k.domain == super::Domain::Run);
    require(view.clock.position.checked_add(i64::from(visible)) == Some(commit.receipt.position))
}

fn name(serial: i64) -> String {
    format!("{serial:019}.cbor")
}

fn lock_directory(root: &Path, create: bool) -> Result<File> {
    if create {
        fs::create_dir(root).map_err(io_error)?;
        sync_parent(root)?;
    }
    require(root.symlink_metadata().map_err(io_error)?.is_dir())?;
    let directory = File::open(root).map_err(io_error)?;
    directory.try_lock().map_err(|_| StoreError::Conflict)?;
    Ok(directory)
}

fn sync_parent(root: &Path) -> Result<()> {
    let parent = root.parent().ok_or(StoreError::Invalid)?;
    File::open(parent)
        .and_then(|f| f.sync_all())
        .map_err(io_error)
}

fn read(path: &Path) -> Result<Vec<u8>> {
    require(path.symlink_metadata().map_err(io_error)?.is_file())?;
    let file = File::open(path).map_err(io_error)?;
    let mut bytes = Vec::new();
    let limit = Limits::default().max_document_bytes;
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    require(bytes.len() <= limit)?;
    Ok(bytes)
}

fn io_error(_: std::io::Error) -> StoreError {
    StoreError::Closed
}
