//! Deleting a document is for good: an editor holding it open is told and can't save, and no
//! later connection can load it or write it back, even with a token that is still valid. A
//! delete only if empty keeps a document anyone wrote in, saved or not. Leaving is not a
//! delete: the last editor's unsaved edits are saved as it goes.
//!
//! These tests boot the real router on an ephemeral port and speak the wire protocol over a
//! real socket with real HS256 tokens.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use docs_collab_server::storage::StorageError;
use docs_collab_server::{
    serve_until, AppState, Body, DocumentRegistry, Frame, JwtAuthenticator, MemoryStorage,
    ServeError, Storage,
};
use futures_util::{SinkExt, StreamExt};
use jsonwebtoken::{encode, EncodingKey, Header};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
use yrs::updates::decoder::Decode;
use yrs::{Doc, GetString, ReadTxn, StateVector, Text, Transact, Update};

const SECRET: &str = "document-delete-test-secret";
const MANAGEMENT_KEY: &str = "document-delete-management-key";
const SCOPE: &str = "org.rel.*";
const DOC: &str = "org.rel.cccccccc-0000-0000-0000-000000000000-v0";
const REPLY: Duration = Duration::from_secs(3);

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Mirrors `domain/src/jwt/claims.rs` so the token shape matches production.
#[derive(Serialize)]
struct Claims {
    exp: usize,
    iat: usize,
    ndf: usize,
    iss: String,
    sub: String,
    aud: String,
    #[serde(rename = "allowedDocumentNames")]
    allowed_document_names: Vec<String>,
}

fn mint() -> String {
    let now = Utc::now().timestamp() as usize;
    let claims = Claims {
        exp: (Utc::now() + ChronoDuration::hours(1)).timestamp() as usize,
        iat: now,
        ndf: now,
        iss: "https://refactorcoach.com".into(),
        sub: DOC.into(),
        aud: "tiptap_app_id_value".into(),
        allowed_document_names: vec![SCOPE.into()],
    };
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .expect("mint test token")
}

/// In-process server with the storage behind it. It runs until `stop` is sent or dropped.
struct TestServer {
    addr: std::net::SocketAddr,
    storage: Arc<dyn Storage>,
    stop: oneshot::Sender<()>,
    stopped: JoinHandle<Result<(), ServeError>>,
}

impl TestServer {
    /// Shuts the server down the way a signal does, returning once it has stopped.
    async fn shut_down(self) -> Result<(), ServeError> {
        let _ = self.stop.send(());
        self.stopped.await.expect("server task")
    }
}

/// Memory storage that fails its next `failures` stores.
struct FlakyStorage {
    inner: MemoryStorage,
    failures: AtomicUsize,
}

#[async_trait]
impl Storage for FlakyStorage {
    async fn fetch(&self, name: &str) -> Result<Option<Vec<u8>>, StorageError> {
        self.inner.fetch(name).await
    }

    async fn store(&self, name: &str, state: &[u8]) -> Result<(), StorageError> {
        match self
            .failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
        {
            Ok(_) => Err(StorageError::Backend("store failed".into())),
            Err(_) => self.inner.store(name, state).await,
        }
    }

    async fn delete(&self, name: &str) -> Result<(), StorageError> {
        self.inner.delete(name).await
    }

    async fn ping(&self) -> Result<(), StorageError> {
        self.inner.ping().await
    }
}

async fn start_server() -> TestServer {
    start_server_with(Arc::new(MemoryStorage::new())).await
}

async fn start_server_with(storage: Arc<dyn Storage>) -> TestServer {
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = AppState::new(
        DocumentRegistry::new(storage.clone()),
        storage.clone(),
        Arc::new(JwtAuthenticator::new(SECRET)),
        Arc::from(MANAGEMENT_KEY),
        shutdown_rx,
    );
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let (stop, stopped) = oneshot::channel::<()>();
    let stopped = tokio::spawn(serve_until(listener, state, shutdown_tx, async {
        let _ = stopped.await;
    }));
    TestServer {
        addr,
        storage,
        stop,
        stopped,
    }
}

async fn connect(server: &TestServer) -> Socket {
    let (ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/", server.addr))
        .await
        .expect("connect to in-process server");
    ws
}

async fn send(ws: &mut Socket, body: Body) {
    let bytes = Frame {
        name: DOC.into(),
        body,
    }
    .encode();
    ws.send(Message::Binary(bytes)).await.expect("send frame");
}

/// The next frame whose body `pick` accepts, skipping the rest, or `None` once the socket stays
/// quiet for `REPLY`.
async fn next_matching(ws: &mut Socket, pick: impl Fn(&Body) -> bool) -> Option<Body> {
    loop {
        let msg = match timeout(REPLY, ws.next()).await {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(e))) => panic!("socket error: {e}"),
            Ok(None) | Err(_) => return None,
        };
        if let Message::Binary(bytes) = msg {
            let body = Frame::decode(&bytes).expect("decode server frame").body;
            if pick(&body) {
                return Some(body);
            }
        }
    }
}

fn denied(body: &Body) -> bool {
    matches!(body, Body::PermissionDenied(_))
}

/// An update writing `text` into the shared document's `default` field.
fn update(text: &str) -> Body {
    let doc = Doc::new();
    let field = doc.get_or_insert_text("default");
    field.insert(&mut doc.transact_mut(), 0, text);
    let state = doc
        .transact()
        .encode_state_as_update_v1(&StateVector::default());
    Body::Update(state)
}

/// Opens `DOC` with a valid token and writes `text` into it, waiting for the server's ack.
async fn open_and_write(server: &TestServer, text: &str) -> Socket {
    let mut ws = connect(server).await;
    send(&mut ws, Body::AuthToken(mint())).await;
    let authed = next_matching(&mut ws, |b| matches!(b, Body::Authenticated(_))).await;
    assert!(authed.is_some(), "the token authenticates");
    send(&mut ws, update(text)).await;
    let acked = next_matching(&mut ws, |b| matches!(b, Body::SyncStatus(_))).await;
    assert!(acked.is_some(), "the write is acknowledged");
    ws
}

/// Sends `method` to `path` over plain HTTP, with the management key unless `anonymous`;
/// returns the status line and the body.
async fn request(
    server: &TestServer,
    method: &str,
    path: &str,
    anonymous: bool,
) -> (String, String) {
    let auth = match anonymous {
        true => String::new(),
        false => format!("Authorization: {MANAGEMENT_KEY}\r\n"),
    };
    let mut stream = TcpStream::connect(server.addr).await.expect("connect");
    stream
        .write_all(
            format!("{method} {path} HTTP/1.1\r\nHost: test\r\n{auth}Connection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .expect("send request");
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await.expect("read reply");
    let status = reply.lines().next().unwrap_or_default().to_string();
    let body = reply
        .split("\r\n\r\n")
        .nth(1)
        .unwrap_or_default()
        .to_string();
    (status, body)
}

/// Sends the management DELETE for `DOC`; returns the status line.
async fn delete(server: &TestServer) -> String {
    request(server, "DELETE", &format!("/api/documents/{DOC}"), false)
        .await
        .0
}

/// Sends the DELETE for `DOC` that deletes it only if empty; returns the status line.
async fn delete_if_empty(server: &TestServer) -> String {
    request(
        server,
        "DELETE",
        &format!("/api/documents/{DOC}?format=json&if_empty=true"),
        false,
    )
    .await
    .0
}

/// What the server says about whether `name` is empty.
async fn emptiness(server: &TestServer, name: &str) -> String {
    let (status, body) = request(server, "GET", &format!("/api/documents/{name}"), false).await;
    assert!(status.contains("200"), "{status}");
    body
}

/// Opens `DOC` with a valid token and syncs, as an editor does, writing nothing.
async fn open_only(server: &TestServer) -> Socket {
    let mut ws = connect(server).await;
    send(&mut ws, Body::AuthToken(mint())).await;
    let authed = next_matching(&mut ws, |b| matches!(b, Body::Authenticated(_))).await;
    assert!(authed.is_some(), "the token authenticates");
    send(&mut ws, Body::SyncStep1(StateVector::default())).await;
    let synced = next_matching(&mut ws, |b| matches!(b, Body::SyncStep2(_))).await;
    assert!(synced.is_some(), "the document syncs");
    ws
}

/// The text stored for `DOC`, if storage still serves it.
async fn stored_text(server: &TestServer) -> Result<Option<String>, StorageError> {
    let bytes = server.storage.fetch(DOC).await?;
    Ok(bytes.map(|bytes| {
        let doc = Doc::new();
        let field = doc.get_or_insert_text("default");
        doc.transact_mut()
            .apply_update(Update::decode_v1(&bytes).expect("decode stored state"))
            .expect("apply stored state");
        let text = field.get_string(&doc.transact());
        text
    }))
}

/// An editor holding the document open is told it was deleted, and nothing it writes after
/// is saved.
#[tokio::test]
async fn an_open_editor_is_told_and_cannot_save_after_a_delete() {
    let server = start_server().await;
    let mut editor = open_and_write(&server, "notes").await;

    assert!(delete(&server).await.contains("204"), "the delete succeeds");
    let told = next_matching(&mut editor, denied).await;
    assert!(told.is_some(), "the open editor is told");

    send(&mut editor, update("written after the delete")).await;
    let refused = next_matching(&mut editor, denied).await;
    assert!(refused.is_some(), "a later write is refused");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        matches!(stored_text(&server).await, Err(StorageError::Deleted)),
        "nothing is saved back"
    );
}

/// A new connection with a still-valid token can't load the deleted document, so it can't
/// sync a local copy back into it.
#[tokio::test]
async fn a_deleted_document_cannot_be_opened_again() {
    let server = start_server().await;
    drop(open_and_write(&server, "notes").await);
    assert!(delete(&server).await.contains("204"), "the delete succeeds");

    let mut late = connect(&server).await;
    send(&mut late, Body::AuthToken(mint())).await;
    send(&mut late, update("a local copy")).await;
    let refused = next_matching(&mut late, denied).await;

    assert!(
        matches!(refused, Some(Body::PermissionDenied(ref reason)) if reason == "document deleted"),
        "{refused:?}"
    );
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        matches!(stored_text(&server).await, Err(StorageError::Deleted)),
        "the local copy is not saved"
    );
}

/// An editor's text counts as content before it is saved, so the conditional delete keeps
/// the document and the editor keeps writing.
#[tokio::test]
async fn unsaved_text_keeps_a_document_from_a_delete_if_empty() {
    let server = start_server().await;
    let mut editor = open_and_write(&server, "notes").await;

    assert_eq!(emptiness(&server, DOC).await, r#"{"empty":false}"#);
    assert!(delete_if_empty(&server).await.contains("409"), "it is kept");

    send(&mut editor, update("more")).await;
    let acked = next_matching(&mut editor, |b| matches!(b, Body::SyncStatus(_))).await;
    assert!(acked.is_some(), "the editor still writes");
}

/// Text already saved counts as content when no editor holds the document open.
#[tokio::test]
async fn saved_text_keeps_a_document_from_a_delete_if_empty() {
    let server = start_server().await;
    let editor = open_and_write(&server, "notes").await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    drop(editor);

    assert_eq!(emptiness(&server, DOC).await, r#"{"empty":false}"#);
    assert!(delete_if_empty(&server).await.contains("409"), "it is kept");
    assert_eq!(
        stored_text(&server).await.ok().flatten().as_deref(),
        Some("notes")
    );
}

/// Edits the last editor made just before leaving are saved, though their debounce never ran.
#[tokio::test]
async fn the_last_editor_leaving_saves_its_edits() {
    let server = start_server().await;
    drop(open_and_write(&server, "notes").await);

    let stored = timeout(REPLY, async {
        loop {
            match stored_text(&server).await.ok().flatten() {
                Some(text) => return text,
                None => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await;
    assert_eq!(stored.as_deref().ok(), Some("notes"));
}

/// Shutdown returns only after an open editor's save lands, retries included.
#[tokio::test]
async fn shutdown_waits_for_each_editor_to_save() {
    let server = start_server_with(Arc::new(FlakyStorage {
        inner: MemoryStorage::new(),
        failures: AtomicUsize::new(2),
    }))
    .await;
    let storage = server.storage.clone();
    let _editor = open_and_write(&server, "notes").await;

    server.shut_down().await.expect("clean shutdown");

    let stored = storage.fetch(DOC).await.expect("fetch");
    assert!(
        stored.is_some(),
        "the edits are saved before shutdown returns"
    );
}

/// A document only opened is empty: the conditional delete removes it and tells the editor.
#[tokio::test]
async fn a_document_only_opened_is_deleted_if_empty() {
    let server = start_server().await;
    let mut editor = open_only(&server).await;

    assert_eq!(emptiness(&server, DOC).await, r#"{"empty":true}"#);
    assert!(
        delete_if_empty(&server).await.contains("204"),
        "it is deleted"
    );

    let told = next_matching(&mut editor, denied).await;
    assert!(told.is_some(), "the open editor is told");
    assert!(matches!(
        stored_text(&server).await,
        Err(StorageError::Deleted)
    ));
}

/// A document never stored is empty, and reading it needs the management key.
#[tokio::test]
async fn an_unknown_document_is_empty_to_the_management_key_only() {
    let server = start_server().await;
    let unknown = "org.rel.never-stored-v0";

    assert_eq!(emptiness(&server, unknown).await, r#"{"empty":true}"#);
    let (status, _) = request(&server, "GET", &format!("/api/documents/{unknown}"), true).await;
    assert!(status.contains("401"), "{status}");
}
