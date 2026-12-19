use axum::http::{
    header::{AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_TYPE},
    HeaderName, HeaderValue, Method,
};
use axum_login::{
    tower_sessions::{Expiry, SessionManagerLayer},
    AuthManagerLayerBuilder,
};
use domain::jobs::{
    action_due_reminder, coaching_session_image_purge, coaching_session_pending_reschedule,
    email_outbox, meeting_recording_stall, password_reset, session_reminder,
    transcript_analysis_effects, transcript_suggestions, user_activity, Scheduler,
};
use domain::transcript_suggestion::effect::{Effect, Effects};
use domain::transcript_suggestion::suggested_actions::SuggestedActions;
use domain::user::Backend;
use futures::future::join_all;
use sqlx::postgres::{PgPool, PgPoolOptions};
use tower_sessions::ExpiredDeletion;
use tower_sessions_sqlx_store::PostgresStore;

use self::error::WebErrorKind;
pub use self::error::{Error, Result};
use log::*;
use meeting_ai::traits::{recording_bot, transcription as transcription_trait};
use sea_orm::DatabaseConnection;
use service::config::{ApiVersion, Config};
use service::{SCHEMA, SESSION_POOL_MAX_CONNECTIONS};
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration as StdDuration;
use time::Duration;
use tokio::net::TcpListener;
use tokio::signal::{self, unix::SignalKind};
use tokio_util::sync::CancellationToken;
use tower_http::cors::{AllowOrigin, CorsLayer};

mod active_users;
mod controller;
mod error;
pub(crate) mod extractors;
pub(crate) mod middleware;
pub(crate) mod params;
mod router;
pub mod sse;
#[cfg(test)]
mod test_utils;

/// Web-layer application state that includes both infrastructure and domain concerns.
/// This wraps the service-level state and adds the event publisher for domain events.
#[derive(Clone)]
pub struct AppState {
    pub database_connection: Arc<DatabaseConnection>,
    pub config: Config,
    pub sse_manager: Arc<::sse::Manager>,
    pub event_publisher: Arc<domain::events::EventPublisher>,
    pub oauth_state_manager: meeting_auth::oauth::StateManager,
    pub recording_bot_provider: Option<Arc<dyn recording_bot::Provider>>,
    pub transcription_provider: Option<Arc<dyn transcription_trait::Provider>>,
    /// `None` when object storage is unconfigured, which the image endpoints report as 503.
    pub object_store: Option<Arc<dyn domain::gateway::object_storage::ObjectStore>>,
    /// Activity noted by requests, written to the database by the `user-activity` job.
    pub user_activity: Arc<domain::user_activity::Recorder>,
}

impl AppState {
    pub fn new(
        service_state: service::AppState,
        sse_manager: Arc<::sse::Manager>,
        event_publisher: domain::events::EventPublisher,
        recording_bot_provider: Option<Arc<dyn recording_bot::Provider>>,
        transcription_provider: Option<Arc<dyn transcription_trait::Provider>>,
        object_store: Option<Arc<dyn domain::gateway::object_storage::ObjectStore>>,
    ) -> Self {
        Self {
            database_connection: service_state.database_connection,
            config: service_state.config,
            sse_manager,
            event_publisher: Arc::new(event_publisher),
            oauth_state_manager: meeting_auth::oauth::StateManager::new(),
            recording_bot_provider,
            transcription_provider,
            object_store,
            user_activity: Arc::default(),
        }
    }

    pub fn db_conn_ref(&self) -> &DatabaseConnection {
        self.database_connection.as_ref()
    }
}

/// Opens the pool backing the session store, separate from SeaORM's.
///
/// Its connections come out of `db_max_connections`; see `service::init_database`.
///
/// SeaORM 2 runs on SQLx 0.9, but the newest published `tower-sessions-sqlx-store`
/// (0.15.0) takes a SQLx 0.8 `PgPool`, so the two cannot share a pool.
///
/// Replace with `db.get_postgres_connection_pool()` once a published
/// `tower-sessions-sqlx-store` depends on SQLx 0.9 AND a published `axum-login`
/// accepts its `tower-sessions` version (both already true on their `main`
/// branches). Then delete this function and web's direct `sqlx` 0.8 dependency.
async fn session_pool(config: &Config) -> Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(SESSION_POOL_MAX_CONNECTIONS)
        .acquire_timeout(StdDuration::from_secs(config.db_acquire_timeout_secs))
        .idle_timeout(StdDuration::from_secs(config.db_idle_timeout_secs))
        .max_lifetime(StdDuration::from_secs(config.db_max_lifetime_secs))
        .connect(config.database_url())
        .await
        .map_err(|err| {
            error!("Session store pool failed to connect: {err}");
            Error::Web(WebErrorKind::Other)
        })
}

/// How long in-flight requests and job runs get to finish after a shutdown signal.
/// Under Docker's 10-second stop timeout, so the process exits before it is killed.
const DRAIN_LIMIT: StdDuration = StdDuration::from_secs(8);

/// Resolves on SIGTERM, which `docker stop` sends, or on Ctrl-C.
async fn shutdown_signal() {
    let terminate = async {
        match signal::unix::signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                sigterm.recv().await;
            }
            Err(err) => {
                warn!("Could not listen for SIGTERM: {err}");
                std::future::pending::<()>().await
            }
        }
    };
    tokio::select! {
        _ = signal::ctrl_c() => info!("Ctrl-C received; shutting down"),
        _ = terminate => info!("SIGTERM received; shutting down"),
    }
}

pub async fn init_server(app_state: AppState) -> Result<()> {
    // Session layer
    let session_store = PostgresStore::new(session_pool(&app_state.config).await?)
        .with_schema_name(SCHEMA)
        .and_then(|store| store.with_table_name(domain::authorized_session::TABLE))
        .map_err(|err| {
            error!("Session store configuration is invalid: {err}");
            Error::Web(WebErrorKind::Other)
        })?;

    session_store.migrate().await.map_err(|err| {
        error!("Session store migration failed: {err}");
        Error::Web(WebErrorKind::Other)
    })?;

    let deletion_task = tokio::task::spawn(
        session_store
            .clone()
            .continuously_delete_expired(tokio::time::Duration::from_secs(60)),
    );

    // Recurring background work. Each job is a periodic sweep that re-derives what is
    // due from current rows; see `domain::jobs` for why that shape rather than a durable
    // queue. The session-deletion task above stays hand-rolled because it is
    // `tower_sessions`' own helper, not one of our jobs.
    let stop = CancellationToken::new();
    let mut scheduler = Scheduler::new(
        Arc::clone(&app_state.database_connection),
        app_state.config.clone(),
        stop.clone(),
    );
    scheduler.spawn(password_reset::Sweep::new());
    scheduler.spawn(coaching_session_pending_reschedule::Sweep::from_config(
        &app_state.config,
    ));
    scheduler.spawn(email_outbox::Sweep::from_config(&app_state.config).await?);
    scheduler.spawn(email_outbox::Purge);
    if let Some(sweep) = session_reminder::Sweep::from_config(&app_state.config) {
        scheduler.spawn(sweep);
    }
    if let Some(sweep) = action_due_reminder::Sweep::from_config(&app_state.config) {
        scheduler.spawn(sweep);
    }
    match coaching_session_image_purge::Purge::from_config(&app_state.config) {
        Some(purge) => {
            scheduler.spawn(purge);
        }
        None => {
            info!("Object storage is not configured — coaching note image purging disabled")
        }
    }
    // Shared by the scan, which records and wakes, and the job that runs them; not behind
    // the AssemblyAI key, so effects owed from a time the key was set still run.
    // Left out, with a warning, when no email can be composed.
    let effects = Arc::new(Effects::new(
        SuggestedActions::from_config(&app_state.config)
            .into_iter()
            .map(|effect| Arc::new(effect) as Arc<dyn Effect>)
            .collect(),
    ));
    scheduler.spawn(transcript_analysis_effects::Sweep::new(Arc::clone(
        &effects,
    )));
    scheduler.spawn(transcript_analysis_effects::Purge);
    match transcript_suggestions::Sweep::from_config(
        &app_state.config,
        app_state.event_publisher.as_ref().clone(),
        effects,
    ) {
        Some(sweep) => {
            scheduler.spawn(sweep);
        }
        None => info!("ASSEMBLY_AI_API_KEY not set, transcript suggestions disabled"),
    }
    match meeting_recording_stall::Sweep::new(
        &app_state.config,
        app_state.recording_bot_provider.clone(),
        app_state.transcription_provider.clone(),
        app_state.event_publisher.as_ref().clone(),
    ) {
        Some(sweep) => {
            scheduler.spawn(sweep);
        }
        None => info!("Recall.ai is not configured, meeting recording stall sweep disabled"),
    }
    scheduler.spawn(active_users::ActiveUsers::new(Arc::clone(
        &app_state.sse_manager,
    )));
    scheduler.spawn(user_activity::Flush::new(Arc::clone(
        &app_state.user_activity,
    )));
    let job_handles = scheduler.into_handles();

    // Background sweep of the user_lookup_attempts throttle table. Unlike the audit
    // tables it is written on every email lookup and read only within a one-hour
    // window, so without this it grows for the life of the deployment.
    //
    // Retention exceeds the rate-limit window on purpose: a sweep landing mid-window
    // must not delete rows the next check still needs to count.
    let user_lookup_sweep_task = tokio::task::spawn({
        let db = Arc::clone(&app_state.database_connection);
        async move {
            const SWEEP_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_secs(60 * 60);
            const RETENTION_HOURS: i64 = 24;
            loop {
                tokio::time::sleep(SWEEP_INTERVAL).await;
                match domain::user_lookup::sweep_old_attempts(&db, RETENTION_HOURS).await {
                    Ok(deleted) if deleted > 0 => {
                        log::info!(
                            "[user-lookup-sweep] removed {deleted} attempt record(s) \
                             older than {RETENTION_HOURS}h"
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("[user-lookup-sweep] sweep iteration failed: {e:?}");
                    }
                }
            }
        }
    });

    let session_layer = SessionManagerLayer::new(session_store)
        // Get non-secure cookies for local testing, while production automatically gets secure cookies
        .with_secure(app_state.config.is_production())
        .with_same_site(tower_sessions::cookie::SameSite::Lax) // Assists in CSRF protection
        .with_expiry(Expiry::OnInactivity(Duration::seconds(
            app_state.config.backend_session_expiry_seconds as i64,
        )))
        // Save session on every request to reset the inactivity timer
        // This ensures active users stay logged in
        .with_always_save(true);

    // Auth service
    let backend = Backend::new(&app_state.database_connection);
    let auth_layer = AuthManagerLayerBuilder::new(backend, session_layer).build();

    // These will probably come from app_state.config (command line)
    let host = app_state.config.interface.as_ref().unwrap();
    let port = app_state.config.port;

    app_state.config.log_non_secret_config();

    if app_state.config.is_production() {
        info!("Server starting... listening for internal connections on http://{host}:{port}");
        info!("External access available via HTTPS proxy at https://myrefactor.com");
    } else {
        info!("Server starting... listening for connections on http://{host}:{port}");
    }

    let server_url = format!("{host}:{port}");
    let listen_addr = SocketAddr::from_str(&server_url).unwrap();

    let listener = TcpListener::bind(listen_addr).await.unwrap();

    // Handle CORS origin configuration
    // If wildcard (*) is present, mirror request origin; otherwise use explicit list
    let has_wildcard = app_state
        .config
        .allowed_origins
        .iter()
        .any(|origin| origin == "*");

    // Mirror the request origin when wildcard "*" is configured to keep credentials enabled
    // SECURITY: Refuse wildcard CORS in production — mirror_request() with credentials
    // allows any origin to make authenticated API requests (CSRF/data-exfiltration risk)
    let allow_origin = if has_wildcard && app_state.config.is_production() {
        warn!(
            "ALLOWED_ORIGINS contains '*' in production — ignoring wildcard for security. \
             Set explicit origins instead."
        );
        AllowOrigin::list(Vec::<HeaderValue>::new())
    } else if has_wildcard {
        info!("Using mirrored CORS origin (allows all origins with credentials)");
        AllowOrigin::mirror_request()
    } else {
        let allowed_origins = app_state
            .config
            .allowed_origins
            .iter()
            .filter_map(|origin| origin.parse().ok())
            .collect::<Vec<HeaderValue>>();
        AllowOrigin::list(allowed_origins)
    };

    let cors_layer = CorsLayer::new()
        .allow_methods([
            Method::DELETE,
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
        ])
        // Essential to allow credentials through a reverse proxy like nginx
        .allow_credentials(true)
        // Allow and expose the X-Version header across origins
        .allow_headers([
            ApiVersion::field_name().parse::<HeaderName>().unwrap(),
            AUTHORIZATION,
            CONTENT_TYPE,
            // Headers that nginx reverse proxy might forward
            "X-Forwarded-For".parse::<HeaderName>().unwrap(),
            "X-Forwarded-Proto".parse::<HeaderName>().unwrap(),
            "X-Real-IP".parse::<HeaderName>().unwrap(),
            "X-Request-ID".parse::<HeaderName>().unwrap(),
        ])
        .expose_headers([
            ApiVersion::field_name().parse::<HeaderName>().unwrap(),
            CONTENT_DISPOSITION,
        ])
        .allow_private_network(true)
        .allow_origin(allow_origin);

    let sse_manager = Arc::clone(&app_state.sse_manager);
    let server = axum::serve(
        listener,
        router::define_routes(app_state)
            .layer(cors_layer)
            .layer(auth_layer)
            .layer(axum::middleware::from_fn(
                middleware::failure_log::log_failures,
            ))
            // `into_make_service_with_connect_info` (not just `into_make_service`)
            // injects `ConnectInfo<SocketAddr>` into every request's extensions.
            // Required by `tower_governor`'s `SmartIpKeyExtractor`: when none of
            // `X-Forwarded-For` / `X-Real-IP` / `Forwarded` is set (i.e. local dev
            // without a proxy in front), the extractor falls back to the peer
            // SocketAddr from `ConnectInfo`. Without this, every `/password-reset/*`
            // request returns `500 "Unable To Extract Key!"` from the throttle
            // middleware before any route handler runs. See `web::middleware::throttle`.
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown({
        let stop = stop.clone();
        async move {
            shutdown_signal().await;
            stop.cancel();
            // Event streams never end on their own and would hold the server open.
            sse_manager.close_all();
        }
    });

    let drained = async {
        let served = server.await;
        stop.cancel();
        join_all(job_handles).await;
        served
    };
    let deadline = async {
        stop.cancelled().await;
        tokio::time::sleep(DRAIN_LIMIT).await;
    };
    tokio::select! {
        served = drained => served.map_err(|err| {
            error!("Server failed: {err}");
            Error::Web(WebErrorKind::Other)
        })?,
        _ = deadline => warn!(
            "Requests or jobs still running {}s after shutdown began; exiting anyway",
            DRAIN_LIMIT.as_secs()
        ),
    }

    // Both only delete expired rows, so stopping one mid-sweep loses nothing.
    deletion_task.abort();
    user_lookup_sweep_task.abort();
    info!("Server stopped");

    Ok(())
}
