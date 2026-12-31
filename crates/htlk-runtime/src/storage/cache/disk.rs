//! Disposable local verified bytes. No cache name is an authority reference.
use super::{BlobError, Digest, hash_bytes};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::task::spawn_blocking;

/// One private directory per security domain. Cache files are disposable and
/// discarded on reopen. Use a dedicated stable directory with no other writers.
#[derive(Clone)]
pub struct DiskCache(Arc<Mutex<Directory>>);

struct Directory {
    root: PathBuf,
    _lock: File,
    capacity: usize,
    used: usize,
    idle: Duration,
    entries: VecDeque<Entry>,
}

struct Entry {
    id: Digest,
    len: usize,
    touched: Instant,
}

impl DiskCache {
    /// Open a private, pre-existing cache directory. Clean abandoned cache files
    /// under an exclusive lock. Idle eviction runs on subsequent accesses.
    ///
    /// # Errors
    /// Invalid limits, a competing opener, symlink root or filesystem errors.
    pub async fn open(
        root: impl AsRef<Path>,
        capacity: usize,
        idle: Duration,
    ) -> Result<Self, BlobError> {
        if capacity == 0 || idle.is_zero() {
            return Err(BlobError::Invalid);
        }
        let root = root.as_ref().to_owned();
        let directory = spawn_blocking(move || Directory::open(root, capacity, idle))
            .await
            .map_err(|_| BlobError::Unavailable)?
            .map_err(|_| BlobError::Unavailable)?;
        Ok(Self(Arc::new(Mutex::new(directory))))
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Directory) -> Option<T> + Send + 'static,
    ) -> Option<T> {
        let state = self.0.clone();
        spawn_blocking(move || {
            let mut dir = state.lock().ok()?;
            dir.trim(0).ok()?;
            f(&mut dir)
        })
        .await
        .ok()
        .flatten()
    }

    /// Read verified bytes, treating damage, lost files and I/O errors as misses.
    pub async fn get(&self, id: Digest) -> Option<Vec<u8>> {
        self.run(move |dir| dir.get(id)).await
    }

    /// Best-effort admission. Invalid or oversized bytes are never retained.
    pub async fn put(&self, id: Digest, bytes: Arc<[u8]>) {
        if hash_bytes(&bytes) == id {
            self.run(move |dir| dir.put(id, &bytes).ok()).await;
        }
    }

    /// Drop cached data after logical expiry, independently of durable collection.
    pub async fn invalidate(&self, id: Digest) {
        self.run(move |dir| dir.remove(id).ok()).await;
    }
}

impl Directory {
    fn open(root: PathBuf, capacity: usize, idle: Duration) -> io::Result<Self> {
        if !root.symlink_metadata()?.is_dir() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = root.canonicalize()?;
        let marker = root.join(".htlk-cache");
        if marker.is_symlink() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(marker)?;
        lock.try_lock()?;
        clean(&root)?;
        Ok(Self {
            root,
            _lock: lock,
            capacity,
            used: 0,
            idle,
            entries: VecDeque::new(),
        })
    }

    fn path(&self, id: Digest) -> PathBuf {
        self.root
            .join(format!("htlk-{}.cache", &id.to_string()[7..]))
    }

    fn trim(&mut self, incoming: usize) -> io::Result<()> {
        for _ in 0..self.entries.len() {
            let entry = &self.entries[0];
            if entry.touched.elapsed() < self.idle && self.used <= self.capacity - incoming {
                break;
            }
            self.remove_at(0)?;
        }
        Ok(())
    }

    fn remove(&mut self, id: Digest) -> io::Result<()> {
        if let Some(pos) = self.entries.iter().position(|entry| entry.id == id) {
            self.remove_at(pos)?;
        }
        Ok(())
    }

    fn remove_at(&mut self, pos: usize) -> io::Result<()> {
        let id = self.entries[pos].id;
        match fs::remove_file(self.path(id)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {},
        }
        self.used -= self.entries.remove(pos).unwrap().len.max(1);
        Ok(())
    }

    fn get(&mut self, id: Digest) -> Option<Vec<u8>> {
        let pos = self.entries.iter().position(|e| e.id == id)?;
        let len = self.entries[pos].len;
        let bytes = read(&self.path(id), len);
        if let Ok(bytes) = bytes
            && hash_bytes(&bytes) == id
        {
            self.entries.remove(pos);
            self.entries.push_back(Entry {
                id,
                len,
                touched: Instant::now(),
            });
            return Some(bytes);
        }
        let _ = self.remove(id);
        None
    }

    fn put(&mut self, id: Digest, bytes: &[u8]) -> io::Result<()> {
        let charge = bytes.len().max(1);
        if charge > self.capacity || self.entries.iter().any(|e| e.id == id) {
            return Ok(());
        }
        self.trim(charge)?;
        let path = self.path(id);
        let mut file = File::create_new(path)?;
        self.entries.push_back(Entry {
            id,
            len: bytes.len(),
            touched: Instant::now(),
        });
        self.used += charge;
        // No reader can observe the file until the directory mutex is released.
        if let Err(error) = file.write_all(bytes) {
            self.remove(id)?;
            return Err(error);
        }
        Ok(())
    }
}

fn clean(root: &Path) -> io::Result<()> {
    for file in fs::read_dir(root)? {
        let file = file?;
        let name = file.file_name();
        let name = name.to_string_lossy();
        if let Some(hex) = name
            .strip_prefix("htlk-")
            .and_then(|n| n.strip_suffix(".cache"))
            && hex.len() == 64
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
        {
            fs::remove_file(file.path())?;
        }
    }
    Ok(())
}

fn read(path: &Path, len: usize) -> io::Result<Vec<u8>> {
    let meta = path.symlink_metadata()?;
    if !meta.is_file() || meta.len() != len as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::new();
    File::open(path)?.take(len as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[tokio::test]
#[cfg(unix)]
async fn symlinked_marker_cannot_authorize_cache_cleanup() {
    let root = std::env::temp_dir().join(format!("htlk-marker-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let data = root.join(format!("htlk-{}.cache", "0".repeat(64)));
    fs::write(&data, b"untouched").unwrap();
    std::os::unix::fs::symlink(&data, root.join(".htlk-cache")).unwrap();
    assert!(
        DiskCache::open(&root, 32, Duration::from_secs(1))
            .await
            .is_err()
    );
    assert_eq!(fs::read(&data).unwrap(), b"untouched");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cache_rejects_damage_and_respects_capacity_idle_and_exclusive_ownership() {
    let root = std::env::temp_dir().join(format!("htlk-cache-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let idle = Duration::from_secs(60);
    assert!(matches!(
        DiskCache::open(&root, 0, idle).await,
        Err(BlobError::Invalid)
    ));
    assert!(matches!(
        DiskCache::open(&root, 4, Duration::ZERO).await,
        Err(BlobError::Invalid)
    ));
    let cache = DiskCache::open(&root, 4, idle).await.unwrap();
    assert!(DiskCache::open(&root, 4, idle).await.is_err());
    let id = hash_bytes(b"123");
    let other = hash_bytes(b"45");
    cache.put(id, Arc::from(&b"123"[..])).await;
    assert_eq!(cache.get(id).await.unwrap(), b"123");
    cache.put(other, Arc::from(&b"45"[..])).await;
    assert!(cache.get(id).await.is_none());
    let path = cache.0.lock().unwrap().path(other);
    fs::write(&path, b"456").unwrap();
    assert!(cache.get(other).await.is_none());
    cache.put(other, Arc::from(&b"45"[..])).await;
    fs::write(&path, b"67").unwrap();
    assert!(cache.get(other).await.is_none());
    assert!(!path.exists());
    cache.put(other, Arc::from(&b"45"[..])).await;
    cache.0.lock().unwrap().entries[0].touched -= idle;
    assert!(cache.get(other).await.is_none());
    cache.put(other, Arc::from(&b"45"[..])).await;
    drop(cache);
    let reopened = DiskCache::open(&root, 4, idle).await.unwrap();
    assert!(!path.exists());
    reopened.invalidate(id).await;
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn lost_files_release_capacity_and_exact_size_entries_can_be_invalidated() {
    let root = std::env::temp_dir().join(format!("htlk-loss-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let idle = Duration::from_secs(60);
    let cache = DiskCache::open(&root, 4, idle).await.unwrap();
    let exact = hash_bytes(b"1234");
    let too_big = hash_bytes(b"12345");
    cache.put(too_big, Arc::from(&b"12345"[..])).await;
    assert!(cache.get(too_big).await.is_none());
    for _ in 0..2 {
        cache.put(exact, Arc::from(&b"1234"[..])).await;
    }
    assert_eq!(cache.get(exact).await.unwrap(), b"1234");
    let path = cache.0.lock().unwrap().path(exact);
    fs::remove_file(&path).unwrap();
    assert!(cache.get(exact).await.is_none());
    assert_eq!(cache.0.lock().unwrap().used, 0);
    cache.put(exact, Arc::from(&b"1234"[..])).await;
    cache.invalidate(exact).await;
    assert!(!path.exists());
    assert_eq!(cache.0.lock().unwrap().used, 0);
    assert!(
        DiskCache::open(root.join(".htlk-cache"), 4, idle)
            .await
            .is_err()
    );
    drop(cache);
    fs::remove_dir_all(root).unwrap();
}
