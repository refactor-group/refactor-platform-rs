use super::{AttachRoleParams, CreateMemberParams, UpdateParams, UpdateRoleParams, UpdateUser};
use crate::error::WebErrorKind;
use crate::Error;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use chrono::NaiveTime;
use domain::coaching_relationship_kind::Kind;
use domain::error::{DomainErrorKind, Error as DomainError};
use domain::user::WorkingHoursPatch;
use domain::users::Role;
use domain::{Id, IntoUpdateMap};
use sea_orm::Value;

/// A misspelled key must not be silently dropped, leaving the caller to think
/// they set something they did not. Pins `deny_unknown_fields` on the body.
#[test]
fn attach_role_params_rejects_an_unknown_field() {
    let coach_id = Id::new_v4();
    let body = format!(r#"{{"role": "User", "coach": "{coach_id}"}}"#);

    let error = serde_json::from_str::<AttachRoleParams>(&body)
        .expect_err("a misspelled coach_id must be refused, not ignored");

    assert!(
        error.to_string().contains("unknown field"),
        "the caller must be told which key was rejected: {error}"
    );
}

/// This endpoint changes a role and nothing else. Without `deny_unknown_fields` a
/// client sending `coach_id` gets a 200 and can reasonably believe a coach was
/// assigned, which is the failure `create` already has.
#[test]
fn update_role_params_rejects_an_unknown_field() {
    let coach_id = Id::new_v4();
    let body = format!(r#"{{"role": "Admin", "coach_id": "{coach_id}"}}"#);

    let error = serde_json::from_str::<UpdateRoleParams>(&body)
        .expect_err("coach_id must be refused, not ignored");

    assert!(
        error.to_string().contains("unknown field"),
        "the caller must be told which key was rejected: {error}"
    );
}

/// The role is PascalCase on the wire and lowercase in Postgres. Reading the
/// column or a migration suggests lowercase, so the wrong case is easy to send and
/// the resulting 422 is easy to misread as a logic bug.
#[test]
fn update_role_params_reads_the_pascal_case_wire_form() {
    let params: UpdateRoleParams =
        serde_json::from_str(r#"{"role": "Admin"}"#).expect("PascalCase is the wire form");
    assert_eq!(params.role, Role::Admin);

    serde_json::from_str::<UpdateRoleParams>(r#"{"role": "admin"}"#)
        .expect_err("the lowercase database form is not the wire form");
}

/// `flatten` puts `relationship` beside the user fields rather than nesting it, and
/// leaves a body without one still valid. Nesting either would break deployed clients.
#[test]
fn create_member_params_reads_relationship_beside_the_flattened_user_fields() {
    let with_user_id = Id::new_v4();
    let user_fields = r#"
        "first_name": "Ada",
        "last_name": "Lovelace",
        "display_name": "Ada",
        "email": "ada@example.com",
        "timezone": "UTC"
    "#;

    let without: CreateMemberParams = serde_json::from_str(&format!("{{{user_fields}}}"))
        .expect("a body without a relationship must still deserialize");
    assert_eq!(without.user.email, "ada@example.com");
    assert!(without.relationship.is_none());

    let with: CreateMemberParams = serde_json::from_str(&format!(
        r#"{{{user_fields}, "relationship": {{"with_user_id": "{with_user_id}", "kind": "colleague"}}}}"#
    ))
    .expect("relationship must be read at the same level as the user fields");
    let relationship = with.relationship.expect("the relationship is read");
    assert_eq!(relationship.with_user_id, with_user_id);
    assert_eq!(relationship.kind, Kind::Colleague);
    assert_eq!(with.user.email, "ada@example.com");
}

/// `coach_id` was replaced by `relationship`; a stale client must be refused rather than
/// led to believe a coach was assigned.
#[test]
fn attach_role_params_refuses_the_replaced_coach_id() {
    let body = format!(r#"{{"role": "User", "coach_id": "{}"}}"#, Id::new_v4());

    let error = serde_json::from_str::<AttachRoleParams>(&body)
        .expect_err("coach_id must be refused, not ignored");

    assert!(
        error.to_string().contains("unknown field"),
        "the caller must be told which key was rejected: {error}"
    );
}

/// The relationship's kind decides who coaches whom, so it may not be left out.
#[test]
fn a_relationship_without_a_kind_is_refused() {
    let body = format!(
        r#"{{"role": "User", "relationship": {{"with_user_id": "{}"}}}}"#,
        Id::new_v4()
    );

    serde_json::from_str::<AttachRoleParams>(&body).expect_err("kind is required");
}

fn update_params(start: Option<&str>, end: Option<&str>) -> UpdateParams {
    UpdateParams {
        email: None,
        current_password: None,
        first_name: Some("Ada".to_string()),
        last_name: None,
        display_name: None,
        github_profile_url: None,
        timezone: None,
        default_coaching_session_duration_minutes: None,
        reschedule_notice_hours: None,
        working_hours_start: start.map(|time| Some(time.to_string())),
        working_hours_end: end.map(|time| Some(time.to_string())),
    }
}

/// Raw strings must never reach a TIME column; only parsed times may.
#[test]
fn update_user_writes_parsed_working_hours_with_the_profile_fields() {
    let map = UpdateUser::try_from(update_params(Some("09:00"), Some("17:00")))
        .expect("valid working hours")
        .into_update_map();

    let time = |h| Some(Value::ChronoTime(NaiveTime::from_hms_opt(h, 0, 0)));
    assert_eq!(map.get_value("working_hours_start").cloned(), time(9));
    assert_eq!(map.get_value("working_hours_end").cloned(), time(17));
    assert!(map.get_value("first_name").is_some());
}

#[test]
fn update_user_rejects_working_hours_off_the_step() {
    let error = UpdateUser::try_from(update_params(Some("09:15"), None))
        .expect_err("09:15 is not on a 30-minute step");

    assert!(matches!(
        error,
        Error::Domain(DomainError {
            error_kind: DomainErrorKind::Validation(_),
            ..
        })
    ));
}

/// A null cannot clear a NOT NULL column, so it must fail rather than read as omitted.
#[test]
fn update_user_rejects_a_null_working_hours_value() {
    let params: UpdateParams =
        serde_json::from_str(r#"{"working_hours_end":null,"first_name":"Changed"}"#)
            .expect("the body deserializes");

    let error = UpdateUser::try_from(params).expect_err("null is not HH:MM");

    assert!(matches!(
        error,
        Error::Domain(DomainError {
            error_kind: DomainErrorKind::Validation(ref message),
            ..
        }) if message.starts_with("working_hours_end")
    ));
}

/// Only a parsed zone may reach the column.
#[test]
fn update_user_writes_the_parsed_time_zone() {
    let params = UpdateParams {
        timezone: Some("Europe/London".to_string()),
        ..update_params(None, None)
    };

    let map = UpdateUser::try_from(params)
        .expect("an IANA zone")
        .into_update_map();

    assert_eq!(
        map.get_value("timezone"),
        Some(&Value::String(Some("Europe/London".to_string())))
    );
}

#[test]
fn update_user_refuses_a_zone_that_names_none() {
    let params = UpdateParams {
        timezone: Some("Mars/Base".to_string()),
        ..update_params(None, None)
    };

    let error = UpdateUser::try_from(params).expect_err("no such zone");

    assert!(matches!(
        error,
        Error::Web(WebErrorKind::InvalidTimezone(ref raw)) if raw == "Mars/Base"
    ));
}

#[test]
fn update_user_carries_only_the_parsed_working_hours_sent() {
    let start = NaiveTime::from_hms_opt(9, 30, 0).expect("valid time");
    let map = UpdateUser {
        params: update_params(None, None),
        timezone: None,
        working_hours: WorkingHoursPatch {
            start: Some(start),
            end: None,
        },
    }
    .into_update_map();

    assert_eq!(
        map.get_value("working_hours_start"),
        Some(&Value::ChronoTime(Some(start)))
    );
    assert!(map.get_value("working_hours_end").is_none());
}

#[tokio::test]
async fn a_working_hours_validation_error_renders_a_422_body() {
    let response = Error::from(DomainError {
        source: None,
        error_kind: DomainErrorKind::Validation(
            "working_hours_end must be HH:MM on a 30-minute step".to_string(),
        ),
    })
    .into_response();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("body is JSON");
    assert_eq!(
        body,
        serde_json::json!({
            "status_code": 422,
            "error": "validation_error",
            "message": "working_hours_end must be HH:MM on a 30-minute step",
        })
    );
}
