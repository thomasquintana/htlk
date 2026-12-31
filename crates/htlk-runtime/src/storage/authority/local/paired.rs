//! Only this provider shares the exclusive writer and recovery domain of its
//! authority. Holding either handle keeps the partition locked.
use super::*;
use crate::storage::{
    BlobError, BlobKey, BlobPage, BlobProvider, BlobSink, Creation, Durability, FileBlobs, Transfer,
};
use tokio::task::spawn_blocking;

pub(super) struct Paired(pub(super) Arc<Local>);

impl ExecutionAuthority {
    /// Create a logged authority and its paired object provider in a private
    /// Unix root containing a fresh `objects` directory. Keep both together.
    ///
    /// # Errors
    /// Invalid namespace, unavailable storage, or a previously initialized root.
    pub async fn create_logged(
        root: impl AsRef<Path>,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
    ) -> Result<(Self, Arc<dyn BlobProvider>)> {
        Self::logged(root.as_ref(), namespace, clock, true).await
    }

    /// Reopen a logged partition exclusively, restoring outstanding objects
    /// before making its committed control prefix available.
    ///
    /// # Errors
    /// Missing, mismatched, damaged or busy partition.
    pub async fn open_logged(
        root: impl AsRef<Path>,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
    ) -> Result<(Self, Arc<dyn BlobProvider>)> {
        Self::logged(root.as_ref(), namespace, clock, false).await
    }

    async fn logged(
        root: &Path,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
        create: bool,
    ) -> Result<(Self, Arc<dyn BlobProvider>)> {
        if !valid_namespace(namespace) {
            return Err(StoreError::Invalid);
        }
        let root = checked_root(root).await?;
        let files = Arc::new(FileBlobs::open(root.join("objects")).await?);
        let ns = namespace.to_owned();
        let local = spawn_blocking(move || {
            let id = identity(&root, create)?;
            Local::initialize(root.join("authority"), ns, create, Some((files, id)))
        })
        .await
        .map_err(|_| StoreError::Closed)??;
        let local = Arc::new(local);
        let authority = Self::bind(namespace, local.clone(), clock)?;
        Ok((authority, Arc::new(Paired(local))))
    }
}

async fn checked_root(root: &Path) -> Result<PathBuf> {
    let root = std::path::absolute(root).map_err(io_error)?;
    spawn_blocking(move || {
        require(root.symlink_metadata().map_err(io_error)?.is_dir())?;
        Ok(root)
    })
    .await
    .map_err(|_| StoreError::Closed)?
}

fn identity(root: &Path, create: bool) -> Result<Digest> {
    let dir = root.join("objects");
    let path = dir.join(".partition");
    if create {
        require(!root.join("authority").try_exists().map_err(io_error)?)?;
        require(fs::read_dir(&dir).map_err(io_error)?.next().is_none())?;
        write_identity(&path)?;
        sync_parent(&dir)?;
    }
    digest(&cbor::decode(&read(&path)?, &Limits::default())?)
}

fn write_identity(path: &Path) -> Result<()> {
    let mut nonce = [0; 32];
    getrandom::fill(&mut nonce).map_err(|_| StoreError::Closed)?;
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .map_err(io_error)?;
    file.write_all(&cbor::encode(
        &reference(Some(Digest::from_bytes(nonce))),
        &Limits::default(),
    )?)
    .and_then(|()| file.sync_all())
    .map_err(io_error)?;
    sync_parent(path)
}

impl Paired {
    fn log(&self) -> &redo::Log {
        self.0.log.as_ref().expect("paired authority")
    }

    fn check(&self, key: &BlobKey) -> std::result::Result<(), BlobError> {
        if key.namespace() == self.0.namespace {
            Ok(())
        } else {
            Err(BlobError::Invalid)
        }
    }

    async fn exclusive(
        &self,
        action: impl FnOnce(&redo::Log) -> Result<()> + Send + 'static,
    ) -> std::result::Result<(), BlobError> {
        let local = self.0.clone();
        spawn_blocking(move || {
            let _writer = local.writer.lock().map_err(|_| BlobError::Unavailable)?;
            if local.lock().map_err(|_| BlobError::Unavailable)?.is_none() {
                return Err(BlobError::Unavailable);
            }
            action(local.log.as_ref().ok_or(BlobError::Unavailable)?)
                .map_err(|_| BlobError::Unavailable)
        })
        .await
        .map_err(|_| BlobError::Unavailable)?
    }

    async fn existing(&self, key: &BlobKey, data: &[u8]) -> std::result::Result<bool, BlobError> {
        match self.log().files.length(key).await {
            Ok(n) if n != data.len() as u64 => return Err(BlobError::Corrupt),
            Ok(_) => {},
            Err(BlobError::Missing) => return Ok(false),
            Err(e) => return Err(e),
        }
        let mut sink = BlobSink {
            limit: data.len(),
            bytes: Vec::new(),
        };
        self.log().files.read(key, &mut sink).await?;
        if sink.bytes != data {
            return Err(BlobError::Corrupt);
        }
        Ok(true)
    }
}

impl BlobProvider for Paired {
    fn shares_log(&self, authority: &ExecutionAuthority) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(&authority.backend))
    }

    fn durability(&self) -> Durability {
        Durability::Durable
    }

    fn create<'a>(&'a self, key: &'a BlobKey, data: Vec<u8>) -> Transfer<'a, Creation> {
        Box::pin(async move {
            self.check(key)?;
            if hash_bytes(&data) != key.digest() {
                return Err(BlobError::Corrupt);
            }
            self.log().files.create(key, data).await
        })
    }

    fn prepare<'a>(&'a self, key: &'a BlobKey, data: Vec<u8>) -> Transfer<'a, Creation> {
        Box::pin(async move {
            self.check(key)?;
            let id = key.digest();
            if hash_bytes(&data) != id {
                return Err(BlobError::Corrupt);
            }
            if self.log().get(id)?.is_some() {
                return Ok(Creation::Existing);
            }
            // Verify any on-disk collision before admission. A standalone
            // writer could have linked the file but not yet flushed it: keep
            // the verified bytes in redo even in that case.
            let existing = self.existing(key, &data).await?;
            match self.log().insert(id, data) {
                Ok(_) if existing => Ok(Creation::Existing),
                Ok(created) => Ok(created),
                Err(data) => self.log().files.create(key, data).await,
            }
        })
    }

    fn flush(&self) -> Transfer<'_, ()> {
        Box::pin(self.exclusive(redo::Log::flush))
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        Box::pin(async move {
            self.check(key)?;
            if let Some(data) = self.log().get(key.digest())? {
                return Ok(data.len() as u64);
            }
            self.log().files.length(key).await
        })
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        Box::pin(async move {
            self.check(key)?;
            if let Some(data) = self.log().get(key.digest())? {
                return sink.push(&data);
            }
            self.log().files.read(key, sink).await
        })
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        Box::pin(async move {
            self.check(key)?;
            let key = key.clone();
            self.exclusive(move |log| log.remove(&key)).await
        })
    }

    fn candidates<'a>(&'a self, page: &'a BlobPage) -> Transfer<'a, Vec<Digest>> {
        Box::pin(async move {
            self.check(&page.lower)?;
            self.flush().await?;
            self.log().files.candidates(page).await
        })
    }
}
