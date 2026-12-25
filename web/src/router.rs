use crate::middleware::throttle::{PerIpThrottle, Throttle, ThrottlePolicy};
use crate::{
    controller::{health_check_controller, oauth_callback_controller},
    middleware::{auth::require_auth, user_activity::record_activity},
    params, AppState,
};
use axum::{
    extract::DefaultBodyLimit,
    middleware::{from_fn, from_fn_with_state},
    routing::{delete, get, patch, post, put},
    Router,
};

use crate::controller::{
    action_controller, agreement_controller, coaching_session,
    coaching_session_cancellation_controller, coaching_session_controller,
    coaching_session_request_controller, coaching_session_series_controller, goal_controller,
    jwt_controller, magic_link_controller, oauth_controller, organization, organization_controller,
    password_reset_controller, search_controller, tiptap_metrics_controller, user, user_controller,
    user_session_controller, webhook_controller,
};
use crate::sse;

use utoipa::{
    openapi::security::{ApiKey, ApiKeyValue, SecurityScheme},
    Modify, OpenApi,
};
use utoipa_rapidoc::RapiDoc;

// This is the global definition of our OpenAPI spec. To be a part
// of the rendered spec, a path and schema must be listed here.
#[derive(OpenApi)]
#[openapi(
        info(
            title = "Refactor Platform API",
            license(
                name = "GNU General Public License v3.0",
                url = "https://www.gnu.org/licenses/gpl-3.0.en.html"
            )
        ),
        paths(
            action_controller::create,
            action_controller::update,
            action_controller::index,
            action_controller::read,
            action_controller::update_status,
            action_controller::review,
            action_controller::delete,
            agreement_controller::create,
            agreement_controller::update,
            agreement_controller::index,
            agreement_controller::read,
            agreement_controller::delete,
            coaching_session_controller::index,
            coaching_session_controller::read,
            coaching_session_controller::view,
            coaching_session_controller::create,
            coaching_session_controller::update,
            coaching_session_controller::update_title,
            coaching_session_controller::delete,
            coaching_session_controller::resend_invite,
            coaching_session_series_controller::create,
            coaching_session_series_controller::read,
            coaching_session_series_controller::index,
            coaching_session_series_controller::delete,
            coaching_session_series_controller::resend_invite,
            coaching_session_series_controller::reschedule_following,
            coaching_session::meeting_recording_controller::create,
            coaching_session::meeting_recording_controller::read,
            coaching_session::meeting_recording_controller::delete,
            coaching_session::move_request_controller::create,
            coaching_session::move_request_controller::withdraw,
            coaching_session::move_request_controller::accept,
            coaching_session::move_request_controller::decline,
            coaching_session::move_request_controller::seen,
            coaching_session_request_controller::create,
            coaching_session_request_controller::withdraw,
            coaching_session_request_controller::accept,
            coaching_session_request_controller::decline,
            coaching_session_request_controller::seen,
            coaching_session_cancellation_controller::seen,
            coaching_session::image_controller::create,
            coaching_session::image_controller::read,
            coaching_session::image_controller::delete,
            coaching_session::image_controller::restore,
            coaching_session::topic_controller::index,
            coaching_session::topic_controller::create,
            coaching_session::topic_controller::update,
            coaching_session::topic_controller::reorder,
            coaching_session::topic_controller::delete,
            coaching_session::topic_controller::set_status,
            coaching_session::topic_controller::undo,
            coaching_session::transcript_suggestion_controller::index,
            coaching_session::transcript_suggestion_controller::scan,
            coaching_session::transcript_suggestion_controller::start_scan,
            coaching_session::transcript_suggestion_controller::accept,
            coaching_session::transcript_suggestion_controller::dismiss,
            coaching_session::transcript_suggestion_controller::restore,
            coaching_session::transcription_controller::read_latest,
            coaching_session::transcription_controller::read,
            coaching_session::transcription_segment_controller::index,
            health_check_controller::health_check,
            health_check_controller::ready,
            magic_link_controller::validate,
            magic_link_controller::complete_setup,
            oauth_callback_controller::callback,
            oauth_controller::authorize,
            oauth_controller::index,
            oauth_controller::read,
            oauth_controller::delete,
            organization_controller::index,
            organization_controller::read,
            organization_controller::create,
            organization_controller::update,
            organization_controller::delete,
            organization_controller::archive,
            organization_controller::unarchive,
            organization::coaching_relationship_controller::create,
            organization::coaching_relationship_controller::index,
            organization::coaching_relationship_controller::read,
            organization::coaching_relationship_controller::goal_progress,
            organization::coaching_relationship_controller::switch_kind,
            organization::coaching_relationship::actions_controller::read,
            organization::coaching_relationship::actions_controller::index,
            organization::coaching_relationship::activity_controller::read,
            organization::user_controller::index,
            organization::user_controller::create,
            organization::user_controller::resend_invite,
            organization::user_controller::delete,
            organization::user::role_controller::attach_role,
            organization::user::role_controller::read_role,
            organization::user::role_controller::update_role,
            organization::user::role_controller::remove_role,
            organization::user_activity_controller::index,
            goal_controller::create,
            goal_controller::update,
            goal_controller::index,
            goal_controller::read,
            goal_controller::update_status,
            goal_controller::delete,
            coaching_session::goal_controller::create,
            coaching_session::goal_controller::delete,
            coaching_session::goal_controller::index,
            coaching_session::goal_controller::batch_index,
            goal_controller::coaching_sessions_by_goal,
            goal_controller::progress,
            user_controller::index,
            user_controller::read,
            user_controller::update,
            user_session_controller::login,
            user_session_controller::delete,
            password_reset_controller::request,
            password_reset_controller::validate,
            password_reset_controller::complete,
            user::password_controller::update_password,
            user::notification_settings_controller::read,
            user::notification_settings_controller::update,
            user::organization_controller::index,
            user::action_controller::index,
            user::busy_time_controller::index,
            user::coaching_relationships_controller::index,
            user::coaching_session_controller::index,
            user::coaching_session_controller::counts,
            user::coaching_session_controller::nearest,
            user::coaching_session_request_controller::index,
            user::coaching_session_cancellation_controller::index,
            user::goal_controller::index,
            search_controller::index,
            jwt_controller::generate_collab_token,
            tiptap_metrics_controller::platform_totals,
            tiptap_metrics_controller::per_org_metrics,
            tiptap_metrics_controller::abandoned_documents,
        ),
        components(
            schemas(
                crate::controller::action_controller::ActionRequest,
                crate::controller::action_controller::ReviewRequest,
                crate::controller::coaching_session_controller::SessionWithOrganization,
                crate::params::coaching_session::move_request::AskParams,
                crate::params::coaching_session::move_request::DeclineParams,
                crate::params::coaching_session_request::AskParams,
                crate::params::coaching_session_request::DeclineParams,
                crate::controller::coaching_session_series_controller::SeriesWithSessions,
                crate::controller::coaching_session::topic_controller::CreateParams,
                crate::controller::coaching_session::topic_controller::UpdateParams,
                crate::controller::coaching_session::topic_controller::ReorderParams,
                crate::controller::coaching_session::topic_controller::StatusParams,
                crate::controller::oauth_controller::ConnectionResponse,
                crate::controller::password_reset_controller::ValidateParams,
                crate::controller::password_reset_controller::ValidateResponse,
                crate::controller::user::coaching_session_controller::CountsResponse,
                crate::controller::user::notification_settings_controller::SettingsResponse,
                crate::params::action::SortField,
                crate::params::agreement::SortField,
                crate::params::coaching_relationship::CreateParams,
                crate::params::coaching_relationship::InviteeRelationshipParams,
                crate::params::coaching_relationship::KindParams,
                crate::params::coaching_relationship::goal_progress::SortField,
                crate::params::coaching_session::SortField,
                crate::params::coaching_session::goal::LinkParams,
                crate::params::coaching_session_series::CreateParams,
                crate::params::coaching_session_series::RescheduleFollowingParams,
                crate::params::goal::SortField,
                crate::params::search::Mode,
                crate::params::search::GoalFilter,
                crate::params::sort::SortOrder,
                crate::params::user::AttachRoleParams,
                crate::params::user::UpdateRoleParams,
                crate::params::user::CompleteSetupParams,
                crate::params::user::CreateMemberParams,
                crate::params::user::LookupParams,
                crate::params::user::PasswordResetCompleteParams,
                crate::params::user::PasswordResetRequestParams,
                crate::params::user::goal::SortField,
                crate::params::user::notification_settings::UpdateParams,
                domain::action::ActionWithAssignees,
                domain::action::ActionForViewer,
                domain::action_review::MarkReviewed,
                domain::busy_time::Block,
                domain::busy_time::Report,
                domain::actions::Model,
                domain::agreements::Model,
                domain::coaching_relationship::Capabilities,
                domain::coaching_relationship::CoachingRelationshipWithUserNames,
                domain::coaching_relationship::Participant,
                domain::coaching_relationship::WithMembership,
                domain::coaching_relationship::kind_switch::Consequences,
                domain::coaching_relationship::kind_switch::ActionsBecomingVisible,
                domain::coaching_relationship::kind_switch::AssigneeActionCount,
                domain::coaching_relationships::Model,
                domain::coaching_relationships::Viewer,
                domain::coaching_session::CountByMonth,
                domain::coaching_session::EnrichedSession,
                domain::coaching_session::SessionWithDisplayTitle,
                domain::coaching_session_images::Model,
                domain::coaching_session_move_requests::Model,
                domain::coaching_session_request::View,
                domain::coaching_session_cancellation::Cancellation,
                domain::coaching_session_cancellations::Reason,
                domain::requests::Status,
                domain::coaching_session_topics::Model,
                domain::coaching_session_view::MarkViewed,
                domain::coaching_sessions::Model,
                domain::coaching_sessions_goals::Model,
                domain::goals::Model,
                domain::transcript_suggestion::actions::ActionProposal,
                domain::transcript_suggestion::review::AcceptAs,
                domain::transcript_suggestion::review::Accepted,
                domain::transcript_suggestion::review::ActionEdits,
                domain::transcript_suggestion::review::AgreementEdits,
                domain::transcript_suggestion::review::ActionSuggestion,
                domain::transcript_suggestion::review::DefaultDue,
                domain::transcript_suggestion::review::DueSource,
                domain::transcript_suggestion::review::DuplicateOf,
                domain::transcript_suggestion::review::Scan,
                domain::transcript_suggestion::review::ScanStatus,
                domain::transcript_suggestion::review::SourceSegment,
                domain::transcript_suggestion::review::UndatedReason,
                domain::jwts::Jwt,
                domain::organizations::Model,
                domain::meeting_provider::Provider,
                domain::meeting_recording::EndReason,
                domain::meeting_recording::MeetingRecordingStatus,
                domain::meeting_recording::Model,
                domain::search::Results,
                domain::search::Hit,
                domain::search::Core,
                domain::search::SessionHit,
                domain::search::GoalHit,
                domain::search::ActionHit,
                domain::search::AgreementHit,
                domain::search::TopicHit,
                domain::search::TranscriptHit,
                domain::search::TranscriptSuggestionHit,
                domain::search::UserHit,
                domain::search::OrganizationHit,
                domain::coaching_relationship_kind::Role,
                domain::status::Status,
                domain::transcript_export::LabeledSegment,
                domain::transcript_export::Speaker,
                domain::transcription::Model,
                domain::transcription::WithSpeakers,
                domain::topic_status::Status,
                domain::transcript_suggestion_target::Target,
                domain::user::Credentials,
                domain::user_activity::MemberActivity,
                domain::user_activity::ParticipantActivity,
                domain::user_role::UserLookupResult,
                domain::user_roles::Model,
                domain::users::Role,
                domain::users::Model,
                params::coaching_session::UpdateParams,
                params::user::UpdateParams,
                params::user::coaching_session::GroupByParam,
            )
        ),
        modifiers(&SecurityAddon),
        tags(
            (name = "refactor_platform", description = "Refactor Coaching & Mentorship API")
        )
    )]
pub(crate) struct ApiDoc;

#[cfg(test)]
#[path = "router_tests.rs"]
mod tests;

struct SecurityAddon;

// Defines our cookie session based authentication requirement for gaining access to our
// API endpoints for OpenAPI.
impl Modify for SecurityAddon {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        if let Some(components) = openapi.components.as_mut() {
            components.add_security_scheme(
                "cookie_auth",
                SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::with_description(
                    "id",
                    "Session id value returned from successful login via Set-Cookie header",
                ))),
            )
        }
    }
}

pub fn define_routes(app_state: AppState) -> Router {
    Router::new()
        .merge(activity_routes(app_state.clone()))
        // An open event stream is not activity.
        .merge(sse_routes(app_state.clone()))
        // Reading someone's last activity is not activity.
        .merge(relationship_activity_routes(app_state))
        // **** FIXME: protect the OpenAPI web UI
        .merge(RapiDoc::with_openapi("/api-docs/openapi2.json", ApiDoc::openapi()).path("/rapidoc"))
}

/// Every API route whose signed-in requests count as user activity.
fn activity_routes(app_state: AppState) -> Router {
    Router::new()
        .merge(action_routes(app_state.clone()))
        .merge(agreement_routes(app_state.clone()))
        .merge(health_routes(app_state.clone()))
        .merge(organization_routes(app_state.clone()))
        .merge(organization_coaching_relationship_routes(app_state.clone()))
        .merge(organization_user_routes(app_state.clone()))
        .merge(goal_routes(app_state.clone()))
        .merge(coaching_session_goal_routes(app_state.clone()))
        .merge(coaching_session_meeting_recording_routes(app_state.clone()))
        .merge(coaching_session_image_routes(app_state.clone()))
        .merge(coaching_session_move_request_routes(app_state.clone()))
        .merge(coaching_session_request_routes(app_state.clone()))
        .merge(coaching_session_cancellation_routes(app_state.clone()))
        .merge(coaching_session_topic_routes(app_state.clone()))
        .merge(coaching_session_transcript_suggestion_routes(
            app_state.clone(),
        ))
        .merge(coaching_session_transcription_routes(app_state.clone()))
        .merge(coaching_session_transcription_segment_routes(
            app_state.clone(),
        ))
        .merge(webhook_routes(app_state.clone()))
        .merge(user_routes(app_state.clone()))
        .merge(oauth_routes(app_state.clone()))
        .merge(user_password_routes(app_state.clone()))
        .merge(user_organizations_routes(app_state.clone()))
        .merge(user_actions_routes(app_state.clone()))
        .merge(user_coaching_sessions_routes(app_state.clone()))
        .merge(user_coaching_session_requests_routes(app_state.clone()))
        .merge(user_coaching_session_cancellations_routes(
            app_state.clone(),
        ))
        .merge(user_busy_times_routes(app_state.clone()))
        .merge(user_goals_routes(app_state.clone()))
        .merge(user_coaching_relationships_routes(app_state.clone()))
        .merge(magic_link_routes(app_state.clone()))
        .merge(password_reset_routes(app_state.clone()))
        .merge(user_session_routes(app_state.clone()))
        .merge(user_session_protected_routes(app_state.clone()))
        .merge(coaching_sessions_routes(app_state.clone()))
        .merge(coaching_session_series_routes(app_state.clone()))
        .merge(search_routes(app_state.clone()))
        .merge(jwt_routes(app_state.clone()))
        .merge(tiptap_metrics_routes(app_state.clone()))
        .layer(from_fn_with_state(app_state, record_activity))
}

fn action_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/actions", post(action_controller::create))
        .route("/actions/{id}", put(action_controller::update))
        .route("/actions/{id}", get(action_controller::read))
        .route(
            "/actions/{id}/status",
            put(action_controller::update_status),
        )
        .route("/actions/{id}/review", post(action_controller::review))
        .route("/actions/{id}", delete(action_controller::delete))
        .route("/actions", get(action_controller::index))
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn agreement_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/agreements", post(agreement_controller::create))
        .route("/agreements/{id}", put(agreement_controller::update))
        .route("/agreements", get(agreement_controller::index))
        .route("/agreements/{id}", get(agreement_controller::read))
        .route("/agreements/{id}", delete(agreement_controller::delete))
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

pub fn coaching_sessions_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions",
            post(coaching_session_controller::create),
        )
        .route(
            "/coaching_sessions",
            get(coaching_session_controller::index),
        )
        .route(
            "/coaching_sessions/{id}",
            get(coaching_session_controller::read),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/view",
            post(coaching_session_controller::view),
        )
        .route(
            "/coaching_sessions/{id}",
            put(coaching_session_controller::update),
        )
        // Either participant; the PUT that needs a scheduling permit keeps the scheduling fields.
        .route(
            "/coaching_sessions/{id}/title",
            patch(coaching_session_controller::update_title),
        )
        .route(
            "/coaching_sessions/{id}",
            delete(coaching_session_controller::delete),
        )
        .route(
            "/coaching_sessions/{id}/resend_invite",
            post(coaching_session_controller::resend_invite),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

/// Routes for the recurring-series entity.
pub fn coaching_session_series_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_session_series",
            post(coaching_session_series_controller::create),
        )
        .route(
            "/coaching_session_series",
            get(coaching_session_series_controller::index),
        )
        .route(
            "/coaching_session_series/{id}",
            get(coaching_session_series_controller::read),
        )
        .route(
            "/coaching_session_series/{id}",
            delete(coaching_session_series_controller::delete),
        )
        .route(
            "/coaching_session_series/{id}/resend_invite",
            post(coaching_session_series_controller::resend_invite),
        )
        .route(
            "/coaching_session_series/{id}/reschedule",
            post(coaching_session_series_controller::reschedule_following),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

/// /admin/tiptap/metrics/* - SuperAdmin-only TipTap observability
///
/// `require_auth` (cookie session) runs first; each handler then takes
/// `SuperAdminAccess`.
pub fn tiptap_metrics_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/admin/tiptap/metrics/totals",
            get(tiptap_metrics_controller::platform_totals),
        )
        .route(
            "/admin/tiptap/metrics/per-org",
            get(tiptap_metrics_controller::per_org_metrics),
        )
        .route(
            "/admin/tiptap/metrics/abandoned",
            get(tiptap_metrics_controller::abandoned_documents),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn health_routes(app_state: AppState) -> Router {
    // Only the readiness check touches the database, so only it is throttled.
    Router::new()
        .route(
            "/health/ready",
            get(health_check_controller::ready)
                .layer(PerIpThrottle::new(ThrottlePolicy::HEALTH_ENDPOINT).into_layer()),
        )
        .route("/health", get(health_check_controller::health_check))
        .with_state(app_state)
}

fn organization_coaching_relationship_routes(app_state: AppState) -> Router {
    Router::new()
        // POST /organizations/{organization_id}/coaching_relationships
        // Authorized by the OrganizationAdminAccess extractor, not a route layer.
        .route(
            "/organizations/{organization_id}/coaching_relationships",
            post(organization::coaching_relationship_controller::create),
        )
        .merge(
            // GET /organizations/{organization_id}/coaching_relationships
            Router::new().route(
                "/organizations/{organization_id}/coaching_relationships",
                get(organization::coaching_relationship_controller::index),
            ),
        )
        .route(
            "/organizations/{organization_id}/coaching_relationships/{relationship_id}",
            get(organization::coaching_relationship_controller::read),
        )
        .route(
            "/organizations/{organization_id}/coaching_relationships/{relationship_id}/goal_progress",
            get(organization::coaching_relationship_controller::goal_progress),
        )
        // PUT /organizations/{organization_id}/coaching_relationships/{relationship_id}/kind
        // Authorized by the OrganizationAdminAccess extractor, not a route layer.
        .route(
            "/organizations/{organization_id}/coaching_relationships/{relationship_id}/kind",
            put(organization::coaching_relationship_controller::switch_kind),
        )
        // GET /organizations/{organization_id}/coaching_relationships/actions
        // Batch endpoint — returns actions across all coaching relationships
        // where the authenticated user is the coach, with optional assignee filter
        .route(
            "/organizations/{organization_id}/coaching_relationships/actions",
            get(organization::coaching_relationship::actions_controller::index),
        )
        // GET /organizations/{organization_id}/coaching_relationships/{relationship_id}/actions
        // Single relationship — CoachingRelationshipAccess extractor handles participant auth
        .route(
            "/organizations/{organization_id}/coaching_relationships/{relationship_id}/actions",
            get(organization::coaching_relationship::actions_controller::read),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn relationship_activity_routes(app_state: AppState) -> Router {
    Router::new()
        // GET /organizations/{organization_id}/coaching_relationships/{relationship_id}/activity
        // The other participant's last activity; CoachingRelationshipAccess handles participant auth
        .route(
            "/organizations/{organization_id}/coaching_relationships/{relationship_id}/activity",
            get(organization::coaching_relationship::activity_controller::read),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn organization_user_routes(app_state: AppState) -> Router {
    Router::new()
        .merge(
            // GET /organizations/{organization_id}/users
            Router::new().route(
                "/organizations/{organization_id}/users",
                get(organization::user_controller::index),
            ),
        )
        // The routes below are authorized by the OrganizationAdminAccess extractor,
        // not a route layer.
        .route(
            "/organizations/{organization_id}/users",
            post(organization::user_controller::create),
        )
        .route(
            "/organizations/{organization_id}/users/{user_id}/resend-invite",
            post(organization::user_controller::resend_invite),
        )
        .route(
            "/organizations/{organization_id}/users/{user_id}",
            delete(organization::user_controller::delete),
        )
        .route(
            "/organizations/{organization_id}/users/{user_id}/role",
            get(organization::user::role_controller::read_role)
                .post(organization::user::role_controller::attach_role)
                .put(organization::user::role_controller::update_role)
                .delete(organization::user::role_controller::remove_role),
        )
        .route(
            "/organizations/{organization_id}/user_activity",
            get(organization::user_activity_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}
pub fn organization_routes(app_state: AppState) -> Router {
    Router::new()
        // The goal will be able to do something like the follow Node.js code does for
        // versioning: https://www.codemzy.com/blog/nodejs-api-versioning
        // except we can use axum-extras `or` like is show here:
        // https://gist.github.com/davidpdrsn/eb4e703e7e068ece3efd975b8f6bc340#file-content_type_or-rs-L17
        .route("/organizations", get(organization_controller::index))
        .route("/organizations", post(organization_controller::create))
        .route(
            "/organizations/{organization_id}",
            get(organization_controller::read)
                .put(organization_controller::update)
                .delete(organization_controller::delete),
        )
        .route(
            "/organizations/{organization_id}/archive",
            post(organization_controller::archive),
        )
        .route(
            "/organizations/{organization_id}/unarchive",
            post(organization_controller::unarchive),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

pub fn goal_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/goals", post(goal_controller::create))
        .route("/goals", get(goal_controller::index))
        .route("/goals/{id}", put(goal_controller::update))
        .route("/goals/{id}", delete(goal_controller::delete))
        .route("/goals/{id}", get(goal_controller::read))
        .route("/goals/{id}/status", put(goal_controller::update_status))
        .route(
            "/goals/{id}/sessions",
            get(goal_controller::coaching_sessions_by_goal),
        )
        .route("/goals/{id}/progress", get(goal_controller::progress))
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_goal_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/goals",
            post(coaching_session::goal_controller::create),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/goals/{id}",
            delete(coaching_session::goal_controller::delete),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/goals",
            get(coaching_session::goal_controller::index),
        )
        .route(
            "/coaching_sessions/goals",
            get(coaching_session::goal_controller::batch_index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

pub fn user_routes(app_state: AppState) -> Router {
    Router::new()
        // GET /users?email= — authorized in the handler against the target user.
        .route("/users", get(user_controller::index))
        .route(
            "/users/{user_id}",
            get(user_controller::read).put(user_controller::update),
        )
        .route(
            "/users/{user_id}/notification_settings",
            get(user::notification_settings_controller::read)
                .put(user::notification_settings_controller::update),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

pub fn user_password_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/password",
            put(user::password_controller::update_password),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

pub fn user_session_protected_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/delete", delete(user_session_controller::delete))
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

pub fn user_session_routes(app_state: AppState) -> Router {
    // Per-IP rate limit: every sign-in costs an argon2 run, known email or not.
    Router::new()
        .route("/login", post(user_session_controller::login))
        .layer(PerIpThrottle::new(ThrottlePolicy::LOGIN_ENDPOINT).into_layer())
        .with_state(app_state)
}

fn magic_link_routes(app_state: AppState) -> Router {
    // Per-IP rate limit on every magic-link endpoint: unauthenticated and token-guessable,
    // the same threat profile as password reset. See `docs/architecture/throttling.md`.
    Router::new()
        .route("/magic-link/validate", get(magic_link_controller::validate))
        .route(
            "/magic-link/complete-setup",
            post(magic_link_controller::complete_setup),
        )
        .layer(PerIpThrottle::new(ThrottlePolicy::AUTH_ENDPOINT).into_layer())
        .with_state(app_state)
}

fn password_reset_routes(app_state: AppState) -> Router {
    // Per-IP rate limit applied to ALL password-reset endpoints. Defends
    // the endpoint surface against mass scanning (an attacker varying
    // emails or tokens per request) — orthogonal to the per-email DB rate
    // limit which defends Alice's inbox from targeted flooding. Both
    // layers are load-bearing.
    //
    // See `web::middleware::throttle` for the policy definition and
    // `docs/architecture/throttling.md` for the design and trust model.
    Router::new()
        .route(
            "/password-reset/request",
            post(password_reset_controller::request),
        )
        .route(
            "/password-reset/validate",
            post(password_reset_controller::validate),
        )
        .route(
            "/password-reset/complete",
            post(password_reset_controller::complete),
        )
        .layer(PerIpThrottle::new(ThrottlePolicy::AUTH_ENDPOINT).into_layer())
        .with_state(app_state)
}

fn search_routes(app_state: AppState) -> Router {
    // Per-IP throttle sized for search-as-you-type; see
    // `ThrottlePolicy::SEARCH_ENDPOINT` and `docs/architecture/throttling.md`.
    Router::new()
        .route("/search", get(search_controller::index))
        .route_layer(from_fn(require_auth))
        .layer(PerIpThrottle::new(ThrottlePolicy::SEARCH_ENDPOINT).into_layer())
        .with_state(app_state)
}

fn jwt_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/jwt/generate_collab_token",
            get(jwt_controller::generate_collab_token),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_organizations_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/organizations",
            get(user::organization_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_actions_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/actions",
            get(user::action_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_coaching_sessions_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/coaching_sessions",
            get(user::coaching_session_controller::index),
        )
        .route(
            "/users/{user_id}/coaching_sessions/counts",
            get(user::coaching_session_controller::counts),
        )
        .route(
            "/users/{user_id}/coaching_sessions/nearest",
            get(user::coaching_session_controller::nearest),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_coaching_session_requests_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/coaching_session_requests",
            get(user::coaching_session_request_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_coaching_session_cancellations_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/coaching_session_cancellations",
            get(user::coaching_session_cancellation_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_busy_times_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/busy_times",
            get(user::busy_time_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_goals_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/users/{user_id}/goals", get(user::goal_controller::index))
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn user_coaching_relationships_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/users/{user_id}/coaching-relationships",
            get(user::coaching_relationships_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn sse_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/sse", get(sse::handler::sse_handler))
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

/// Routes for Google OAuth flow and connection management
fn oauth_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/oauth/{provider}/authorize",
            get(oauth_controller::authorize),
        )
        .route("/oauth/connections", get(oauth_controller::index))
        .route(
            "/oauth/connections/{provider}",
            get(oauth_controller::read).delete(oauth_controller::delete),
        )
        .route_layer(from_fn(require_auth))
        .merge(
            // Callback doesn't require auth (user is redirected back from Google, or Zoom)
            Router::new().route(
                "/oauth/{provider}/callback",
                get(oauth_callback_controller::callback),
            ),
        )
        .with_state(app_state)
}

fn coaching_session_meeting_recording_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/meeting_recording",
            get(coaching_session::meeting_recording_controller::read)
                .post(coaching_session::meeting_recording_controller::create)
                .delete(coaching_session::meeting_recording_controller::delete),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_move_request_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/move_requests",
            post(coaching_session::move_request_controller::create),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/withdraw",
            post(coaching_session::move_request_controller::withdraw),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/accept",
            post(coaching_session::move_request_controller::accept),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/decline",
            post(coaching_session::move_request_controller::decline),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/move_requests/{move_request_id}/seen",
            post(coaching_session::move_request_controller::seen),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_request_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_session_requests",
            post(coaching_session_request_controller::create),
        )
        .route(
            "/coaching_session_requests/{id}/withdraw",
            post(coaching_session_request_controller::withdraw),
        )
        .route(
            "/coaching_session_requests/{id}/accept",
            post(coaching_session_request_controller::accept),
        )
        .route(
            "/coaching_session_requests/{id}/decline",
            post(coaching_session_request_controller::decline),
        )
        .route(
            "/coaching_session_requests/{id}/seen",
            post(coaching_session_request_controller::seen),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_cancellation_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_session_cancellations/{id}/seen",
            post(coaching_session_cancellation_controller::seen),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_topic_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/topics",
            get(coaching_session::topic_controller::index)
                .post(coaching_session::topic_controller::create),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/topics/reorder",
            patch(coaching_session::topic_controller::reorder),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/topics/{topic_id}",
            put(coaching_session::topic_controller::update)
                .delete(coaching_session::topic_controller::delete),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/topics/{topic_id}/status",
            patch(coaching_session::topic_controller::set_status),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/topics/{topic_id}/undo",
            post(coaching_session::topic_controller::undo),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_transcript_suggestion_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/transcript_suggestions",
            get(coaching_session::transcript_suggestion_controller::index),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/transcript_suggestions/scan",
            get(coaching_session::transcript_suggestion_controller::scan)
                .post(coaching_session::transcript_suggestion_controller::start_scan),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/transcript_suggestions/{suggestion_id}/accept",
            post(coaching_session::transcript_suggestion_controller::accept),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/transcript_suggestions/{suggestion_id}/dismiss",
            post(coaching_session::transcript_suggestion_controller::dismiss),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/transcript_suggestions/{suggestion_id}/restore",
            post(coaching_session::transcript_suggestion_controller::restore),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

/// Multipart framing (boundaries, part headers, filenames) rides along with the bytes, so
/// the transport limit sits a little above the image cap the handler enforces.
const MULTIPART_FRAMING_SLACK_BYTES: u64 = 64 * 1024;

fn coaching_session_image_routes(app_state: AppState) -> Router {
    // Raised on this route alone: axum's 2 MB default would 413 an ordinary phone photo
    // with an error the handler never sees, and every other endpoint wants the default.
    let body_limit = usize::try_from(
        app_state
            .config
            .coaching_session_image_max_bytes()
            .saturating_add(MULTIPART_FRAMING_SLACK_BYTES),
    )
    .unwrap_or(usize::MAX);

    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/images",
            post(coaching_session::image_controller::create)
                .layer(DefaultBodyLimit::max(body_limit)),
        )
        .route(
            "/coaching_session_images/{image_id}",
            get(coaching_session::image_controller::read)
                .delete(coaching_session::image_controller::delete),
        )
        .route(
            "/coaching_session_images/{image_id}/restore",
            post(coaching_session::image_controller::restore),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_transcription_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/transcriptions",
            get(coaching_session::transcription_controller::read_latest),
        )
        .route(
            "/coaching_sessions/{coaching_session_id}/transcriptions/{transcription_id}",
            get(coaching_session::transcription_controller::read),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn coaching_session_transcription_segment_routes(app_state: AppState) -> Router {
    Router::new()
        .route(
            "/coaching_sessions/{coaching_session_id}/transcriptions/{transcription_id}/transcription_segments",
            get(coaching_session::transcription_segment_controller::index),
        )
        .route_layer(from_fn(require_auth))
        .with_state(app_state)
}

fn webhook_routes(app_state: AppState) -> Router {
    Router::new()
        .route("/webhooks/recall_ai", post(webhook_controller::recall_ai))
        .with_state(app_state)
}
