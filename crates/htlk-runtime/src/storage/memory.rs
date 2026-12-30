//! Process-local conformance provider.
use super::{BlobError, BlobKey, BlobProvider, BlobSink, Creation, Durability, Transfer};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

/// An ephemeral object store. Cloned handles share data.
#[derive(Default, Clone)]
pub struct MemoryBlobs {
    objects: Arc<Mutex<BTreeMap<BlobKey, Arc<[u8]>>>>,
}

impl MemoryBlobs {
    fn lookup(&self, key: &BlobKey) -> Result<Arc<[u8]>, BlobError> {
        self.objects
            .lock()
            .map_err(|_| BlobError::Unavailable)?
            .get(key)
            .cloned()
            .ok_or(BlobError::Missing)
    }
}

impl BlobProvider for MemoryBlobs {
    fn durability(&self) -> Durability {
        Durability::Ephemeral
    }

    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        Box::pin(async move {
            let bytes = Arc::from(bytes);
            let mut objects = self.objects.lock().map_err(|_| BlobError::Unavailable)?;
            if objects.contains_key(key) {
                return Ok(Creation::Existing);
            }
            objects.insert(key.clone(), bytes);
            Ok(Creation::Created)
        })
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        Box::pin(async move { Ok(self.lookup(key)?.len() as u64) })
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        Box::pin(async move { sink.push(&self.lookup(key)?) })
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        Box::pin(async move {
            self.objects
                .lock()
                .map_err(|_| BlobError::Unavailable)?
                .remove(key);
            Ok(())
        })
    }
}
