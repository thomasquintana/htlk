//! Durable Unix storage under a private directory. Cooperating writers lock
//! the directory itself, so an abandoned temporary name is always recoverable.
use super::{BlobError, BlobKey, BlobProvider, BlobSink, Creation, Durability, Transfer};
use super::{Blobs, PortableStore, authority::ExecutionAuthority};
use crate::{clock::CoordinatorClock, store::StoreError};
use htlk_executable::cbor::Limits;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{sync::Semaphore, task::spawn_blocking};

const PENDING: &str = ".htlk-pending";
type Directories = Mutex<BTreeSet<PathBuf>>;

impl PortableStore {
    /// Create a new exclusive Unix partition under a stable, private parent.
    /// Keep the `objects` and `authority` directories together across restarts.
    ///
    /// # Errors
    /// Rejects existing paths, invalid budgets and unavailable durable storage.
    /// Failed initialization can leave an incomplete directory; never reuse it.
    pub async fn create_local(
        root: impl AsRef<Path>,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
        limits: Limits,
    ) -> Result<Self, StoreError> {
        validate_partition(namespace, &limits)?;
        let root = root.as_ref().to_owned();
        let init = root.clone();
        spawn_blocking(move || initialize(&init))
            .await
            .map_err(|_| StoreError::Closed)??;
        let blobs = local_blobs(&root, namespace, &limits).await?;
        let authority =
            ExecutionAuthority::create_local(root.join("authority"), namespace, clock).await?;
        Self::new(authority, blobs, limits)
    }

    /// Reopen a local partition. Release all handles before opening it again.
    ///
    /// # Errors
    /// Rejects missing roots, competing owners, namespace mismatch, broken
    /// authority history or invalid limits. Does not initialize missing state.
    pub async fn open_local(
        root: impl AsRef<Path>,
        namespace: &str,
        clock: Arc<dyn CoordinatorClock>,
        limits: Limits,
    ) -> Result<Self, StoreError> {
        validate_partition(namespace, &limits)?;
        let root = root.as_ref();
        let blobs = local_blobs(root, namespace, &limits).await?;
        let authority =
            ExecutionAuthority::open_local(root.join("authority"), namespace, clock).await?;
        Self::new(authority, blobs, limits)
    }
}

fn initialize(root: &Path) -> Result<(), BlobError> {
    use std::os::unix::fs::DirBuilderExt;
    let path = std::path::absolute(root).map_err(io_error)?;
    let parent = path.parent().ok_or(BlobError::Invalid)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .map_err(io_error)?;
    fs::create_dir(path.join("objects")).map_err(io_error)?;
    sync(&path)?;
    flush_volume(parent)
}

fn validate_partition(namespace: &str, limits: &Limits) -> Result<(), StoreError> {
    limits.validate().map_err(StoreError::invalid)?;
    if !super::valid_namespace(namespace)
        || !(1..=isize::MAX as usize).contains(&limits.max_document_bytes)
    {
        return Err(StoreError::Invalid);
    }
    Ok(())
}

async fn local_blobs(root: &Path, namespace: &str, limits: &Limits) -> Result<Blobs, StoreError> {
    let path = root.to_owned();
    spawn_blocking(move || directory(&path))
        .await
        .map_err(|_| StoreError::Closed)??;
    let files = FileBlobs::open(root.join("objects")).await?;
    Ok(Blobs::new(
        namespace,
        Arc::new(files),
        limits.max_document_bytes,
    )?)
}

/// Local storage for filesystems supporting directory sync, hard links and
/// exclusive advisory locks. Only this adapter may modify the private root.
pub struct FileBlobs {
    root: PathBuf,
    workers: Arc<Semaphore>,
    synced: Arc<Directories>,
}

impl FileBlobs {
    // The log materializer runs on its own blocking thread. Sync every new
    // file and directory entry, then flush the volume once for the whole set.
    pub(super) fn materialize<'a>(
        &self,
        bodies: impl Iterator<Item = (BlobKey, &'a [u8])>,
    ) -> Result<(), BlobError> {
        let _lock = writer(&self.root)?;
        let mut parents = BTreeSet::new();
        for (key, data) in bodies {
            let (parent, path) = location(&self.root, &key, Some(&self.synced))?;
            if install(&self.root, &path, data)? == Creation::Existing {
                verify(&path, data)?;
            }
            parents.insert(parent);
        }
        for parent in parents {
            sync(&parent)?;
        }
        flush_volume(&self.root)
    }

    pub(super) fn remove_materialized(&self, key: &BlobKey) -> Result<(), BlobError> {
        remove(&self.root, key)
    }

    /// Open an existing, dedicated, host-protected directory on a blocking worker.
    /// The root and ancestors must remain stable for the handle's lifetime.
    ///
    /// # Errors
    /// Rejects symlink roots and unavailable locking or synchronization.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, BlobError> {
        let path = path.as_ref().to_owned();
        let root = spawn_blocking(move || {
            directory(&path)?;
            let root = fs::canonicalize(path).map_err(io_error)?;
            writer(&root)?;
            Ok::<_, BlobError>(root)
        })
        .await
        .map_err(|_| BlobError::Unavailable)??;
        Ok(Self {
            root,
            workers: Arc::new(Semaphore::new(16)),
            synced: Default::default(),
        })
    }

    async fn blocking<T: Send + 'static>(
        &self,
        key: &BlobKey,
        work: impl FnOnce(&Path, &BlobKey) -> Result<T, BlobError> + Send + 'static,
    ) -> Result<T, BlobError> {
        let permit = self
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| BlobError::Unavailable)?;
        let key = key.clone();
        let root = self.root.clone();
        spawn_blocking(move || {
            let _permit = permit;
            work(&root, &key)
        })
        .await
        .map_err(|_| BlobError::Unavailable)?
    }
}

fn io_error(error: io::Error) -> BlobError {
    if error.kind() == io::ErrorKind::NotFound {
        BlobError::Missing
    } else {
        BlobError::Unavailable
    }
}

fn directory(path: &Path) -> Result<(), BlobError> {
    if !path.symlink_metadata().map_err(io_error)?.is_dir() {
        return Err(BlobError::Invalid);
    }
    Ok(())
}

// On Apple platforms sync_all requests a full device-cache flush. Issue
// POSIX fsync on each file and directory first, then one full flush on the
// same volume (hard-link publication cannot cross filesystem boundaries).
#[cfg(target_vendor = "apple")]
pub(super) fn persist(file: &File) -> io::Result<()> {
    nix::unistd::fsync(file).map_err(Into::into)
}

#[cfg(not(target_vendor = "apple"))]
pub(super) fn persist(file: &File) -> io::Result<()> {
    file.sync_all()
}

fn sync(path: &Path) -> Result<(), BlobError> {
    File::open(path).and_then(|f| persist(&f)).map_err(io_error)
}

fn flush_volume(path: &Path) -> Result<(), BlobError> {
    File::open(path)
        .and_then(|f| f.sync_all())
        .map_err(io_error)
}

fn unlink(path: &Path) -> Result<(), BlobError> {
    match fs::remove_file(path).map_err(io_error) {
        Err(BlobError::Missing) => Ok(()),
        result => result,
    }
}

fn writer(root: &Path) -> Result<File, BlobError> {
    let lock = File::open(root).map_err(io_error)?;
    lock.lock().map_err(io_error)?;
    // A missing scratch link needs no directory write. An abandoned one can
    // be cleaned again after a crash; it never names an accepted object.
    unlink(&root.join(PENDING))?;
    Ok(lock)
}

// Cooperating handles never unlink directories. Only remember a component
// after syncing its parent, including on the first encounter after restart.
// Still check its file type on every access.
fn ensure(parent: &Path, child: &Path, synced: &Directories) -> Result<(), BlobError> {
    let mut known = synced.lock().map_err(|_| BlobError::Unavailable)?;
    if !known.contains(child) {
        match fs::create_dir(child) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                return Err(io_error(error));
            },
            _ => {},
        }
        directory(child)?;
        sync(parent)?;
        if known.len() >= 1024 {
            known.clear();
        }
        known.insert(child.to_owned());
        return Ok(());
    }
    directory(child)
}

fn object_directory(
    root: &Path,
    key: &BlobKey,
    shard: &str,
    create: Option<&Directories>,
) -> Result<PathBuf, BlobError> {
    // Case-folding volumes must not alias two distinct namespace strings.
    let mut namespace = String::new();
    for byte in key.namespace().bytes() {
        use std::fmt::Write as _;
        write!(namespace, "{byte:02x}").expect("string writes cannot fail");
    }
    let mut dir = root.to_owned();
    let (prefix, suffix) = namespace.split_at(namespace.len().min(128));
    for name in [format!("n{prefix}"), format!("o{suffix}"), shard.into()] {
        let child = dir.join(name);
        if let Some(synced) = create {
            ensure(&dir, &child, synced)?;
        } else {
            directory(&child)?;
        }
        dir = child;
    }
    Ok(dir)
}

fn location(
    root: &Path,
    key: &BlobKey,
    create: Option<&Directories>,
) -> Result<(PathBuf, PathBuf), BlobError> {
    let digest = key.digest().to_string();
    let hex = &digest["sha256:".len()..];
    let dir = object_directory(root, key, &hex[..2], create)?;
    let file = dir.join(hex);
    match file.symlink_metadata() {
        Ok(meta) if meta.is_file() => {},
        Ok(_) => return Err(BlobError::Invalid),
        Err(error) if create.is_some() && error.kind() == io::ErrorKind::NotFound => {},
        Err(error) => return Err(io_error(error)),
    }
    Ok((dir, file))
}

fn publish(
    root: &Path,
    key: &BlobKey,
    bytes: &[u8],
    synced: &Directories,
) -> Result<Creation, BlobError> {
    let _lock = writer(root)?;
    let (parent, path) = location(root, key, Some(synced))?;
    // An interrupted link may be visible but not yet durable. Synchronize
    // its directory again before reporting reuse; Blobs verifies the bytes.
    let outcome = install(root, &path, bytes)?;
    sync(&parent)?;
    Ok(outcome)
}

fn verify(path: &Path, data: &[u8]) -> Result<(), BlobError> {
    let file = File::open(path).map_err(io_error)?;
    let mut existing = Vec::new();
    file.take(data.len() as u64 + 1)
        .read_to_end(&mut existing)
        .map_err(io_error)?;
    if existing != data {
        return Err(BlobError::Corrupt);
    }
    Ok(())
}

fn install(root: &Path, path: &Path, data: &[u8]) -> Result<Creation, BlobError> {
    if path.try_exists().map_err(io_error)? {
        return Ok(Creation::Existing);
    }
    link(root, path, data)
}

fn link(root: &Path, path: &Path, bytes: &[u8]) -> Result<Creation, BlobError> {
    let temp = root.join(PENDING);
    let mut file = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)
        .map_err(io_error)?;
    let result = file
        .write_all(bytes)
        .and_then(|()| persist(&file))
        .and_then(|()| fs::hard_link(&temp, path));
    unlink(&temp)?;
    // Only the final hard link is needed for recovery. A surviving scratch
    // link is harmless and is removed by the next writer.
    let outcome = match result {
        Ok(()) => Creation::Created,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Creation::Existing,
        Err(error) => return Err(io_error(error)),
    };
    Ok(outcome)
}

fn candidate(entry: fs::DirEntry, shard: &str) -> Result<super::Digest, BlobError> {
    let name = entry.file_name();
    let hex = name.to_str().ok_or(BlobError::Corrupt)?;
    if !hex.starts_with(shard) || !entry.file_type().map_err(io_error)?.is_file() {
        return Err(BlobError::Invalid);
    }
    format!("sha256:{hex}")
        .parse()
        .map_err(|_| BlobError::Corrupt)
}

fn candidates(
    root: &Path,
    key: &BlobKey,
    exclusive: bool,
    limit: usize,
) -> Result<Vec<super::Digest>, BlobError> {
    // Directory enumeration is unordered. Keep just the smallest remaining
    // digests and finish the last shard before returning a continuation.
    let mut page = BTreeSet::new();
    for byte in key.digest().as_bytes()[0]..=255 {
        let shard = format!("{byte:02x}");
        let dir = match object_directory(root, key, &shard, None) {
            Err(BlobError::Missing) => continue,
            other => other?,
        };
        scan_shard(
            &dir,
            &shard,
            exclusive.then_some(key.digest()),
            limit,
            &mut page,
        )?;
        if page.len() == limit {
            break;
        }
    }
    Ok(page.into_iter().collect())
}

fn scan_shard(
    dir: &Path,
    shard: &str,
    after: Option<super::Digest>,
    limit: usize,
    page: &mut BTreeSet<super::Digest>,
) -> Result<(), BlobError> {
    for entry in fs::read_dir(dir).map_err(io_error)? {
        let id = candidate(entry.map_err(io_error)?, shard)?;
        if Some(id) > after {
            page.insert(id);
            if page.len() > limit {
                page.pop_last();
            }
        }
    }
    Ok(())
}

impl BlobProvider for FileBlobs {
    fn candidates<'a>(&'a self, page: &'a super::BlobPage) -> Transfer<'a, Vec<super::Digest>> {
        let (exclusive, limit) = (page.exclusive, page.limit());
        Box::pin(self.blocking(&page.lower, move |root, key| {
            candidates(root, key, exclusive, limit)
        }))
    }

    fn durability(&self) -> Durability {
        Durability::Durable
    }

    #[cfg(target_vendor = "apple")]
    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        let synced = self.synced.clone();
        Box::pin(self.blocking(key, move |root, key| {
            let outcome = publish(root, key, &bytes, &synced)?;
            flush_volume(root)?;
            Ok(outcome)
        }))
    }

    #[cfg(not(target_vendor = "apple"))]
    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.prepare(key, bytes)
    }

    fn prepare<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        let synced = self.synced.clone();
        Box::pin(self.blocking(key, move |root, key| publish(root, key, &bytes, &synced)))
    }

    #[cfg(target_vendor = "apple")]
    fn flush(&self) -> Transfer<'_, ()> {
        let root = self.root.clone();
        Box::pin(async move {
            let permit = self
                .workers
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| BlobError::Unavailable)?;
            spawn_blocking(move || {
                let _permit = permit;
                flush_volume(&root)
            })
            .await
            .map_err(|_| BlobError::Unavailable)?
        })
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        Box::pin(self.blocking(key, |root, key| {
            Ok(location(root, key, None)?
                .1
                .metadata()
                .map_err(io_error)?
                .len())
        }))
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        Box::pin(async move {
            let limit = sink.remaining();
            sink.bytes = self
                .blocking(key, move |root, key| {
                    let file = File::open(location(root, key, None)?.1).map_err(io_error)?;
                    let mut bytes = Vec::new();
                    file.take(limit as u64 + 1)
                        .read_to_end(&mut bytes)
                        .map_err(io_error)?;
                    if bytes.len() > limit {
                        return Err(BlobError::Limit);
                    }
                    Ok(bytes)
                })
                .await?;
            Ok(())
        })
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        Box::pin(self.blocking(key, remove))
    }
}

fn remove(root: &Path, key: &BlobKey) -> Result<(), BlobError> {
    let _lock = writer(root)?;
    let (parent, path) = match location(root, key, None) {
        Err(BlobError::Missing) => return Ok(()),
        other => other?,
    };
    unlink(&path)?;
    flush_volume(&parent)
}
