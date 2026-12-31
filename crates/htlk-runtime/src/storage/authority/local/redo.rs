//! Bounded read-through redo. The worker owns no execution lease. It can only
//! copy already accepted bytes and retire the corresponding physical tails.
use super::{
    segment::{Bodies, MAX_BYTES, MAX_COUNT, Segment},
    *,
};
use crate::storage::{BlobError, BlobKey, Creation, FileBlobs};
use std::{collections::VecDeque, sync::mpsc, thread, time::Duration};

pub(super) struct Log {
    inner: Arc<Inner>,
    wake: mpsc::SyncSender<()>,
    worker: Option<thread::JoinHandle<()>>,
    pub files: Arc<FileBlobs>,
    pub identity: Digest,
}

struct Inner {
    namespace: Arc<str>,
    root: PathBuf,
    files: Arc<FileBlobs>,
    buffer: Mutex<Buffer>,
    copying: Mutex<()>,
}

#[derive(Default)]
struct Buffer {
    pending: Bodies,
    ready: VecDeque<Arc<Batch>>,
    bytes: usize,
    count: usize,
    failed: bool,
}

struct Batch {
    serial: i64,
    descriptor: Digest,
    bodies: Bodies,
}

impl Buffer {
    fn get(&self, id: &Digest) -> Option<Arc<[u8]>> {
        self.pending
            .get(id)
            .or_else(|| self.ready.iter().rev().find_map(|b| b.bodies.get(id)))
            .cloned()
    }

    fn discard(&mut self, id: &Digest) {
        if let Some(body) = self.pending.remove(id) {
            self.bytes -= body.len();
            self.count -= 1;
        }
    }
}

impl Log {
    pub fn new(
        root: &Path,
        namespace: &str,
        files: Arc<FileBlobs>,
        identity: Digest,
    ) -> Result<Self> {
        let inner = Arc::new(Inner {
            namespace: namespace.into(),
            root: root.into(),
            files: files.clone(),
            buffer: Mutex::default(),
            copying: Mutex::default(),
        });
        let (wake, rx) = mpsc::sync_channel(1);
        let target = inner.clone();
        let worker = thread::Builder::new()
            .name("htlk-redo".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    // Coalesce short bursts; a full overlay spills independently.
                    let _ = rx.recv_timeout(Duration::from_millis(25));
                    if target.drain().is_err() {
                        if let Ok(mut buffer) = target.buffer.lock() {
                            buffer.failed = true;
                        }
                        break;
                    }
                }
            })
            .map_err(io_error)?;
        Ok(Self {
            inner,
            wake,
            worker: Some(worker),
            files,
            identity,
        })
    }

    pub fn stop(&mut self) {
        let (tx, _) = mpsc::sync_channel(1);
        drop(std::mem::replace(&mut self.wake, tx));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    pub fn get(&self, id: Digest) -> std::result::Result<Option<Arc<[u8]>>, BlobError> {
        Ok(self
            .inner
            .buffer
            .lock()
            .map_err(|_| BlobError::Unavailable)?
            .get(&id))
    }

    pub fn insert(&self, id: Digest, bytes: Vec<u8>) -> std::result::Result<Creation, Vec<u8>> {
        let Ok(mut buffer) = self.inner.buffer.lock() else {
            return Err(bytes);
        };
        if buffer.get(&id).is_some() {
            return Ok(Creation::Existing);
        }
        if buffer.failed || buffer.count >= MAX_COUNT || bytes.len() > MAX_BYTES - buffer.bytes {
            return Err(bytes);
        }
        buffer.count += 1;
        buffer.bytes += bytes.len();
        buffer.pending.insert(id, bytes.into());
        Ok(Creation::Created)
    }

    pub fn snapshot(&self) -> Result<Bodies> {
        let buffer = self.inner.lock()?;
        if buffer.failed {
            return Err(StoreError::Closed);
        }
        Ok(buffer.pending.clone())
    }

    pub fn published(&self, serial: i64, descriptor: Digest, bodies: Bodies) -> Result<()> {
        if bodies.is_empty() {
            return Ok(());
        }
        let mut buffer = self.inner.lock()?;
        for id in bodies.keys() {
            buffer.pending.remove(id);
        }
        buffer.ready.push_back(Arc::new(Batch {
            serial,
            descriptor,
            bodies,
        }));
        let _ = self.wake.try_send(());
        Ok(())
    }

    // The caller holds the authority writer. A durable deletion must never
    // race a copy or leave any redo record capable of resurrecting its bytes.
    pub fn remove(&self, key: &BlobKey) -> Result<()> {
        self.inner.drain()?;
        self.inner.lock()?.discard(&key.digest());
        Ok(self.files.remove_materialized(key)?)
    }

    pub fn flush(&self) -> Result<()> {
        self.inner.drain()?;
        let bodies = self.snapshot()?;
        if !bodies.is_empty() {
            self.inner.copy(&bodies)?;
            self.files.finish_materialization()?;
            let mut buffer = self.inner.lock()?;
            for id in bodies.keys() {
                buffer.discard(id);
            }
        }
        Ok(())
    }

    pub fn restore(&self, links: &[Digest]) -> Result<()> {
        for (serial, &link) in (1_i64..).zip(links) {
            self.recover(serial, link)?;
        }
        Ok(())
    }

    fn recover(&self, serial: i64, descriptor: Digest) -> Result<()> {
        let (segment, file) = Segment::open(&self.inner.root.join(name(serial)))?;
        require(hash_bytes(&segment.descriptor) == descriptor)?;
        let bodies = segment.recover(file)?;
        if !bodies.is_empty() {
            self.inner.copy(&bodies)?;
            self.files.finish_materialization()?;
            self.inner.compact(serial, &segment)?;
        }
        Ok(())
    }
}

impl Inner {
    fn lock(&self) -> Result<MutexGuard<'_, Buffer>> {
        self.buffer.lock().map_err(|_| StoreError::Closed)
    }

    fn copy(&self, bodies: &Bodies) -> Result<()> {
        for (&digest, body) in bodies {
            let key = BlobKey {
                namespace: self.namespace.clone(),
                digest,
            };
            self.files.materialize(&key, body)?;
        }
        Ok(())
    }

    fn compact(&self, serial: i64, segment: &Segment) -> Result<()> {
        let pending = self.root.join(".materializing");
        match fs::remove_file(&pending) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(io_error(e)),
            _ => {},
        }
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&pending)
            .map_err(io_error)?;
        file.write_all(&segment.frame(None)?).map_err(io_error)?;
        crate::storage::filesystem::persist(&file).map_err(io_error)?;
        order(&File::open(&self.root).map_err(io_error)?)?;
        fs::rename(pending, self.root.join(name(serial))).map_err(io_error)
    }

    fn drain(&self) -> Result<()> {
        let _copying = self.copying.lock().map_err(|_| StoreError::Closed)?;
        let batches = self.lock()?.ready.clone();
        if batches.is_empty() {
            return Ok(());
        }
        self.materialize(&batches)?;
        let mut buffer = self.lock()?;
        for batch in batches {
            buffer.ready.pop_front();
            buffer.count -= batch.bodies.len();
            buffer.bytes -= batch.bodies.values().map(|data| data.len()).sum::<usize>();
        }
        Ok(())
    }

    fn materialize(&self, batches: &VecDeque<Arc<Batch>>) -> Result<()> {
        for batch in batches {
            self.copy(&batch.bodies)?;
        }
        self.files.finish_materialization()?;
        for batch in batches {
            let (segment, _) = Segment::open(&self.root.join(name(batch.serial)))?;
            require(hash_bytes(&segment.descriptor) == batch.descriptor)?;
            self.compact(batch.serial, &segment)?;
        }
        File::open(&self.root)
            .and_then(|f| f.sync_all())
            .map_err(io_error)
    }
}
