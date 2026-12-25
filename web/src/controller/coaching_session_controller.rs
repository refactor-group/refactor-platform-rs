use crate::controller::ApiResponse;
use crate::extractors::coaching_session_access::{
    CoachingSessionAccess, CoachingSessionContextAccess, CoachingSessionSchedulingAccess,
};
use crate::extractors::{
    authenticated_user::AuthenticatedUser,
    coaching_relationship_access::{authorize_permit, CoachingRelationshipQueryAccess},
    compare_api_version::CompareApiVersion,
};
use crate::params::coaching_session::{
    CreateParams, IndexParams, SortField, TitleUpdateParams, UpdateParams,
};
use crate::params::WithSortDefaults;
use crate::{AppState, Error};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use domain::audit_event::DatabaseRecorder;
use domain::coaching_session_move_request as MoveRequestApi;
use domain::coaching_session_request::Settle;
use domain::{
    coaching_relationships::SchedulingPermit, coaching_session as CoachingSessionApi,
    coaching_session_move_requests, coaching_sessions, Id,
};
use serde::Serialize;
use service::config::ApiVersion;
use utoipa::ToSchema;

use log::*;

/// A coaching session with the organization that owns its coaching relationship.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct SessionWithOrganization {
    #[serde(flatten)]
    session: coaching_sessions::Model,
    /// The organization that owns this session's coaching relationship.
    organization_id: Id,
    /// The request to move this session that the caller should see; null if none. A
    /// `pending` request shows to both participants until the session starts. Otherwise the
    /// caller's own latest request shows, to them only, until they mark it seen, even after the
    /// session starts: when it was `accepted` or `declined`, or `lapsed` because the session
    /// was moved elsewhere (not when it was moved back, nor when the relationship changed kind).
    move_request: Option<coaching_session_move_requests::Model>,
}

/// GET a Coaching Session by ID
///
/// Returns the session with `organization_id`, the organization that owns its coaching
/// relationship, so a caller can switch to that organization before reading anything
/// scoped to it, and `move_request`, the request to move it that the caller should see.
#[utoipa::path(
    get,
    path = "/coaching_sessions/{id}",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Coaching Session ID to retrieve")
    ),
    responses(
        (status = 200, description = "Successfully retrieved a Coaching Session", body = SessionWithOrganization),
        (status = 401, description = "Unauthorized"),
        (status = 404, description = "Coaching Session not found"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn read(
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
    CoachingSessionContextAccess(coaching_session, relationship): CoachingSessionContextAccess,
    AuthenticatedUser(user): AuthenticatedUser,
) -> Result<impl IntoResponse, Error> {
    let session = CoachingSessionApi::ensure_hydrated(
        app_state.db_conn_ref(),
        &app_state.config,
        app_state.event_publisher.as_ref(),
        coaching_session,
    )
    .await?;
    let move_request = MoveRequestApi::find_shown_to(app_state.db_conn_ref(), user.id, [&session])
        .await?
        .remove(&session.id);
    Ok(Json(ApiResponse::new(
        StatusCode::OK.into(),
        SessionWithOrganization {
            session,
            organization_id: relationship.organization_id,
            move_request,
        },
    )))
}

/// Mark a coaching session viewed by the caller, returning the prior marker.
///
/// Upserts the authenticated caller's view marker for this session to now() and returns the
/// value it had immediately before, so the caller can compute what is new since their last view.
/// Idempotent. Participant-only (same access as reading the session).
#[utoipa::path(
    post,
    path = "/coaching_sessions/{coaching_session_id}/view",
    params(
        ApiVersion,
        ("coaching_session_id" = Uuid, Path, description = "Coaching session id"),
    ),
    responses(
        (status = 200, description = "Marker advanced; prior value returned", body = domain::coaching_session_view::MarkViewed),
        (status = 401, description = "Unauthorized or not a participant"),
        (status = 404, description = "Coaching session not found"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(("cookie_auth" = []))
)]
pub async fn view(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionAccess(session): CoachingSessionAccess,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    let result =
        domain::coaching_session_view::mark_viewed(app_state.db_conn_ref(), session.id, user.id)
            .await?;
    Ok(Json(ApiResponse::new(StatusCode::OK.into(), result)))
}

#[utoipa::path(
    get,
    path = "/coaching_sessions",
    params(
        ApiVersion,
        ("coaching_relationship_id" = Option<Uuid>, Query, description = "Filter by coaching_relationship_id"),
        ("from_date" = Option<NaiveDate>, Query, description = "Filter by from_date"),
        ("to_date" = Option<NaiveDate>, Query, description = "Filter by to_date"),
        ("sort_by" = Option<crate::params::coaching_session::SortField>, Query, description = "Sort by field. Valid values: 'date', 'created_at', 'updated_at'. Must be provided with sort_order.", example = "date"),
        ("sort_order" = Option<crate::params::sort::SortOrder>, Query, description = "Sort order. Valid values: 'asc' (ascending), 'desc' (descending). Must be provided with sort_by.", example = "desc")
    ),
    responses(
        (status = 200, description = "Successfully retrieved all Coaching Sessions", body = [domain::coaching_session::SessionWithDisplayTitle]),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 405, description = "Method not allowed"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn index(
    CoachingRelationshipQueryAccess(relationship): CoachingRelationshipQueryAccess,
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Query(params): Query<IndexParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("GET all Coaching Sessions");
    debug!("Filter Params: {params:?}");

    // Apply default sorting parameters
    let mut params = params;
    params.coaching_relationship_id = relationship.id;
    IndexParams::apply_sort_defaults(&mut params.sort_by, &mut params.sort_order, SortField::Date);

    let coaching_sessions =
        CoachingSessionApi::find_by_with_display_title(app_state.db_conn_ref(), params, user.id)
            .await?;

    debug!("Found {} coaching sessions", coaching_sessions.len());

    Ok(Json(ApiResponse::new(
        StatusCode::OK.into(),
        coaching_sessions,
    )))
}

/// POST create a new Coaching Session
///
/// With no `provider` and no `meeting_url`, a colleague session whose scheduler has no meeting
/// connection gets a link from the other colleague's connection, and records its provider.
#[utoipa::path(
    post,
    path = "/coaching_sessions",
    params(ApiVersion),
    request_body = CreateParams,
    responses(
        (status = 201, description = "Successfully Created a new Coaching Session", body = domain::coaching_sessions::Model),
        (status = 422, description = "`error` is `validation_error`: `duration_minutes` is out of range, `title` is longer than 500 characters, or `meeting_url` is not an https link with no spaces or control characters; or `details.reason` is `invalid_session_request` (`coaching_session_request_id` names no request of this relationship). Nothing is created"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 404, description = "Coaching relationship not found"),
        (status = 405, description = "Method not allowed"),
        (status = 409, description = "The organization is archived (`error` is `organization_archived`, no `details`), or `details.reason` is `participant_not_a_member` (a participant is no longer a member of the organization, with `details.user_id` and `details.organization_id`) or `session_request_not_pending` (the request `coaching_session_request_id` names was already answered, withdrawn or lapsed, with `details.status`). Nothing is created"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable")
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn create(
    CompareApiVersion(_v): CompareApiVersion,
    AuthenticatedUser(user): AuthenticatedUser,
    State(app_state): State<AppState>,
    Json(params): Json<CreateParams>,
) -> Result<impl IntoResponse, Error> {
    debug!("POST Create a new Coaching Session from: {params:?}");

    let permit: SchedulingPermit =
        authorize_permit(&app_state, &user, params.coaching_relationship_id).await?;

    // Validate wire `Option<i16>` → `Option<Duration>` so lower layers see
    // only already-validated values. Out-of-range propagates as 422.
    let requested_duration = CoachingSessionApi::parse_duration_minutes(params.duration_minutes)?;
    let settle = params.coaching_session_request_id.map(Settle::Schedule);
    let coaching_session_model = params.into_model();

    let (coaching_session, _) = CoachingSessionApi::with_permit::create(
        app_state.db_conn_ref(),
        &app_state.config,
        app_state.event_publisher.as_ref(),
        &permit,
        coaching_session_model,
        requested_duration,
        settle,
    )
    .await?;

    debug!("New Coaching Session: {coaching_session:?}");

    Ok(Json(ApiResponse::new(
        StatusCode::CREATED.into(),
        coaching_session,
    )))
}

/// PUT update a Coaching Session
#[utoipa::path(
    put,
    path = "/coaching_sessions/{id}",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Coaching Session ID to Update")
    ),
    request_body = UpdateParams,
    responses(
        (status = 204, description = "Successfully updated a Coaching Session", body = ()),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 409, description = "A new `date` or `duration_minutes` while a participant is no longer a member of the organization; `details.reason` is `participant_not_a_member` (with `details.user_id` and `details.organization_id`)"),
        (status = 422, description = "`error` is `validation_error`: `duration_minutes` is out of range, `title` is longer than 500 characters, or `meeting_url` is not an https link with no spaces or control characters"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn update(
    CoachingSessionSchedulingAccess(coaching_session, permit): CoachingSessionSchedulingAccess,
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
    Json(params): Json<UpdateParams>,
) -> Result<impl IntoResponse, Error> {
    CoachingSessionApi::with_permit::update(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        &permit,
        &coaching_session,
        params,
    )
    .await?;
    Ok(Json(ApiResponse::new(StatusCode::NO_CONTENT.into(), ())))
}

/// PATCH update only the title of a Coaching Session.
///
/// Either participant may edit the title; the scheduling fields stay on
/// `PUT /coaching_sessions/{id}`, which needs a scheduling permit. Authorization is the
/// `CoachingSessionAccess` extractor (participant-gated). Returns the updated session.
#[utoipa::path(
    patch,
    path = "/coaching_sessions/{id}/title",
    params(
        ApiVersion,
        ("id" = Uuid, Path, description = "Coaching Session ID to Update")
    ),
    request_body = TitleUpdateParams,
    responses(
        (status = 200, description = "Successfully updated the title", body = domain::coaching_sessions::Model),
        (status = 401, description = "Unauthorized"),
        (status = 422, description = "Title exceeds the maximum length"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn update_title(
    CompareApiVersion(_v): CompareApiVersion,
    CoachingSessionAccess(coaching_session): CoachingSessionAccess,
    State(app_state): State<AppState>,
    Json(params): Json<TitleUpdateParams>,
) -> Result<impl IntoResponse, Error> {
    let updated = CoachingSessionApi::update_title(
        app_state.db_conn_ref(),
        app_state.event_publisher.as_ref(),
        coaching_session.id,
        params,
    )
    .await?;
    Ok(Json(ApiResponse::new(StatusCode::OK.into(), updated)))
}

/// DELETE a Coaching Session
///
/// When the session was still ahead and the other participant is still a member of the
/// relationship's organization, they are shown a cancellation notice until they mark it seen.
#[utoipa::path(
    delete,
    path = "/coaching_sessions/{id}",
    params(ApiVersion, ("id" = Uuid, Path, description = "Coaching Session ID to Delete")),
    responses(
        (status = 204, description = "Successfully deleted a Coaching Session", body = ()),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden"),
        (status = 409, description = "The session has notes, actions or agreements; `details.reason` is `sessions_have_content`, with `details.coaching_session_id`"),
        (status = 500, description = "Internal Server Error"),
        (status = 503, description = "Service temporarily unavailable"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn delete(
    CoachingSessionSchedulingAccess(coaching_session, permit): CoachingSessionSchedulingAccess,
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    CoachingSessionApi::with_permit::delete(
        app_state.db_conn_ref(),
        &app_state.config,
        app_state.event_publisher.as_ref(),
        &DatabaseRecorder,
        &permit,
        &coaching_session,
    )
    .await?;

    Ok(Json(ApiResponse::new(StatusCode::NO_CONTENT.into(), ())))
}

/// POST resend a Coaching Session's invite to both participants.
///
/// The invite is queued for delivery, after any email about the session sent before it.
#[utoipa::path(
    post,
    path = "/coaching_sessions/{id}/resend_invite",
    params(ApiVersion, ("id" = Uuid, Path, description = "Coaching Session ID")),
    responses(
        (status = 204, description = "Invite queued for delivery"),
        (status = 400, description = "Missing or unsupported API version header"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Forbidden — not permitted to schedule the relationship's sessions"),
        (status = 404, description = "Coaching Session not found"),
        (status = 409, description = "Not resendable; `details.reason` is `no_upcoming_sessions`, `series_member`, or `participant_not_a_member` (with `details.user_id` and `details.organization_id`)"),
        (status = 500, description = "Email is not configured on this server, or another server error"),
        (status = 410, description = "The session was cancelled, for a participant: `error` is `coaching_session_cancelled`, `details` carry `reason` (`cancelled`, `series_cancelled` or `rescheduled_away`), `cancelled_at` and `coaching_session_series_id`"),
    ),
    security(
        ("cookie_auth" = [])
    )
)]
pub async fn resend_invite(
    CoachingSessionSchedulingAccess(coaching_session, permit): CoachingSessionSchedulingAccess,
    CompareApiVersion(_v): CompareApiVersion,
    State(app_state): State<AppState>,
) -> Result<impl IntoResponse, Error> {
    CoachingSessionApi::with_permit::resend_invite(
        app_state.db_conn_ref(),
        &app_state.config,
        &permit,
        &coaching_session,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use chrono::Utc;
    use sea_orm::{DatabaseBackend, MockDatabase};
    use service::config::Config;
    use std::sync::Arc;

    fn test_app_state(db: &Arc<sea_orm::DatabaseConnection>) -> AppState {
        AppState::new(
            service::AppState::new(Config::default(), db),
            Arc::new(sse::Manager::default()),
            domain::events::EventPublisher::default(),
            None,
            None,
            None,
        )
    }

    fn test_session(id: Id, relationship_id: Id) -> domain::coaching_sessions::Model {
        let now = Utc::now();
        domain::coaching_sessions::Model {
            id,
            coaching_relationship_id: relationship_id,
            coaching_session_series_id: None,
            ical_sequence: 0,
            ical_recurrence_id: None,
            collab_document_name: None,
            date: now.naive_utc(),
            duration_minutes: 60,
            title: None,
            meeting_url: None,
            provider: None,
            created_at: now.into(),
            updated_at: now.into(),
            hydrated_at: None,
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        }
    }

    // The participant gate lives in CoachingSessionAccess (tested there); here we assert the
    // handler wires a participant-authorized request through to a title update and returns the
    // updated session. Constructing the extractor directly stands in for a passed gate.
    #[tokio::test]
    async fn update_title_updates_and_returns_session() {
        let session = test_session(Id::new_v4(), Id::new_v4());
        let updated = domain::coaching_sessions::Model {
            title: Some("New title".to_string()),
            ..session.clone()
        };

        let bumped = domain::coaching_sessions::Model {
            ical_sequence: 1,
            ..updated.clone()
        };

        // Setting the title bumps SEQUENCE: find_by_id → UPDATE ... RETURNING →
        // increment_ical_sequence (find_by_id → UPDATE ... RETURNING) → the title event,
        // whose participant lookup short-circuits on the empty result below.
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results(vec![vec![session.clone()]]) // domain update: find_by_id
                .append_query_results(vec![vec![updated.clone()]]) // UPDATE ... RETURNING
                .append_query_results(vec![vec![session.clone()]]) // increment: find_by_id
                .append_query_results(vec![vec![bumped.clone()]]) // increment: UPDATE ... RETURNING
                .append_query_results::<domain::coaching_sessions::Model, Vec<domain::coaching_sessions::Model>, _>(vec![vec![]]) // participant lookup: empty
                .into_connection(),
        );

        let result = update_title(
            CompareApiVersion(HeaderValue::from_static("1.0.0")),
            CoachingSessionAccess(session.clone()),
            State(test_app_state(&db)),
            Json(TitleUpdateParams {
                title: Some(Some("New title".to_string())),
            }),
        )
        .await;

        result.expect("participant title update should succeed");
    }

    // Title-only map: a value sets it, explicit null clears it, absence leaves it untouched.
    #[tokio::test]
    async fn title_update_params_build_a_title_only_map() {
        use domain::IntoUpdateMap;
        use sea_orm::Value;

        let set = TitleUpdateParams {
            title: Some(Some("Hi".to_string())),
        }
        .into_update_map();
        assert!(matches!(
            set.get_value("title"),
            Some(Value::String(Some(_)))
        ));

        let clear = TitleUpdateParams { title: Some(None) }.into_update_map();
        assert!(matches!(
            clear.get_value("title"),
            Some(Value::String(None))
        ));

        let absent = TitleUpdateParams { title: None }.into_update_map();
        assert!(
            absent.get_value("title").is_none(),
            "absent title is a no-op"
        );
    }
}

#[cfg(test)]
#[path = "coaching_session_controller_sqlite_tests.rs"]
mod sqlite_tests;
