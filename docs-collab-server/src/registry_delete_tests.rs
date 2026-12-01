//! A delete that lands while a document is still loading still stops it.

use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Notify;
use yrs::{ReadTxn, StateVector, Transact};

use super::*;
use crate::storage::MemoryStorage;

/// Storage whose first read returns the state it held, but only once `release` is notified,
/// so a delete can land in between.
struct HeldFirstFetch {
    inner: MemoryStorage,
    held: Mutex<Option<Vec<u8>>>,
    release: Notify,
}

#[async_trait]
impl Storage for HeldFirstFetch {
    async fn fetch(&self, name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        let held = self.held.lock().take();
        match held {
            Some(state) => {
                self.release.notified().await;
                Ok(Some(state))
            }
            None => self.inner.fetch(name).await,
        }
    }

    async fn store(&self, name: &str, state: &[u8]) -> Result<(), StorageError> {
        self.inner.store(name, state).await
    }

    async fn delete(&self, name: &str) -> Result<(), StorageError> {
        self.inner.delete(name).await
    }

    async fn ping(&self) -> Result<(), StorageError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_delete_during_a_load_refuses_the_loaded_document() {
    let storage = Arc::new(HeldFirstFetch {
        inner: MemoryStorage::new(),
        held: Mutex::new(Some(
            yrs::Doc::new()
                .transact()
                .encode_state_as_update_v1(&StateVector::default()),
        )),
        release: Notify::new(),
    });
    let registry = DocumentRegistry::new(storage.clone());
    let loading = {
        let registry = registry.clone();
        tokio::spawn(async move { registry.get_or_load("d").await })
    };
    tokio::task::yield_now().await;

    storage.delete("d").await.expect("delete");
    registry.discard("d").await;
    storage.release.notify_one();

    let loaded = loading.await.expect("the load task runs");
    assert!(
        matches!(loaded, Err(StorageError::Deleted)),
        "{:?}",
        loaded.map(|doc| doc.name().to_string())
    );
}
