//! Portable execution handle. This constructor creates no SQL driver, worker
//! thread or administrative connection.
use super::{Connection, Store, StoreConfig, StoreError, StoreOptions, validate_config};
use crate::storage::PortableStore;
pub(super) mod lease;
mod resident;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) struct Handle {
    pub storage: PortableStore,
    resident: std::sync::Mutex<std::collections::VecDeque<Arc<crate::storage::RunView>>>,
    closed: AtomicBool,
}

impl Handle {
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }
}

impl Store {
    pub(crate) fn joint_publication(&self) -> bool {
        self.portable
            .as_ref()
            .is_some_and(|p| p.storage.joint_publication())
    }

    /// Bind the runtime services to an independently configured portable
    /// partition. Use the same codec budgets when constructing the runtime.
    ///
    /// # Errors
    /// Invalid page or resource limits, or mismatched codec budgets.
    pub fn portable(
        storage: PortableStore,
        config: StoreConfig,
        options: StoreOptions,
    ) -> Result<Self, StoreError> {
        validate_config(&config, &options)?;
        if config.limits.max_document_bytes != storage.limits().max_document_bytes
            || config.limits.max_depth != storage.limits().max_depth
        {
            return Err(StoreError::Invalid);
        }
        let mut store = Self::from_connection(Connection::disabled(), config, options);
        store.portable = Some(Arc::new(Handle {
            resident: Default::default(),
            storage,
            closed: AtomicBool::new(false),
        }));
        Ok(store)
    }

    pub(super) fn partition(&self) -> Result<Option<&Handle>, StoreError> {
        let handle = self.portable.as_deref();
        if handle.is_some_and(|h| h.closed.load(Ordering::Acquire)) {
            return Err(StoreError::Closed);
        }
        Ok(handle)
    }
}
