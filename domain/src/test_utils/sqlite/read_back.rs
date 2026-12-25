//! Reads of the rows a request may change, for asserting what it left in the database.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{NaiveDateTime, NaiveTime};
use entity::meeting_recording::MeetingRecordingStatus;
use entity::roles::Role;
use entity::status::Status;
use entity::topic_status::Status as TopicStatus;
use entity::transcript_suggestion::Status as SuggestionStatus;
use entity::{
    action_reviews, actions, actions_users, agreements, audit_events, coaching_relationships,
    coaching_session_cancellations, coaching_session_images, coaching_session_move_requests,
    coaching_session_pending_invites, coaching_session_reminders, coaching_session_requests,
    coaching_session_series, coaching_session_topics, coaching_session_views, coaching_sessions,
    coaching_sessions_goals, email_outbox, goals, meeting_recording, oauth_connections,
    organizations, transcript_analysis, transcript_segment, transcript_suggestion, user_activity,
    user_roles, users, Id,
};
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder};
use serde_json::Value;

use crate::audit_event::{verify_chain, ChainCheck};

/// One stored audit event, without its organization, time and hashes.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEntry {
    pub actor_user_id: Option<Id>,
    pub action: String,
    pub subject_type: String,
    pub subject_id: Id,
    pub details: Value,
}

/// The addressee of each email written to the outbox since the last call, sorted; the rows
/// are removed as they are read.
pub async fn take_outbox_addressees(db: &DatabaseConnection) -> Vec<String> {
    let mut addressees: Vec<String> = take_outbox_rows(db)
        .await
        .into_iter()
        .filter_map(|row| addressee(&row.request?))
        .collect();
    addressees.sort();
    addressees
}

/// Each pending email written to the outbox since the last call, as its addressee and its
/// plain text, sorted; the rows are removed as they are read.
pub async fn take_outbox_emails(db: &DatabaseConnection) -> Vec<(String, String)> {
    let mut emails: Vec<(String, String)> = take_outbox_rows(db)
        .await
        .into_iter()
        .filter_map(|row| {
            let request = row.request?;
            Some((addressee(&request)?, request["text"].as_str()?.to_string()))
        })
        .collect();
    emails.sort();
    emails
}

/// The address an outbox request is sent to.
fn addressee(request: &Value) -> Option<String> {
    request["to"][0]["email"].as_str().map(String::from)
}

/// Every row in the outbox, removed as it is read.
async fn take_outbox_rows(db: &DatabaseConnection) -> Vec<email_outbox::Model> {
    let rows = email_outbox::Entity::find()
        .all(db)
        .await
        .expect("the outbox reads");
    email_outbox::Entity::delete_many()
        .exec(db)
        .await
        .expect("the outbox clears");
    rows
}

/// Each user's stored `(last_active_at, last_login_at)`, by user.
pub async fn user_activity(
    db: &DatabaseConnection,
) -> BTreeMap<Id, (DateTimeWithTimeZone, Option<DateTimeWithTimeZone>)> {
    user_activity::Entity::find()
        .all(db)
        .await
        .expect("the activity table reads")
        .into_iter()
        .map(|row| (row.user_id, (row.last_active_at, row.last_login_at)))
        .collect()
}

/// Whether `user_id` holds any role in `organization_id`.
pub async fn holds_role(db: &DatabaseConnection, user_id: Id, organization_id: Id) -> bool {
    user_roles::Entity::find()
        .filter(user_roles::Column::UserId.eq(user_id))
        .filter(user_roles::Column::OrganizationId.eq(organization_id))
        .one(db)
        .await
        .expect("the role reads")
        .is_some()
}

/// The role `user_id` holds in `organization_id`, if any.
pub async fn role_in(db: &DatabaseConnection, user_id: Id, organization_id: Id) -> Option<Role> {
    user_roles::Entity::find()
        .filter(user_roles::Column::UserId.eq(user_id))
        .filter(user_roles::Column::OrganizationId.eq(organization_id))
        .one(db)
        .await
        .expect("the role reads")
        .map(|role| role.role)
}

/// The id of the organization named `name`, if there is one.
pub async fn organization_named(db: &DatabaseConnection, name: &str) -> Option<Id> {
    organizations::Entity::find()
        .filter(organizations::Column::Name.eq(name))
        .one(db)
        .await
        .expect("the organization reads")
        .map(|organization| organization.id)
}

/// The organization's name and whether it is archived, or `None` once it is deleted.
pub async fn organization_state(
    db: &DatabaseConnection,
    organization_id: Id,
) -> Option<(String, bool)> {
    organizations::Entity::find_by_id(organization_id)
        .one(db)
        .await
        .expect("the organization reads")
        .map(|organization| (organization.name, organization.archived_at.is_some()))
}

/// The user's stored working hours, start and end.
pub async fn working_hours(db: &DatabaseConnection, user_id: Id) -> Option<(NaiveTime, NaiveTime)> {
    users::Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("the user reads")
        .map(|user| (user.working_hours_start, user.working_hours_end))
}

/// The user's stored first name.
pub async fn first_name(db: &DatabaseConnection, user_id: Id) -> Option<String> {
    users::Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("the user reads")
        .map(|user| user.first_name)
}

/// The user's stored time zone.
pub async fn timezone(db: &DatabaseConnection, user_id: Id) -> Option<String> {
    users::Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("the user reads")
        .map(|user| user.timezone)
}

/// The user's stored password hash.
pub async fn password_hash(db: &DatabaseConnection, user_id: Id) -> Option<String> {
    users::Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("the user reads")
        .and_then(|user| user.password)
}

/// The session's stored start and duration, or `None` once it is deleted.
pub async fn session_schedule(
    db: &DatabaseConnection,
    session_id: Id,
) -> Option<(NaiveDateTime, i16)> {
    coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .map(|session| (session.date, session.duration_minutes))
}

/// The session's relationship, or `None` once it is deleted.
pub async fn session_relationship(db: &DatabaseConnection, session_id: Id) -> Option<Id> {
    coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .map(|session| session.coaching_relationship_id)
}

/// The session's calendar SEQUENCE, or `None` once it is deleted.
pub async fn session_ical_sequence(db: &DatabaseConnection, session_id: Id) -> Option<i32> {
    coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .map(|session| session.ical_sequence)
}

/// Ids of the session's agreements and actions.
pub async fn session_content(db: &DatabaseConnection, session_id: Id) -> BTreeSet<Id> {
    let agreements = agreements::Entity::find()
        .filter(agreements::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the agreements read")
        .into_iter()
        .map(|agreement| agreement.id);
    let actions = actions::Entity::find()
        .filter(actions::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the actions read")
        .into_iter()
        .map(|action| action.id);
    agreements.chain(actions).collect()
}

/// Each user's review marker on the action, by user, as stored.
pub async fn action_review_markers(db: &DatabaseConnection, action_id: Id) -> BTreeMap<Id, String> {
    action_reviews::Entity::find()
        .filter(action_reviews::Column::ActionId.eq(action_id))
        .all(db)
        .await
        .expect("the review markers read")
        .into_iter()
        .map(|review| (review.user_id, review.last_reviewed_at.to_rfc3339()))
        .collect()
}

/// The action's assignees, or `None` when there is no such action.
pub async fn action_assignees(db: &DatabaseConnection, action_id: Id) -> Option<BTreeSet<Id>> {
    actions::Entity::find_by_id(action_id)
        .one(db)
        .await
        .expect("the action reads")?;
    Some(
        actions_users::Entity::find()
            .filter(actions_users::Column::ActionId.eq(action_id))
            .all(db)
            .await
            .expect("the assignments read")
            .into_iter()
            .map(|assignment| assignment.user_id)
            .collect(),
    )
}

/// The session's title, or `None` once it is deleted.
pub async fn session_title(db: &DatabaseConnection, session_id: Id) -> Option<Option<String>> {
    coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .map(|session| session.title)
}

/// Ids of every session in the relationship.
pub async fn relationship_sessions(db: &DatabaseConnection, relationship_id: Id) -> BTreeSet<Id> {
    coaching_sessions::Entity::find()
        .filter(coaching_sessions::Column::CoachingRelationshipId.eq(relationship_id))
        .all(db)
        .await
        .expect("the sessions read")
        .into_iter()
        .map(|session| session.id)
        .collect()
}

/// Ids of every series in the relationship.
pub async fn relationship_series(db: &DatabaseConnection, relationship_id: Id) -> BTreeSet<Id> {
    coaching_session_series::Entity::find()
        .filter(coaching_session_series::Column::CoachingRelationshipId.eq(relationship_id))
        .all(db)
        .await
        .expect("the series read")
        .into_iter()
        .map(|series| series.id)
        .collect()
}

/// Every cancellation notice in the relationship, oldest first.
pub async fn relationship_cancellations(
    db: &DatabaseConnection,
    relationship_id: Id,
) -> Vec<coaching_session_cancellations::Model> {
    coaching_session_cancellations::Entity::find()
        .filter(coaching_session_cancellations::Column::CoachingRelationshipId.eq(relationship_id))
        .order_by_asc(coaching_session_cancellations::Column::CancelledAt)
        .order_by_asc(coaching_session_cancellations::Column::Id)
        .all(db)
        .await
        .expect("the notices read")
}

/// The relationship's only cancellation notice.
pub async fn only_relationship_cancellation(
    db: &DatabaseConnection,
    relationship_id: Id,
) -> coaching_session_cancellations::Model {
    let [notice] = <[_; 1]>::try_from(relationship_cancellations(db, relationship_id).await)
        .unwrap_or_else(|notices| panic!("one notice, not {notices:?}"));
    notice
}

/// The series' rule, calendar SEQUENCE and sessions with their starts, or `None` once it is
/// deleted.
pub async fn series_state(
    db: &DatabaseConnection,
    series_id: Id,
) -> Option<(serde_json::Value, i32, BTreeSet<(Id, NaiveDateTime)>)> {
    let series = coaching_session_series::Entity::find_by_id(series_id)
        .one(db)
        .await
        .expect("the series reads")?;
    let sessions = coaching_sessions::Entity::find()
        .filter(coaching_sessions::Column::CoachingSessionSeriesId.eq(series_id))
        .all(db)
        .await
        .expect("the series sessions read")
        .into_iter()
        .map(|session| (session.id, session.date))
        .collect();
    Some((series.rule, series.ical_sequence, sessions))
}

/// Ids of the users who marked the session viewed.
pub async fn session_viewers(db: &DatabaseConnection, session_id: Id) -> BTreeSet<Id> {
    coaching_session_views::Entity::find()
        .filter(coaching_session_views::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the views read")
        .into_iter()
        .map(|view| view.user_id)
        .collect()
}

/// Every relationship from `coach_id` to `coachee_id`.
pub async fn relationships_between(
    db: &DatabaseConnection,
    coach_id: Id,
    coachee_id: Id,
) -> Vec<coaching_relationships::Model> {
    coaching_relationships::Entity::find()
        .filter(coaching_relationships::Column::CoachId.eq(coach_id))
        .filter(coaching_relationships::Column::CoacheeId.eq(coachee_id))
        .all(db)
        .await
        .expect("the relationships read")
}

/// The relationship row, or `None` once it is deleted.
pub async fn relationship_row(
    db: &DatabaseConnection,
    relationship_id: Id,
) -> Option<coaching_relationships::Model> {
    coaching_relationships::Entity::find_by_id(relationship_id)
        .one(db)
        .await
        .expect("the relationship reads")
}

/// The start each user's reminder for the session is recorded as sent for, by user.
pub async fn reminders_sent(
    db: &DatabaseConnection,
    session_id: Id,
) -> BTreeMap<Id, NaiveDateTime> {
    coaching_session_reminders::Entity::find()
        .filter(coaching_session_reminders::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the reminders read")
        .into_iter()
        .map(|reminder| (reminder.user_id, reminder.sent_for_start))
        .collect()
}

/// Every owed invite, as (the session or series it is for, the participant owed it).
pub async fn pending_invites(db: &DatabaseConnection) -> BTreeSet<(Id, Id)> {
    coaching_session_pending_invites::Entity::find()
        .all(db)
        .await
        .expect("the owed invites read")
        .into_iter()
        .filter_map(|row| {
            row.coaching_session_id
                .or(row.coaching_session_series_id)
                .map(|target| (target, row.user_id))
        })
        .collect()
}

/// The id of the user with `email`, if there is one.
pub async fn user_with_email(db: &DatabaseConnection, email: &str) -> Option<Id> {
    users::Entity::find()
        .filter(users::Column::Email.eq(email))
        .one(db)
        .await
        .expect("the user reads")
        .map(|user| user.id)
}

/// User `id` with its roles, as the signed-in user is loaded.
pub async fn user(db: &DatabaseConnection, id: Id) -> users::Model {
    entity_api::user::find_by_id(db, id)
        .await
        .expect("the user reads")
}

/// Whether the user still exists.
pub async fn user_exists(db: &DatabaseConnection, user_id: Id) -> bool {
    users::Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("the user reads")
        .is_some()
}

/// The suggestion's status and the entity accepting it created.
pub async fn suggestion_outcome(
    db: &DatabaseConnection,
    suggestion_id: Id,
) -> (SuggestionStatus, Option<Id>) {
    transcript_suggestion::Entity::find_by_id(suggestion_id)
        .one(db)
        .await
        .expect("the suggestion reads")
        .map(|suggestion| (suggestion.status, suggestion.created_entity_id))
        .expect("the suggestion exists")
}

/// The agreement's body, or `None` once it is deleted.
pub async fn agreement_body(db: &DatabaseConnection, agreement_id: Id) -> Option<Option<String>> {
    agreements::Entity::find_by_id(agreement_id)
        .one(db)
        .await
        .expect("the agreement reads")
        .map(|agreement| agreement.body)
}

/// The action's body and status, or `None` once it is deleted.
pub async fn action_state(
    db: &DatabaseConnection,
    action_id: Id,
) -> Option<(Option<String>, Status)> {
    actions::Entity::find_by_id(action_id)
        .one(db)
        .await
        .expect("the action reads")
        .map(|action| (action.body, action.status))
}

/// The goal's title, body and status, or `None` once it is deleted.
pub async fn goal_state(
    db: &DatabaseConnection,
    goal_id: Id,
) -> Option<(Option<String>, Option<String>, Status)> {
    goals::Entity::find_by_id(goal_id)
        .one(db)
        .await
        .expect("the goal reads")
        .map(|goal| (goal.title, goal.body, goal.status))
}

/// Ids of every goal in the relationship.
pub async fn relationship_goals(db: &DatabaseConnection, relationship_id: Id) -> BTreeSet<Id> {
    goals::Entity::find()
        .filter(goals::Column::CoachingRelationshipId.eq(relationship_id))
        .all(db)
        .await
        .expect("the goals read")
        .into_iter()
        .map(|goal| goal.id)
        .collect()
}

/// Ids of the goals linked to the session.
pub async fn session_goals(db: &DatabaseConnection, session_id: Id) -> BTreeSet<Id> {
    coaching_sessions_goals::Entity::find()
        .filter(coaching_sessions_goals::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the goal links read")
        .into_iter()
        .map(|link| link.goal_id)
        .collect()
}

/// A topic as stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopicRow {
    pub session: Id,
    pub author: Id,
    pub body: String,
    pub status: TopicStatus,
    pub display_order: i32,
    pub deleted: bool,
}

/// The topic, deleted or not, or `None` when there is no such topic.
pub async fn topic_row(db: &DatabaseConnection, topic_id: Id) -> Option<TopicRow> {
    coaching_session_topics::Entity::find_by_id(topic_id)
        .one(db)
        .await
        .expect("the topic reads")
        .map(|topic| TopicRow {
            session: topic.coaching_session_id,
            author: topic.user_id,
            body: topic.body,
            status: topic.status,
            display_order: topic.display_order,
            deleted: topic.deleted_at.is_some(),
        })
}

/// Ids of every topic in the session, deleted ones included.
pub async fn session_topics(db: &DatabaseConnection, session_id: Id) -> BTreeSet<Id> {
    coaching_session_topics::Entity::find()
        .filter(coaching_session_topics::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the topics read")
        .into_iter()
        .map(|topic| topic.id)
        .collect()
}

/// Ids of the transcription's segments.
pub async fn transcription_segments(db: &DatabaseConnection, transcription_id: Id) -> BTreeSet<Id> {
    transcript_segment::Entity::find()
        .filter(transcript_segment::Column::TranscriptionId.eq(transcription_id))
        .all(db)
        .await
        .expect("the segments read")
        .into_iter()
        .map(|segment| segment.id)
        .collect()
}

/// The meeting recording `id` as stored.
pub async fn meeting_recording(db: &DatabaseConnection, id: Id) -> meeting_recording::Model {
    meeting_recording::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the recording reads")
        .expect("the recording exists")
}

/// The move request `id` as stored.
pub async fn move_request(
    db: &DatabaseConnection,
    id: Id,
) -> coaching_session_move_requests::Model {
    coaching_session_move_requests::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the request reads")
        .expect("the request exists")
}

/// The session request `id` as stored.
pub async fn session_request(db: &DatabaseConnection, id: Id) -> coaching_session_requests::Model {
    coaching_session_requests::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the request reads")
        .expect("the request exists")
}

/// The move request `viewer_id` is shown on session `session_id` as stored, if any.
pub async fn shown_move_request(
    db: &DatabaseConnection,
    session_id: Id,
    viewer_id: Id,
) -> Option<coaching_session_move_requests::Model> {
    let session = coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .expect("the session exists");
    entity_api::coaching_session_move_request::find_shown_to(db, viewer_id, [&session])
        .await
        .expect("the requests read")
        .remove(&session_id)
}

/// Ids of the session's meeting recordings.
pub async fn session_recordings(db: &DatabaseConnection, session_id: Id) -> BTreeSet<Id> {
    meeting_recording::Entity::find()
        .filter(meeting_recording::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the recordings read")
        .into_iter()
        .map(|recording| recording.id)
        .collect()
}

/// The recording's bot id and status.
pub async fn recording_state(
    db: &DatabaseConnection,
    recording_id: Id,
) -> Option<(Option<String>, MeetingRecordingStatus)> {
    meeting_recording::Entity::find_by_id(recording_id)
        .one(db)
        .await
        .expect("the recording reads")
        .map(|recording| (recording.bot_id, recording.status))
}

/// Whether the transcription has an action scan, in any state.
pub async fn transcription_scanned(db: &DatabaseConnection, transcription_id: Id) -> bool {
    transcript_analysis::Entity::find()
        .filter(transcript_analysis::Column::TranscriptionId.eq(transcription_id))
        .one(db)
        .await
        .expect("the scan reads")
        .is_some()
}

/// Ids of the session's note images, deleted ones included.
pub async fn session_images(db: &DatabaseConnection, session_id: Id) -> BTreeSet<Id> {
    coaching_session_images::Entity::find()
        .filter(coaching_session_images::Column::CoachingSessionId.eq(session_id))
        .all(db)
        .await
        .expect("the images read")
        .into_iter()
        .map(|image| image.id)
        .collect()
}

/// Whether the image is marked deleted, or `None` when there is no such image.
pub async fn image_deleted(db: &DatabaseConnection, image_id: Id) -> Option<bool> {
    coaching_session_images::Entity::find_by_id(image_id)
        .one(db)
        .await
        .expect("the image reads")
        .map(|image| image.deleted_at.is_some())
}

/// The session's meeting link, or `None` once it is deleted.
pub async fn session_meeting_url(
    db: &DatabaseConnection,
    session_id: Id,
) -> Option<Option<String>> {
    coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .map(|session| session.meeting_url)
}

/// Ids of the users holding any provider connection.
pub async fn connected_users(db: &DatabaseConnection) -> BTreeSet<Id> {
    oauth_connections::Entity::find()
        .all(db)
        .await
        .expect("the connections read")
        .into_iter()
        .map(|connection| connection.user_id)
        .collect()
}

/// The organization's audit events in chain order. Panics unless its chain verifies.
pub async fn verified_audit_trail(db: &DatabaseConnection, organization_id: Id) -> Vec<AuditEntry> {
    let events = audit_events::Entity::find()
        .filter(audit_events::Column::OrganizationId.eq(organization_id))
        .order_by_asc(audit_events::Column::OccurredAt)
        .order_by_asc(audit_events::Column::Id)
        .all(db)
        .await
        .expect("the audit events read");
    assert_eq!(
        verify_chain(db, organization_id)
            .await
            .expect("the chain reads"),
        ChainCheck::Intact {
            count: events.len() as u64
        }
    );
    events
        .into_iter()
        .map(|event| AuditEntry {
            actor_user_id: event.actor_user_id,
            action: event.action,
            subject_type: event.subject_type,
            subject_id: event.subject_id,
            details: event.details,
        })
        .collect()
}
