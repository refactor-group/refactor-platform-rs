//! A live, multi-connection collaborative document.
//!
//! Owns the `yrs::sync::Awareness` (which owns the `Doc`), a persistence handle,
//! and a per-connection fan-out so a sender never receives its own echo.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use bytes::Bytes;
use parking_lot::Mutex;
use tokio::sync::{broadcast, Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::{sleep, sleep_until, Instant};
use tracing::warn;
use yrs::sync::Awareness;
use yrs::updates::decoder::Decode;
use yrs::{ReadTxn, StateVector, Transact, Update};

use crate::content;
use crate::protocol::{Body, Frame};
use crate::registry::DocumentRegistry;
use crate::storage::{Storage, StorageError};

/// Stable per-connection identifier used to skip echo when fanning out frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(pub u64);

const BROADCAST_CAPACITY: usize = 256;

/// Longest steady editing goes unsaved: the debounce moves with each edit, so without a cap
/// a burst that never pauses would never save.
const MAX_SAVE_DELAY: Duration = Duration::from_secs(5);

/// How many times the save on leave is tried, since the document is dropped after.
const LEAVE_SAVE_ATTEMPTS: usize = 3;
const LEAVE_SAVE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Whether a save stores the state even when nothing changed since the last one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Save {
    Always,
    IfChanged,
}

/// Why a connection is refused a deleted document.
pub const DELETED: &str = "document deleted";

/// Shared state poked by `handle` (and by `observe_update_v1`) and read by the
/// persist task to decide when a coalesced store should fire.
struct PersistState {
    // When the oldest change not yet stored was made; `None` once it is stored.
    unsaved_since: Mutex<Option<Instant>>,
    last_change: Mutex<Option<Instant>>,
    notify: Notify,
    // Held from snapshot to store, so stores land in the order their snapshots were taken.
    saving: AsyncMutex<()>,
}

impl PersistState {
    fn new() -> Self {
        Self {
            unsaved_since: Mutex::new(None),
            last_change: Mutex::new(None),
            notify: Notify::new(),
            saving: AsyncMutex::new(()),
        }
    }

    /// Mark "something changed at `now`" and wake the persist task.
    fn poke(&self) {
        let now = Instant::now();
        self.unsaved_since.lock().get_or_insert(now);
        *self.last_change.lock() = Some(now);
        self.notify.notify_one();
    }

    /// When the pending save is due: `window` after the latest change, but no later than
    /// `MAX_SAVE_DELAY` (or `window`, if longer) after the oldest unsaved one. `None` when
    /// nothing is unsaved.
    fn save_due(&self, window: Duration) -> Option<Instant> {
        let since = (*self.unsaved_since.lock())?;
        let last = (*self.last_change.lock())?;
        Some((last + window).min(since + window.max(MAX_SAVE_DELAY)))
    }
}

/// Shared per-document state.
pub struct Document {
    name: String,
    awareness: Arc<Mutex<Awareness>>,
    conns: Mutex<HashMap<ConnectionId, broadcast::Sender<Bytes>>>,
    next_id: AtomicU64,
    storage: Arc<dyn Storage>,
    persist: Arc<PersistState>,
    // Retained for its side effect: dropping unsubscribes the update observer.
    _update_sub: yrs::Subscription,
    persist_task: Mutex<Option<JoinHandle<()>>>,
    // Set once the document is deleted: it stops applying updates and is never saved again.
    discarded: AtomicBool,
    // Empty when this `Document` was opened outside the registry. When set,
    // `Drop` self-removes the registry's cell iff `conns` is empty, so that an
    // idle, unjoined doc is auto-evicted as its last `Arc` is released.
    registry: Weak<DocumentRegistry>,
}

impl Document {
    /// Hydrate from storage and start the write-behind task. Uses the default
    /// debounce window for persistence.
    pub async fn open(name: String, storage: Arc<dyn Storage>) -> Result<Arc<Self>, StorageError> {
        Self::open_with_debounce(name, storage, Duration::from_millis(500)).await
    }

    /// Same as `open`, but pins the persist-debounce window. Tests use this
    /// to drive deterministic coalescing under `tokio::time::pause`.
    pub async fn open_with_debounce(
        name: String,
        storage: Arc<dyn Storage>,
        persist_debounce: Duration,
    ) -> Result<Arc<Self>, StorageError> {
        Self::open_in_registry(name, storage, persist_debounce, Weak::new()).await
    }

    /// Registry-aware constructor. The `Weak<DocumentRegistry>` is used in
    /// `Drop` to self-remove the registry's cell when this doc has no joined
    /// connections, so an unused entry is collected as soon as the last
    /// external `Arc<Document>` is released.
    pub(crate) async fn open_in_registry(
        name: String,
        storage: Arc<dyn Storage>,
        persist_debounce: Duration,
        registry: Weak<DocumentRegistry>,
    ) -> Result<Arc<Self>, StorageError> {
        let doc = yrs::Doc::new();

        if let Some(bytes) = storage.fetch(&name).await? {
            let upd = Update::decode_v1(&bytes)
                .map_err(|e| StorageError::Backend(format!("hydrate decode: {e}")))?;
            doc.transact_mut()
                .apply_update(upd)
                .map_err(|e| StorageError::Backend(format!("hydrate apply: {e}")))?;
        }

        let persist = Arc::new(PersistState::new());
        let persist_for_observer = persist.clone();
        let update_sub = doc
            .observe_update_v1(move |_txn, _ev| persist_for_observer.poke())
            .map_err(|e| StorageError::Backend(format!("observe_update_v1: {e}")))?;

        let awareness = Arc::new(Mutex::new(Awareness::new(doc)));

        let persist_task = tokio::spawn(persist_loop(
            name.clone(),
            awareness.clone(),
            storage.clone(),
            persist.clone(),
            persist_debounce,
        ));

        Ok(Arc::new(Self {
            name,
            awareness,
            conns: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            storage,
            persist,
            _update_sub: update_sub,
            persist_task: Mutex::new(Some(persist_task)),
            discarded: AtomicBool::new(false),
            registry,
        }))
    }

    /// Document name. Stable across the document's lifetime.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Register a new connection. The returned receiver yields wire-encoded
    /// `Frame`s from peer connections only; the sender's own frames are not
    /// delivered to its own receiver (echo-skip is per-connection by design,
    /// not a wire tag).
    pub fn join(self: &Arc<Self>) -> (ConnectionId, broadcast::Receiver<Bytes>) {
        let id = ConnectionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = broadcast::channel(BROADCAST_CAPACITY);
        self.conns.lock().insert(id, tx);
        (id, rx)
    }

    /// Drop the connection from the doc's roster. When it was the last one, save the edits
    /// still waiting on the debounce, retrying a failed save, since the document is dropped
    /// with it.
    pub async fn leave(&self, id: ConnectionId) -> Result<(), StorageError> {
        let last = {
            let mut conns = self.conns.lock();
            conns.remove(&id);
            conns.is_empty()
        };
        if !last {
            return Ok(());
        }
        for _ in 1..LEAVE_SAVE_ATTEMPTS {
            match self.save(Save::IfChanged).await {
                Ok(()) => return Ok(()),
                Err(e) => warn!(name = %self.name, error = %e, "save on leave failed; retrying"),
            }
            sleep(LEAVE_SAVE_RETRY_DELAY).await;
        }
        self.save(Save::IfChanged).await
    }

    /// Stop the document for good after it was deleted: drop its pending save unwritten and
    /// tell every joined connection it may no longer use it.
    pub async fn discard(&self) {
        self.discarded.store(true, Ordering::Release);
        self.stop().await;
    }

    /// [`discard`](Self::discard) the document only if it holds nothing a person wrote. It is
    /// judged and marked discarded under one lock, so no update lands in between. Returns
    /// whether it was discarded.
    pub async fn discard_if_empty(&self) -> bool {
        let empty = {
            let aw = self.awareness.lock();
            let empty = content::is_empty(&aw.doc().transact());
            if empty {
                self.discarded.store(true, Ordering::Release);
            }
            empty
        };
        if empty {
            self.stop().await;
        }
        empty
    }

    /// Whether the document holds nothing a person wrote, unsaved edits included.
    pub fn is_empty(&self) -> bool {
        content::is_empty(&self.awareness.lock().doc().transact())
    }

    async fn stop(&self) {
        let persist_task = self.persist_task.lock().take();
        if let Some(task) = persist_task {
            task.abort();
            let _ = task.await;
        }
        let denied = Frame {
            name: self.name.clone(),
            body: Body::PermissionDenied(DELETED.to_string()),
        }
        .encode();
        self.conns.lock().drain().for_each(|(_, tx)| {
            let _ = tx.send(denied.clone());
        });
    }

    /// Whether the document was deleted while loaded.
    pub fn is_discarded(&self) -> bool {
        self.discarded.load(Ordering::Acquire)
    }

    /// Apply a body sent by `from`. Returns reply frames the server must send
    /// back to `from` directly (sync replies, ack). Peer fan-out happens on
    /// the per-connection broadcast channels returned by `join`.
    pub async fn handle(&self, from: ConnectionId, body: Body) -> Result<Vec<Body>, StorageError> {
        if self.is_discarded() {
            return Ok(vec![Body::PermissionDenied(DELETED.to_string())]);
        }
        match body {
            Body::SyncStep1(client_sv) => Ok(vec![self.reply_step2(&client_sv)]),
            Body::SyncStep2(bytes) => {
                self.apply_update_bytes(&bytes);
                self.fan_out_to_peers(from, Body::Update(bytes));
                Ok(vec![])
            }
            Body::Update(bytes) => {
                self.apply_update_bytes(&bytes);
                self.fan_out_to_peers(from, Body::Update(bytes));
                Ok(vec![Body::SyncStatus(true)])
            }
            Body::Awareness(update) => {
                let _ = self.awareness.lock().apply_update(update.clone());
                self.fan_out_to_peers(from, Body::Awareness(update));
                Ok(vec![])
            }
            Body::AwarenessQuery => Ok(self.current_awareness_reply()),
            Body::AuthToken(_)
            | Body::Authenticated(_)
            | Body::PermissionDenied(_)
            | Body::Stateless(_)
            | Body::SyncStatus(_)
            | Body::Close => Ok(vec![]),
        }
    }

    /// Store the current state whether or not it changed. Used by eviction and the shutdown
    /// backstop; a deleted document is never saved.
    pub async fn flush(&self) -> Result<(), StorageError> {
        self.save(Save::Always).await
    }

    async fn save(&self, when: Save) -> Result<(), StorageError> {
        if self.is_discarded() {
            return Ok(());
        }
        save(
            &self.name,
            &self.awareness,
            &*self.storage,
            &self.persist,
            when,
        )
        .await
    }

    fn reply_step2(&self, client_sv: &StateVector) -> Body {
        let aw = self.awareness.lock();
        let txn = aw.doc().transact();
        let bytes = txn.encode_state_as_update_v1(client_sv);
        Body::SyncStep2(bytes)
    }

    pub(crate) fn current_awareness_reply(&self) -> Vec<Body> {
        let aw = self.awareness.lock();
        aw.update().ok().map(Body::Awareness).into_iter().collect()
    }

    /// The server's own `SyncStep1` (its current state vector). Sent to a
    /// joining client so the client replies `SyncStep2` with any state the
    /// server lacks, e.g. edits made while the client was disconnected.
    pub(crate) fn sync_step1(&self) -> Body {
        let aw = self.awareness.lock();
        let txn = aw.doc().transact();
        Body::SyncStep1(txn.state_vector())
    }

    /// Apply update bytes if they decode; never propagate decode/apply failure
    /// to the caller (a malformed Update is not a storage error, and the
    /// debounced persist must still treat the frame as a change signal).
    fn apply_update_bytes(&self, bytes: &[u8]) {
        let _ = Update::decode_v1(bytes)
            .map_err(|e| warn!(name = %self.name, error = %e, "update decode failed"))
            .and_then(|upd| {
                let aw = self.awareness.lock();
                // Checked under the lock `discard_if_empty` judges under, so an update never
                // lands in a document already judged empty.
                if self.is_discarded() {
                    return Ok(());
                }
                let applied = aw.doc().transact_mut().apply_update(upd);
                applied.map_err(|e| warn!(name = %self.name, error = %e, "apply_update failed"))
            });
        // Treat every Update/SyncStep2 as a state-touching event so the
        // debounced persist task fires even when the bytes were rejected by
        // the CRDT layer. The observer also pokes on a successful apply; the
        // redundancy is harmless because the persist task coalesces.
        self.persist.poke();
    }

    fn fan_out_to_peers(&self, from: ConnectionId, body: Body) {
        let frame_bytes = Frame {
            name: self.name.clone(),
            body,
        }
        .encode();
        let conns = self.conns.lock();
        conns
            .iter()
            .filter(|(id, _)| **id != from)
            .for_each(|(_, tx)| {
                let _ = tx.send(frame_bytes.clone());
            });
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        self.persist_task
            .lock()
            .take()
            .into_iter()
            .for_each(|h| h.abort());

        // Only self-remove from the registry when there are no joined
        // connections. A still-joined doc whose last external `Arc` happens
        // to drop is treated as "in use" so a subsequent `evict_now` still
        // sees the cell and reports it as present.
        self.conns
            .lock()
            .is_empty()
            .then(|| self.registry.upgrade())
            .flatten()
            .into_iter()
            .for_each(|reg| reg.forget(&self.name));
    }
}

/// Background coalescing write-behind: waits for the first poke, then sleeps
/// until `last_change + window`. If a fresher poke arrived during the sleep,
/// re-arms, up to `MAX_SAVE_DELAY` after the oldest unsaved change; then snapshots state
/// under the awareness lock, releases it, and stores. One burst inside `window`
/// coalesces to one store.
async fn persist_loop(
    name: String,
    awareness: Arc<Mutex<Awareness>>,
    storage: Arc<dyn Storage>,
    persist: Arc<PersistState>,
    window: Duration,
) {
    loop {
        persist.notify.notified().await;

        // Sleep until the save is due. A fresher poke moves the deadline forward,
        // up to the cap, so re-check after each sleep.
        loop {
            let next_deadline = persist.save_due(window).filter(|d| Instant::now() < *d);
            let Some(deadline) = next_deadline else { break };
            sleep_until(deadline).await;
        }

        // A failed store re-arms the debounce, so it is retried after another window.
        let _ = save(&name, &awareness, &*storage, &persist, Save::IfChanged)
            .await
            .map_err(|e| {
                warn!(name = %name, error = %e, "persist_loop store failed; retrying");
                persist.poke();
            });
    }
}

/// Store the whole current state. Changes are judged under the save lock, so a save that
/// waits out one in flight sees what it stored. A failed store leaves the document unsaved,
/// counted from now so a retry waits a window rather than coming due at once.
async fn save(
    name: &str,
    awareness: &Mutex<Awareness>,
    storage: &dyn Storage,
    persist: &PersistState,
    when: Save,
) -> Result<(), StorageError> {
    let _saving = persist.saving.lock().await;
    let unsaved = persist.unsaved_since.lock().take().is_some();
    if !unsaved && when == Save::IfChanged {
        return Ok(());
    }
    let bytes = {
        let aw = awareness.lock();
        let txn = aw.doc().transact();
        txn.encode_state_as_update_v1(&StateVector::default())
    };
    storage.store(name, &bytes).await.inspect_err(|_| {
        *persist.unsaved_since.lock() = Some(Instant::now());
    })
}

#[cfg(test)]
#[path = "document_tests.rs"]
mod tests;
