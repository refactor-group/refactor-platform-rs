//! Management REST API for collaborative documents.
//!
//! Three operations: idempotent create (seeds an empty Yjs state for the name
//! when absent), a read of whether a document is empty, and delete (no-op when
//! absent), optionally only when empty. All are gated by a verbatim
//! shared-secret compare against the `Authorization` header, no `Bearer `
//! prefix. The `?format=json` query string is accepted and ignored.

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tracing::warn;
use yrs::{ReadTxn, StateVector, Transact};

use crate::content;
use crate::document::Document;
use crate::storage::StorageError;
use crate::ws::AppState;

/// Reject the request when the `Authorization` header does not match the
/// configured management secret byte-for-byte. Constant-time compare is not
/// used here intentionally: this endpoint is reached over an authenticated
/// internal gateway, and the secret is server-config (not user-derived).
fn check_auth(headers: &HeaderMap, expected: &str) -> Result<(), StatusCode> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .filter(|provided| *provided == expected)
        .map(|_| ())
        .ok_or(StatusCode::UNAUTHORIZED)
}

/// Encode an empty Yjs `Doc` as a v1 update so subsequent loads hydrate
/// cleanly. This matches what the document layer expects from `Storage::fetch`.
fn empty_yjs_seed() -> Vec<u8> {
    // Bind both so reverse drop order frees the txn before the doc, satisfying
    // the txn's borrow on `doc` across the encode call.
    let doc = yrs::Doc::new();
    let txn = doc.transact();
    txn.encode_state_as_update_v1(&StateVector::default())
}

pub async fn create_document(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    check_auth(&headers, &state.management_auth_key)?;

    // Fetch-then-seed so an existing document is not clobbered by the seed
    // bytes. Two concurrent POSTs converge on the same empty seed if both win
    // the race, since the seed is deterministic.
    match state.storage.fetch(&name).await {
        Ok(Some(_)) => Ok(StatusCode::OK),
        Ok(None) => match state.storage.store(&name, &empty_yjs_seed()).await {
            Ok(_) => Ok(StatusCode::CREATED),
            Err(e) => {
                warn!(name = %name, error = %e, "rest: seed store failed");
                Err(StatusCode::INTERNAL_SERVER_ERROR)
            }
        },
        Err(e) => {
            warn!(name = %name, error = %e, "rest: existence check failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

/// `{"empty": bool}`: whether the document holds nothing a person wrote. A loaded document is
/// judged with its unsaved edits; an absent or deleted one is empty. Never loads it.
pub async fn document_emptiness(
    State(state): State<AppState>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&headers, &state.management_auth_key)?;

    let empty = match state.registry.peek(&name) {
        Some(doc) => doc.is_discarded() || doc.is_empty(),
        None => match state.storage.fetch(&name).await {
            Ok(Some(bytes)) => content::state_is_empty(&bytes).map_err(|e| {
                warn!(name = %name, error = %e, "rest: stored state does not decode");
                StatusCode::INTERNAL_SERVER_ERROR
            })?,
            Ok(None) | Err(StorageError::Deleted) => true,
            Err(e) => {
                warn!(name = %name, error = %e, "rest: emptiness read failed");
                return Err(StatusCode::INTERNAL_SERVER_ERROR);
            }
        },
    };
    Ok(Json(json!({ "empty": empty })))
}

#[derive(Deserialize)]
pub struct DeleteParams {
    /// Delete only a document that holds nothing a person wrote; otherwise 409.
    #[serde(default)]
    if_empty: bool,
}

pub async fn delete_document(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Query(params): Query<DeleteParams>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    check_auth(&headers, &state.management_auth_key)?;

    // Held until the delete is done, so the copy judged empty stays the one every editor
    // shares and none loads a fresh one in between.
    let _judged = match params.if_empty {
        true => discard_if_empty(&state, &name).await?,
        false => None,
    };

    // Mark storage deleted first, so a load racing this call is refused and a save from the
    // live copy is ignored; then stop that copy and tell its editors. Idempotent.
    state.storage.delete(&name).await.map_err(|e| {
        warn!(name = %name, error = %e, "rest: delete failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    state.registry.discard(&name).await;
    Ok(StatusCode::NO_CONTENT)
}

/// Loads `name` and discards it if it is empty: the document it discarded, `None` when it was
/// already deleted, or a 409 when it holds content.
async fn discard_if_empty(
    state: &AppState,
    name: &str,
) -> Result<Option<Arc<Document>>, StatusCode> {
    match state.registry.get_or_load(name).await {
        Ok(doc) if doc.is_discarded() || doc.discard_if_empty().await => Ok(Some(doc)),
        Ok(_) => Err(StatusCode::CONFLICT),
        Err(StorageError::Deleted) => Ok(None),
        Err(e) => {
            warn!(name = %name, error = %e, "rest: load for a conditional delete failed");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}
