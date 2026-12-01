//! Frozen white-box unit tests for `document.rs`. Wired in via `#[path]`
//! from `document.rs` so they can chmod a-w alongside `tests/`. Has access to
//! private items in this module via `use super::*;`.
//!
//! The bias-resistant gate is `tests/document_sync.rs`; these are for internal
//! checks the public API cannot reach (broadcast id-tagging, observe_update
//! subscription lifetime, debounce coalescing). Un-freeze with chmod +w
//! before editing.

use std::sync::Arc;
use std::time::Duration;

#[allow(unused_imports)]
use super::*;
use crate::protocol::Body;
use crate::test_support::CountingStorage;
use yrs::updates::decoder::Decode;
use yrs::{Doc, GetString, Text, Transact, Update, WriteTxn};

// RETIRED (Phase 10): broadcast entries are NOT id-tagged. Echo-skip is structural
// `Document::join` gives each connection its own broadcast::Sender and fan-out
// skips the originating ConnectionId. No-self-echo is covered by
// tests/document_sync.rs::{two_clients_converge_via_document,
// awareness_updates_fan_out_to_peers}.

const WINDOW: Duration = Duration::from_millis(500);

/// A document named "d" over counting storage, saving `WINDOW` after its last change.
async fn open_counted() -> (Arc<CountingStorage>, Arc<Document>) {
    let storage = Arc::new(CountingStorage::new());
    let doc = Document::open_with_debounce("d".into(), storage.clone(), WINDOW)
        .await
        .expect("open");
    (storage, doc)
}

/// The text `type_into` wrote, as storage last saved it.
async fn stored_text(storage: &CountingStorage) -> String {
    let bytes = storage.fetch("d").await.expect("fetch").expect("stored");
    let doc = Doc::new();
    let text = doc.get_or_insert_text("t");
    doc.transact_mut()
        .apply_update(Update::decode_v1(&bytes).expect("decode"))
        .expect("apply");
    let stored = text.get_string(&doc.transact());
    stored
}

/// Moves time past one window and lets the persist task run.
async fn settle() {
    tokio::time::advance(WINDOW + Duration::from_millis(10)).await;
    tokio::task::yield_now().await;
}

#[tokio::test(start_paused = true)]
async fn update_observe_subscription_outlives_first_callback() {
    let (storage, doc) = open_counted().await;

    // Two separate write+settle cycles. Mutate the inner Doc DIRECTLY (not via
    // handle()), so persistence can only fire through the retained observer.
    for _ in 0..2 {
        type_into(&doc, "x");
        settle().await;
    }

    assert_eq!(
        storage.stores(),
        2,
        "observer must persist each update cycle; a store on the 2nd cycle proves \
         the observe_update_v1 subscription outlived the first callback"
    );
}

#[tokio::test]
async fn sync_step1_reflects_current_state() {
    let (_storage, doc) = open_counted().await;

    // Fresh doc: its state vector encodes to the empty-vector sentinel.
    let Body::SyncStep1(sv_empty) = doc.sync_step1() else {
        panic!("sync_step1 must return SyncStep1");
    };

    type_into(&doc, "hello");

    // After a write the state vector must advance, so a peer diffing against it
    // sees there is state to send back.
    let Body::SyncStep1(sv_after) = doc.sync_step1() else {
        panic!("sync_step1 must return SyncStep1");
    };
    assert_ne!(
        sv_empty, sv_after,
        "sync_step1 must reflect current doc state so joiners return what we lack"
    );
}

#[tokio::test(start_paused = true)]
async fn debounced_writes_coalesce_a_burst() {
    let (storage, doc) = open_counted().await;

    let (id, _rx) = doc.join();

    // Fire three updates well inside the debounce window. The exact bytes do
    // not matter for this invariant. We assert ordering of timer effects, not
    // CRDT semantics.
    let step = Duration::from_millis(50);
    for _ in 0..3 {
        doc.handle(id, Body::Update(vec![1, 2, 3]))
            .await
            .expect("handle");
        tokio::time::advance(step).await;
    }

    // The burst is well under `WINDOW`, so still zero stores.
    assert_eq!(
        storage.stores(),
        0,
        "writes inside the debounce window must not flush"
    );

    // Past the window from the last update, the debounce must fire exactly once.
    settle().await;

    assert_eq!(
        storage.stores(),
        1,
        "a burst within the debounce window must coalesce to a single Storage::store"
    );
}

/// Writes into `doc` directly, as an applied update does.
fn type_into(doc: &Document, s: &str) {
    let aw = doc.awareness.lock();
    let mut txn = aw.doc().transact_mut();
    let text = txn.get_or_insert_text("t");
    text.push(&mut txn, s);
}

/// Saving when the last editor leaves retries a failed store, since the document is dropped
/// after.
#[tokio::test(start_paused = true)]
async fn leaving_retries_a_failed_save() {
    let (storage, doc) = open_counted().await;
    let (id, _rx) = doc.join();
    type_into(&doc, "x");

    storage.failures.store(2, Ordering::SeqCst);
    doc.leave(id).await.expect("save on leave");

    assert!(storage.fetch("d").await.expect("fetch").is_some());
}

/// A failed debounced save runs again after another window, with no new edit to prompt it.
#[tokio::test(start_paused = true)]
async fn a_failed_debounced_save_is_retried() {
    let (storage, doc) = open_counted().await;
    storage.failures.store(1, Ordering::SeqCst);
    type_into(&doc, "x");

    for _ in 0..2 {
        settle().await;
    }

    assert!(storage.fetch("d").await.expect("fetch").is_some());
}

/// The last editor leaving waits out a debounced save already in flight, so dropping the
/// document after can't cut that save short.
#[tokio::test(start_paused = true)]
async fn leaving_waits_for_a_save_in_flight() {
    let (storage, doc) = open_counted().await;
    let (id, _rx) = doc.join();
    storage.held.store(true, Ordering::SeqCst);
    type_into(&doc, "x");
    settle().await;

    let leaving = doc.leave(id);
    tokio::pin!(leaving);
    let waited = tokio::time::timeout(Duration::from_secs(1), &mut leaving).await;
    assert!(waited.is_err(), "leave waits for the save in flight");

    storage.release.notify_one();
    leaving.await.expect("save on leave");
    assert!(storage.fetch("d").await.expect("fetch").is_some());
}

/// Steady editing that never pauses for a whole window saves by the cap after its first
/// unsaved edit, and again by the cap after the next.
#[tokio::test(start_paused = true)]
async fn steady_editing_saves_by_the_cap() {
    let (storage, doc) = open_counted().await;

    let step = Duration::from_millis(300);
    let per_cap = (MAX_SAVE_DELAY.as_millis() / step.as_millis()) as usize + 1;
    for cap in 1..=2 {
        for _ in 0..per_cap {
            type_into(&doc, "x");
            tokio::time::advance(step).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(storage.stores(), cap, "a save per cap, none per edit");
        assert_eq!(stored_text(&storage).await, "x".repeat(cap * per_cap));
    }
}

/// A save that fails after edits arrived during it waits a window to retry, rather than
/// coming due at once on the cap those edits started.
#[tokio::test(start_paused = true)]
async fn a_failed_save_waits_a_window_to_retry() {
    let (storage, doc) = open_counted().await;
    storage.failures.store(1, Ordering::SeqCst);
    storage.held.store(true, Ordering::SeqCst);

    let step = Duration::from_millis(300);
    let steps = 2 * (MAX_SAVE_DELAY.as_millis() / step.as_millis()) as usize + 2;
    for _ in 0..steps {
        type_into(&doc, "x");
        tokio::time::advance(step).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(storage.stores(), 1, "the capped save is held");

    storage.release.notify_one();
    for _ in 0..3 {
        tokio::task::yield_now().await;
    }
    assert_eq!(storage.stores(), 1, "no retry before a window passes");

    storage.held.store(false, Ordering::SeqCst);
    settle().await;
    assert_eq!(storage.stores(), 2, "the retry runs after a window");
}
