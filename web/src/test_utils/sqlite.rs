//! The app's real route table on in-memory SQLite, signed in as any fixture caller, with
//! local stand-ins for the external services it calls.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use axum::body::{to_bytes, Body, BodyDataStream, Bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use axum::Router;
use axum_login::{
    tower_sessions::{
        session::{Id as SessionId, Record},
        session_store, SessionManagerLayer, SessionStore,
    },
    AuthManagerLayerBuilder,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use domain::gateway::object_storage::{self, ObjectStore};
use domain::jobs::coaching_session_pending_reschedule::Sweep;
use domain::jobs::{Context as JobContext, Job};
use domain::test_utils::sqlite::fixture::{
    remove_roles, seed_content_free_session, seed_goal, seed_relationship_with_actions, IMG1_BYTES,
    IMG1_CONTENT_TYPE, PASSWORD,
};
use domain::test_utils::sqlite::read_back::{relationship_sessions, take_outbox_addressees};
use domain::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_fixture, Caller, Fixture,
};
use domain::user::Backend;
use domain::user_activity::{record, Activity, Recorder};
use domain::Id;
use futures::StreamExt;
use hmac::{Hmac, Mac};
use meeting_ai::traits::recording_bot;
use meeting_ai::types::recording::{Config as BotConfig, Filters, Info, Status as BotStatus};
use mockito::{Matcher, Mock, ServerGuard};
use sea_orm::DatabaseConnection;
use serde_json::{json, Value};
use service::config::Config;
use sha2::Sha256;
use time::Duration;
use tokio::sync::oneshot;
use tower::ServiceExt;
use tower_sessions::Expiry;

use crate::AppState;

const API_VERSION: &str = "1.0.0";

const JSON: (&str, &str) = ("content-type", "application/json");

/// The key Recall webhooks are signed with.
const WEBHOOK_KEY: &[u8] = b"access-test-webhook-key";

/// A `from_date`/`to_date` query wide enough to hold every seeded session.
pub(crate) const DATE_RANGE: &str = "from_date=2000-01-01&to_date=2100-01-01";

/// The matrix's "non-participants" for R1 and S1 data, all members of O1 except OUTSIDER.
pub(crate) const NON_PARTICIPANTS: [Caller; 5] = [
    Caller::Member,
    Caller::OtherCoach,
    Caller::Admin,
    Caller::Super,
    Caller::Outsider,
];

/// Every caller except O1's admin and the super admin.
pub(crate) const ALL_BUT_ADMINS: [Caller; 6] = [
    Caller::Coach,
    Caller::Coachee,
    Caller::OtherCoach,
    Caller::Member,
    Caller::Outsider,
    Caller::Removed,
];

/// A set of fixture ids, for comparing with what a request returned.
pub(crate) fn ids<const N: usize>(fixture_ids: [Id; N]) -> BTreeSet<Id> {
    fixture_ids.into_iter().collect()
}

/// Tiptap's per-document endpoint, for both create and delete.
const TIPTAP_DOCUMENT: &str = r"^/api/documents/[^/?]+\?format=json$";

/// One seeded fixture behind the production router, with a session cookie per caller.
pub(crate) struct TestApp {
    app: Router,
    db: Arc<DatabaseConnection>,
    sse: Arc<sse::Manager>,
    sessions: SessionBlobs,
    pub(crate) fixture: Fixture,
    cookies: HashMap<Caller, String>,
    stand_ins: StandIns,
    /// The app's activity recorder; signing a caller in notes their login here.
    pub(crate) user_activity: Arc<Recorder>,
}

/// A response: transport status, the raw body, and the body parsed (a JSON string when it is
/// not JSON).
pub(crate) struct Reply {
    pub(crate) status: StatusCode,
    pub(crate) bytes: Bytes,
    pub(crate) body: Value,
}

/// Tiptap and AssemblyAI answered by one local server, a local object store and a recording
/// bot that only keeps what it was asked.
///
/// Every Tiptap call succeeds. AssemblyAI has no answer: the scan routes only need its key
/// set, and the server keeps a stray model call off the network. Email is only written to the
/// outbox, which no test sweeps, so Resend is never called.
struct StandIns {
    server: ServerGuard,
    config: Config,
    store: Arc<dyn ObjectStore>,
    store_root: StoreRoot,
    bot: Arc<FakeBot>,
}

impl StandIns {
    async fn start() -> Self {
        let mut server = mockito::Server::new_async().await;
        for method in ["POST", "DELETE"] {
            tiptap_document(&mut server, method)
                .expect_at_least(0)
                .create_async()
                .await;
        }
        let store_root = StoreRoot::new();
        let config = config(&server.url(), &store_root);
        let store = object_storage::from_config(&config).expect("the local object store builds");
        Self {
            server,
            config,
            store,
            store_root,
            bot: Arc::default(),
        }
    }
}

/// What the recording bot provider was asked to do.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BotRequest {
    /// Send `bot_id` to `meeting_url` for `coaching_session_id`.
    Create {
        bot_id: String,
        meeting_url: String,
        coaching_session_id: Option<String>,
    },
    Stop {
        bot_id: String,
    },
}

/// Pauses the next bot send until released: `reached` fires once it is waiting.
struct Hold {
    reached: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

/// A recording bot provider that reaches no one: it numbers the bots it is asked to send and
/// keeps every request. A send can be held mid-dispatch.
#[derive(Default)]
struct FakeBot {
    sent: AtomicUsize,
    requests: Mutex<Vec<BotRequest>>,
    hold: Mutex<Option<Hold>>,
}

impl FakeBot {
    fn record(&self, request: BotRequest) {
        self.requests
            .lock()
            .expect("the bot request log locks")
            .push(request);
    }
}

fn bot_info(id: String, meeting_url: String) -> Info {
    Info {
        id,
        meeting_url,
        meeting_id: None,
        status: BotStatus::Pending,
        artifacts: None,
        error_message: None,
        end_reason: None,
        outputs: vec![],
        status_history: vec![],
    }
}

#[async_trait]
impl recording_bot::Provider for FakeBot {
    async fn create_bot(&self, config: BotConfig) -> Result<Info, meeting_ai::Error> {
        let bot_id = format!("fake-bot-{}", self.sent.fetch_add(1, Ordering::SeqCst));
        let hold = self.hold.lock().expect("the bot hold locks").take();
        if let Some(Hold { reached, release }) = hold {
            let _ = reached.send(());
            let _ = release.await;
        }
        self.record(BotRequest::Create {
            bot_id: bot_id.clone(),
            meeting_url: config.meeting_url.clone(),
            coaching_session_id: config.provider_options.get("coaching_session_id").cloned(),
        });
        Ok(bot_info(bot_id, config.meeting_url))
    }

    async fn get_bot_status(&self, bot_id: &str) -> Result<Info, meeting_ai::Error> {
        Ok(bot_info(bot_id.to_string(), String::new()))
    }

    async fn stop_bot(&self, bot_id: &str) -> Result<(), meeting_ai::Error> {
        self.record(BotRequest::Stop {
            bot_id: bot_id.to_string(),
        });
        Ok(())
    }

    async fn list_bots(&self, _: Option<Filters>) -> Result<Vec<Info>, meeting_ai::Error> {
        Ok(vec![])
    }

    fn provider_id(&self) -> &str {
        "fake_bot"
    }
}

/// A Tiptap document call, answered with success.
fn tiptap_document(server: &mut ServerGuard, method: &str) -> Mock {
    server
        .mock(method, Matcher::Regex(TIPTAP_DOCUMENT.to_string()))
        .with_status(200)
}

/// A scratch directory for the local object store, removed when dropped.
struct StoreRoot(PathBuf);

impl StoreRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("access-test-{}", Id::new_v4()));
        std::fs::create_dir_all(&path).expect("the object store root is created");
        Self(path)
    }
}

impl Drop for StoreRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Reply {
    /// Ids of the envelope's `data`: the object's own id, or each element's. Panics when the
    /// reply carries no such data, as a refusal or a 204 does.
    pub(crate) fn ids(&self) -> BTreeSet<Id> {
        ids_in(&self.body["data"])
    }

    /// The reply's ids, or none when it was refused or has no body.
    fn ids_if_answered(&self) -> BTreeSet<Id> {
        if self.status.is_success() && !self.bytes.is_empty() {
            self.ids()
        } else {
            BTreeSet::new()
        }
    }
}

/// The one new id a create reply returned.
pub(crate) fn created_id(reply: &Reply) -> Id {
    let created: Vec<Id> = reply.ids().into_iter().collect();
    let [id] = created[..] else {
        panic!("one new id, got {created:?}");
    };
    id
}

/// Ids under each key of an object keyed by id, such as actions or goals per relationship.
pub(crate) fn ids_by_key(value: &Value) -> BTreeMap<Id, BTreeSet<Id>> {
    value
        .as_object()
        .expect("an object keyed by id")
        .iter()
        .map(|(key, items)| (key.parse().expect("an id key"), ids_in(items)))
        .collect()
}

/// A timestamp field of a response, as an instant.
pub(crate) fn instant(value: &Value) -> DateTime<FixedOffset> {
    value
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .unwrap_or_else(|| panic!("expected an RFC 3339 timestamp, got {value}"))
}

/// The instant `entry` holds under `field`, or `None` when it is `null`.
pub(crate) fn time(entry: &Value, field: &str) -> Option<DateTime<FixedOffset>> {
    let value = &entry[field];
    (!value.is_null()).then(|| instant(value))
}

/// The status of a refusal with the `details.reason` its `body` carries, empty when none.
pub(crate) fn refusal(status: StatusCode, body: &Value) -> (StatusCode, String) {
    let reason = body["details"]["reason"].as_str().unwrap_or_default();
    (status, reason.to_string())
}

/// The field names of a JSON object.
pub(crate) fn field_names(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .unwrap_or_else(|| panic!("an object, got {value}"))
        .keys()
        .map(String::as_str)
        .collect()
}

/// `caller`'s own `list`, such as `coaching_session_requests`.
pub(crate) fn own_list_path(app: &TestApp, caller: Caller, list: &str) -> String {
    format!("/users/{}/{list}", app.fixture.user(caller))
}

/// Cancels a content-free session of R1 as its coach; returns its id.
pub(crate) async fn cancelled_session(app: &mut TestApp) -> Id {
    let id = seed_content_free_session(app.db(), app.fixture.r1).await;
    let path = format!("/coaching_sessions/{id}");
    let reply = app.send(Caller::Coach, Method::DELETE, &path, None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    id
}

/// Records `activities` straight to the table, as a flush would.
pub(crate) async fn seed_activity(app: &TestApp, activities: &[Activity]) {
    record(app.db(), activities)
        .await
        .expect("the activity is recorded");
}

/// `days` from now, on the minute, as the routes take a start.
pub(crate) fn start_in(days: i64) -> String {
    (Utc::now() + TimeDelta::days(days))
        .format("%Y-%m-%dT%H:%M:00")
        .to_string()
}

/// The `id` of an object, or of every object in an array. Panics on anything else, and on
/// an array element with no valid id.
pub(crate) fn ids_in(value: &Value) -> BTreeSet<Id> {
    match value {
        Value::Array(items) => items.iter().map(|item| id_at(item, "id")).collect(),
        item => BTreeSet::from([id_at(item, "id")]),
    }
}

/// The id `item` holds under `field`. Panics, showing `item`, when it holds none.
pub(crate) fn id_at(item: &Value, field: &str) -> Id {
    item.get(field)
        .and_then(Value::as_str)
        .and_then(|id| id.parse().ok())
        .unwrap_or_else(|| panic!("an object with a valid `{field}`, got {item}"))
}

/// Asserts `relationships` is a non-empty list whose every row carries the emails of the
/// users in its `coach_id` and `coachee_id` seats.
pub(crate) fn assert_emails_follow_seats(fixture: &Fixture, relationships: &Value) {
    let email_in = |row: &Value, seat: &str| {
        let user = id_at(row, seat);
        fixture
            .users
            .iter()
            .find(|(_, id)| **id == user)
            .map(|(caller, _)| caller.email())
    };
    let rows = relationships.as_array().expect("a list of relationships");
    assert!(!rows.is_empty(), "no relationships listed");
    for row in rows {
        assert_eq!(
            (
                row["participants"][0]["email"].as_str(),
                row["participants"][1]["email"].as_str()
            ),
            (
                email_in(row, "coach_id").as_deref(),
                email_in(row, "coachee_id").as_deref()
            ),
            "{row}"
        );
    }
}

impl TestApp {
    pub(crate) async fn new() -> Self {
        let db = database().await;
        mirror_migration_defaults(&db).await;
        let db = Arc::new(db);
        let fixture = seed_fixture(&db).await;
        let stand_ins = StandIns::start().await;
        store_img1(&stand_ins, &fixture).await;
        let sse = Arc::new(sse::Manager::default());
        let sessions = SessionBlobs::default();
        let (app, user_activity) = app(&db, &stand_ins, &sse, &sessions);
        Self {
            app,
            db,
            sse,
            sessions,
            fixture,
            cookies: HashMap::new(),
            stand_ins,
            user_activity,
        }
    }

    pub(crate) fn db(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Expects exactly `hits` Tiptap document calls with `method` from here on; check with
    /// `assert_async`.
    pub(crate) async fn expect_tiptap(&mut self, method: &str, hits: usize) -> Mock {
        tiptap_document(&mut self.stand_ins.server, method)
            .expect(hits)
            .create_async()
            .await
    }

    /// Who had an email written to the outbox since the last call, sorted; the rows are
    /// removed as they are read.
    pub(crate) async fn take_emailed(&self) -> Vec<String> {
        take_outbox_addressees(self.db()).await
    }

    /// The recorder's one pending entry, taken; fails when there is not exactly one.
    pub(crate) fn only_noted(&self) -> Activity {
        let noted = self.user_activity.take();
        let [activity] = noted[..] else {
            panic!("one noted entry, got {noted:?}");
        };
        activity
    }

    /// Runs one tick of the pending reschedule sweep, which also re-sends owed invites.
    pub(crate) async fn run_pending_reschedule_sweep(&self) {
        let ctx = JobContext {
            db: self.db.clone(),
            config: self.stand_ins.config.clone(),
        };
        Sweep::from_config(&ctx.config)
            .run(&ctx)
            .await
            .expect("the sweep runs");
    }

    /// What the recording bot provider was asked since the last call, in order.
    pub(crate) fn take_bot_requests(&mut self) -> Vec<BotRequest> {
        std::mem::take(
            &mut *self
                .stand_ins
                .bot
                .requests
                .lock()
                .expect("the bot request log locks"),
        )
    }

    /// Holds the next bot send mid-dispatch; returns its `reached` signal and its release.
    pub(crate) fn hold_next_bot(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, on_reached) = oneshot::channel();
        let (release, on_release) = oneshot::channel();
        *self.stand_ins.bot.hold.lock().expect("the bot hold locks") = Some(Hold {
            reached,
            release: on_release,
        });
        (on_reached, release)
    }

    /// Signs `caller` in, so `send_signed_in` can send as them.
    pub(crate) async fn sign_in(&mut self, caller: Caller) {
        self.cookie(caller).await;
    }

    /// Sends a request as `caller`, who must already be signed in. Borrows the app shared,
    /// so several requests can be in flight at once.
    pub(crate) async fn send_signed_in(
        &self,
        caller: Caller,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Reply {
        let cookie = self
            .cookies
            .get(&caller)
            .unwrap_or_else(|| panic!("{caller:?} signs in first"));
        let body = body.map_or_else(Body::empty, |json| Body::from(json.to_string()));
        let response = self
            .respond(Some(cookie), method, path, &[JSON], body)
            .await;
        read_reply(response).await
    }

    /// One request: the status and the ids `data` returned. A refusal or an empty body has
    /// none; an answered request must carry an object or a list with valid ids.
    pub(crate) async fn expect(
        &mut self,
        caller: Caller,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, BTreeSet<Id>) {
        let reply = self.send(caller, method, path, body).await;
        (reply.status, reply.ids_if_answered())
    }

    /// Sends a request as `caller`, signing in first if needed.
    pub(crate) async fn send(
        &mut self,
        caller: Caller,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Reply {
        let body = body.map_or_else(Body::empty, |json| Body::from(json.to_string()));
        self.send_with(caller, method, path, &[JSON], body).await
    }

    /// Sends a request with no session cookie.
    pub(crate) async fn send_signed_out(&mut self, method: Method, path: &str) -> Reply {
        let response = self
            .respond(None, method, path, &[JSON], Body::empty())
            .await;
        read_reply(response).await
    }

    /// Sends a request as `caller` with `headers` and a raw `body`.
    pub(crate) async fn send_with(
        &mut self,
        caller: Caller,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Reply {
        let cookie = self.cookie(caller).await;
        let response = self
            .respond(Some(&cookie), method, path, headers, body)
            .await;
        read_reply(response).await
    }

    /// Opens `caller`'s event stream; the returned listener reads what reaches it.
    pub(crate) async fn listen(&mut self, caller: Caller) -> Listener {
        let cookie = self.cookie(caller).await;
        let response = self
            .respond(Some(&cookie), Method::GET, "/sse", &[], Body::empty())
            .await;
        assert_eq!(response.status(), StatusCode::OK, "{caller:?} listens");
        Listener(response.into_body().into_data_stream())
    }

    /// Delivers a Recall webhook, signed as Recall signs it; no one is signed in.
    pub(crate) async fn webhook(&mut self, event: &str, data: Value) -> StatusCode {
        let body = json!({ "event": event, "data": data }).to_string();
        let id = format!("msg_{}", Id::new_v4());
        let timestamp = Utc::now().timestamp().to_string();
        let mut mac =
            Hmac::<Sha256>::new_from_slice(WEBHOOK_KEY).expect("an HMAC key of any length");
        mac.update(format!("{id}.{timestamp}.{body}").as_bytes());
        let signature = format!("v1,{}", BASE64.encode(mac.finalize().into_bytes()));
        let headers = [
            JSON,
            ("svix-id", id.as_str()),
            ("svix-timestamp", timestamp.as_str()),
            ("svix-signature", signature.as_str()),
        ];
        self.respond(
            None,
            Method::POST,
            "/webhooks/recall_ai",
            &headers,
            Body::from(body),
        )
        .await
        .status()
    }
}

/// A caller's open event stream.
pub(crate) struct Listener(BodyDataStream);

impl Listener {
    /// The events already sent to this stream, as `(event type, data)`.
    pub(crate) async fn received(&mut self) -> Vec<(String, Value)> {
        let mut text = String::new();
        while let Ok(Some(chunk)) =
            tokio::time::timeout(StdDuration::from_millis(100), self.0.next()).await
        {
            text.push_str(&String::from_utf8_lossy(&chunk.expect("the stream reads")));
        }
        // One chunk can carry several events, so each blank-line-separated frame is read.
        text.split("\n\n")
            .filter_map(|frame| {
                let field = |name: &str| {
                    frame
                        .lines()
                        .find_map(|line| line.strip_prefix(name))
                        .map(str::trim)
                };
                Some((
                    field("event:")?.to_string(),
                    serde_json::from_str(field("data:")?).expect("event data is JSON"),
                ))
            })
            .collect()
    }

    /// The types of the events already sent to this stream.
    pub(crate) async fn received_types(&mut self) -> Vec<String> {
        self.received()
            .await
            .into_iter()
            .map(|(event, _)| event)
            .collect()
    }
}

/// A response read whole.
async fn read_reply(response: Response) -> Reply {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    Reply {
        status,
        body: serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned())),
        bytes,
    }
}

impl TestApp {
    /// GETs a streaming route as `caller`: the status and headers only. The body is never
    /// read, since a stream like `/sse` never ends.
    pub(crate) async fn open(&mut self, caller: Caller, path: &str) -> (StatusCode, HeaderMap) {
        let cookie = self.cookie(caller).await;
        let response = self
            .respond(Some(&cookie), Method::GET, path, &[], Body::empty())
            .await;
        (response.status(), response.headers().clone())
    }

    async fn respond(
        &self,
        cookie: Option<&str>,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        body: Body,
    ) -> Response {
        let mut request = Request::builder().uri(path).method(method);
        // A test that sets its own `x-version` replaces the default one.
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-version"))
        {
            request = request.header("x-version", API_VERSION);
        }
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(body).expect("the request builds");
        // Production serves with connect info; the throttled routes key on the peer address.
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 4000))));
        self.app
            .clone()
            .oneshot(request)
            .await
            .expect("the router answers")
    }

    async fn cookie(&mut self, caller: Caller) -> String {
        if let Some(cookie) = self.cookies.get(&caller) {
            return cookie.clone();
        }
        let cookie = self.sign_in_carrying(None, caller).await;
        self.cookies.insert(caller, cookie.clone());
        cookie
    }
}

/// Defaults, a local Tiptap signing key so collaboration tokens can be minted, and every
/// external service pointed at the stand-ins: Tiptap, Resend and AssemblyAI at `server_url`,
/// object storage on local disk under `store_root`.
fn config(server_url: &str, store_root: &StoreRoot) -> Config {
    let store_root = store_root.0.to_string_lossy();
    Config::from_args([
        "refactor-platform-rs",
        "--tiptap-jwt-signing-key=access-test-signing-key",
        "--tiptap-app-id=access-test",
        &format!("--tiptap-url={server_url}"),
        "--tiptap-auth-key=access-test-tiptap-key",
        &format!("--resend-base-url={server_url}"),
        "--resend-api-key=access-test-resend-key",
        "--frontend-base-url=https://app.access.test",
        "--assembly-ai-api-key=access-test-assembly-ai-key",
        &format!("--assembly-ai-llm-base-url={server_url}"),
        &format!(
            "--recall-ai-webhook-secret=whsec_{}",
            BASE64.encode(WEBHOOK_KEY)
        ),
        "--object-store-backend=local",
        &format!("--object-store-local-path={store_root}"),
    ])
}

/// Puts IMG1's bytes in the store at its storage key.
async fn store_img1(stand_ins: &StandIns, fixture: &Fixture) {
    let source = stand_ins.store_root.0.join("img1-upload");
    std::fs::write(&source, IMG1_BYTES).expect("IMG1's upload is written");
    stand_ins
        .store
        .put(&fixture.img1_storage_key, &source, IMG1_CONTENT_TYPE)
        .await
        .expect("IMG1 is stored");
}

/// The production route table behind the auth and session layers `init_server` adds, and
/// its activity recorder. The session store is in memory; production's lives in Postgres.
fn app(
    db: &Arc<DatabaseConnection>,
    stand_ins: &StandIns,
    sse_manager: &Arc<sse::Manager>,
    sessions: &SessionBlobs,
) -> (Router, Arc<Recorder>) {
    let sse_manager = Arc::clone(sse_manager);
    let events = domain::events::EventPublisher::new().with_handler(Arc::new(
        sse::SseDomainEventHandler::new(sse_manager.clone()),
    ));
    let app_state = AppState::new(
        service::AppState::new(stand_ins.config.clone(), db),
        sse_manager,
        events,
        Some(stand_ins.bot.clone()),
        None,
        Some(stand_ins.store.clone()),
    );
    let session_layer = SessionManagerLayer::new(sessions.clone())
        .with_secure(false)
        .with_expiry(Expiry::OnInactivity(Duration::days(1)))
        .with_always_save(true);
    let auth_layer = AuthManagerLayerBuilder::new(Backend::new(db), session_layer).build();
    let user_activity = Arc::clone(&app_state.user_activity);
    (
        crate::router::define_routes(app_state).layer(auth_layer),
        user_activity,
    )
}

/// An in-memory session store that keeps each record as MessagePack, the bytes production's
/// Postgres store writes, so tests can read sessions the way the active-users job does.
#[derive(Clone, Debug, Default)]
pub(crate) struct SessionBlobs(Arc<Mutex<HashMap<SessionId, Vec<u8>>>>);

impl SessionBlobs {
    /// Every unexpired session, as stored.
    pub(crate) fn unexpired(&self) -> Vec<Vec<u8>> {
        let now = time::OffsetDateTime::now_utc();
        self.0
            .lock()
            .expect("the session map is not poisoned")
            .values()
            .filter(|blob| decode(blob).is_ok_and(|record| record.expiry_date > now))
            .cloned()
            .collect()
    }
}

fn decode(blob: &[u8]) -> session_store::Result<Record> {
    rmp_serde::from_slice(blob).map_err(|e| session_store::Error::Decode(e.to_string()))
}

#[async_trait]
impl SessionStore for SessionBlobs {
    async fn save(&self, record: &Record) -> session_store::Result<()> {
        let blob =
            rmp_serde::to_vec(record).map_err(|e| session_store::Error::Encode(e.to_string()))?;
        self.0
            .lock()
            .expect("the session map is not poisoned")
            .insert(record.id, blob);
        Ok(())
    }

    async fn load(&self, id: &SessionId) -> session_store::Result<Option<Record>> {
        let blob = self
            .0
            .lock()
            .expect("the session map is not poisoned")
            .get(id)
            .cloned();
        let Some(blob) = blob else { return Ok(None) };
        let record = decode(&blob)?;
        Ok((record.expiry_date > time::OffsetDateTime::now_utc()).then_some(record))
    }

    async fn delete(&self, id: &SessionId) -> session_store::Result<()> {
        self.0
            .lock()
            .expect("the session map is not poisoned")
            .remove(id);
        Ok(())
    }
}

impl TestApp {
    /// The registry of open event streams.
    pub(crate) fn sse(&self) -> &sse::Manager {
        &self.sse
    }

    /// Every unexpired session, as production stores it.
    pub(crate) fn session_blobs(&self) -> Vec<Vec<u8>> {
        self.sessions.unexpired()
    }
}

impl TestApp {
    /// Posts `email` and `password` to `/login` with no session cookie; the status.
    pub(crate) async fn log_in(&self, email: &str, password: &str) -> StatusCode {
        self.post_login(None, email, password).await.status()
    }

    /// Signs `caller` in carrying `cookie`, if any; the session cookie the reply sets.
    pub(crate) async fn sign_in_carrying(&self, cookie: Option<&str>, caller: Caller) -> String {
        session_cookie(
            &self.post_login(cookie, &caller.email(), PASSWORD).await,
            caller,
        )
    }

    /// Posts `email` and `password` to `/login`, carrying `cookie` if any.
    async fn post_login(&self, cookie: Option<&str>, email: &str, password: &str) -> Response {
        let form = format!(
            "email={}&password={}",
            urlencoding::encode(email),
            urlencoding::encode(password)
        );
        self.respond(
            cookie,
            Method::POST,
            "/login",
            &[("content-type", "application/x-www-form-urlencoded")],
            Body::from(form),
        )
        .await
    }

    /// The status of `GET path` sent with `cookie`.
    pub(crate) async fn status_carrying(&self, cookie: &str, path: &str) -> StatusCode {
        self.respond(Some(cookie), Method::GET, path, &[], Body::empty())
            .await
            .status()
    }
}

/// The session cookie a successful sign-in by `caller` sets.
fn session_cookie(response: &Response, caller: Caller) -> String {
    assert_eq!(response.status(), StatusCode::OK, "{caller:?} signs in");
    response
        .headers()
        .get("set-cookie")
        .and_then(|cookie| cookie.to_str().ok())
        .expect("login sets a session cookie")
        .to_string()
}

/// `field` of every object in the array `value`, as ids. Panics when `value` is not an array
/// or an element holds no valid id under `field`.
pub(crate) fn field_ids(value: &Value, field: &str) -> BTreeSet<Id> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("an array, got {value}"))
        .iter()
        .map(|item| id_at(item, field))
        .collect()
}

/// What SUPER holds in O2, an organization SUPER has no role in.
pub(crate) struct SuperCoaching {
    pub(crate) relationship: Id,
    pub(crate) session: Id,
    /// Written by SUPER.
    pub(crate) goal: Id,
    /// Assigned to SUPER.
    pub(crate) own_action: Id,
    /// Every action of the session: SUPER's, OUTSIDER's and an unassigned one.
    pub(crate) actions: [Id; 3],
}

/// Makes SUPER the coach of OUTSIDER in O2, with one session, a goal and three actions.
pub(crate) async fn seed_super_coaching(app: &TestApp) -> SuperCoaching {
    let (db, fixture) = (app.db(), &app.fixture);
    let (super_admin, outsider) = (fixture.user(Caller::Super), fixture.user(Caller::Outsider));
    let (relationship, actions) =
        seed_relationship_with_actions(db, fixture.o2, super_admin, outsider).await;
    let sessions: Vec<Id> = relationship_sessions(db, relationship)
        .await
        .into_iter()
        .collect();
    let [session] = sessions[..] else {
        panic!("one session, got {sessions:?}");
    };
    SuperCoaching {
        relationship,
        session,
        goal: seed_goal(db, relationship, session, super_admin).await,
        own_action: actions[0],
        actions,
    }
}

/// COACH resends the invite at `path`; exactly COACH and COACHEE have it written to the outbox.
pub(crate) async fn assert_resend_mails_both(path: impl Fn(&TestApp) -> String) {
    let mut app = TestApp::new().await;
    let path = path(&app);
    app.take_emailed().await;

    let reply = app.send(Caller::Coach, Method::POST, &path, None).await;

    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    let mut expected = vec![Caller::Coach.email(), Caller::Coachee.email()];
    expected.sort();
    assert_eq!(app.take_emailed().await, expected);
}

/// COACH, holding no O1 role, resends the invite at `path`; refused, and nothing is written.
pub(crate) async fn assert_removed_coach_resend_refused(path: impl Fn(&TestApp) -> String) {
    let mut app = TestApp::new().await;
    let path = path(&app);
    let (coach, o1) = (app.fixture.user(Caller::Coach), app.fixture.o1);
    remove_roles(app.db(), coach, o1).await;
    app.take_emailed().await;

    let reply = app.send(Caller::Coach, Method::POST, &path, None).await;

    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(app.take_emailed().await, Vec::<String>::new());
}

/// Asserts the reply is the 409 naming REMOVED as the coachee who left O1.
pub(crate) fn assert_removed_coachee_not_a_member(app: &TestApp, reply: &Reply) {
    let body = &reply.body;
    assert_eq!(body["error"], "conflict", "{body}");
    assert_eq!(
        body["message"],
        "Your coachee is no longer a member of this organization. Re-add them to the organization first.",
        "{body}"
    );
    assert_eq!(
        body["details"]["reason"], "participant_not_a_member",
        "{body}"
    );
    assert_eq!(
        body["details"]["user_id"],
        app.fixture.user(Caller::Removed).to_string(),
        "{body}"
    );
    assert_eq!(
        body["details"]["organization_id"],
        app.fixture.o1.to_string(),
        "{body}"
    );
}

/// Each request, sent signed out, is refused with 401 and nobody is mailed.
pub(crate) async fn assert_signed_out_refused(
    requests: impl Fn(&TestApp) -> Vec<(Method, String)>,
) {
    let mut app = TestApp::new().await;
    app.take_emailed().await;

    for (method, path) in requests(&app) {
        let reply = app.send_signed_out(method.clone(), &path).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    assert_eq!(app.take_emailed().await, Vec::<String>::new());
}

/// `caller`'s GET of `path`, sent with an API version the server does not serve, is a 400.
pub(crate) async fn assert_unknown_api_version_refused(
    caller: Caller,
    path: impl Fn(&TestApp) -> String,
) {
    let mut app = TestApp::new().await;
    let path = path(&app);

    let reply = app
        .send_with(
            caller,
            Method::GET,
            &path,
            &[("x-version", "9.9.9")],
            Body::empty(),
        )
        .await;

    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        &reply.bytes[..],
        b"`x-version` header is not a valid API version"
    );
}

/// TRN-02, TRN-04 and TRN-06: every non-participant is refused each transcription read.
pub(crate) async fn assert_transcription_reads_refused(suffix: impl Fn(&TestApp) -> String) {
    let mut app = TestApp::new().await;
    let path = format!(
        "/coaching_sessions/{}/transcriptions{}",
        app.fixture.s1,
        suffix(&app)
    );

    for caller in NON_PARTICIPANTS {
        let reply = app.send(caller, Method::GET, &path, None).await;
        assert_eq!(reply.status, StatusCode::FORBIDDEN, "{caller:?}");
        assert_eq!(&reply.bytes[..], b"FORBIDDEN", "{caller:?}");
    }
}
