use crate::actions::Model;
use crate::coaching_relationship;
use crate::coaching_relationships;
use crate::coaching_session;
use crate::emails::AssignmentNotice;
use crate::error::{reason, Error};
use crate::events::{DomainEvent, EventPublisher};
use crate::{users, Id};
use entity_api::query::{IntoQueryFilterMap, QuerySort};
use entity_api::status::Status;
use entity_api::{actions, actions_user, query};
use log::*;
use sea_orm::{DatabaseConnection, TransactionTrait};
use service::config::Config;

// Mutations that emit SSE (create_with_assignees, update_with_assignees, update_status,
// delete_by_id) are wrapped below; the rest are direct re-exports.
pub use entity_api::action::{
    create, find_by_coaching_relationship, find_by_coaching_session, find_by_id,
    find_by_id_with_assignees, find_by_user, find_by_user_relationships, update,
    ActionWithAssignees, AssigneeFilter, AssigneeScope, CallerVisibility, FindByRelationshipParams,
    FindByUserParams, Scope,
};

/// The user `scope` names in `relationship`, asked by `caller_id`. Refuses with a 422
/// (`assignee_scope_not_applicable`) a role scope no participant of `relationship` holds.
pub fn assignee_user_id(
    relationship: &coaching_relationships::Model,
    scope: &AssigneeScope,
    caller_id: Id,
) -> Result<Id, Error> {
    scope.user_id_in(relationship, caller_id).ok_or_else(|| {
        Error::invalid_because(
            reason::ASSIGNEE_SCOPE_NOT_APPLICABLE,
            "No participant of this relationship holds that assignee role; scope by user id instead.",
        )
    })
}

pub async fn find_by<P>(db: &DatabaseConnection, params: P) -> Result<Vec<Model>, Error>
where
    P: IntoQueryFilterMap + QuerySort<actions::Column>,
{
    let actions = query::find_by::<actions::Entity, actions::Column, P>(db, params).await?;
    Ok(actions)
}

/// Finds actions with their assignee IDs.
///
/// This fetches actions matching the given parameters and includes
/// the assignee user IDs for each action.
pub async fn find_by_with_assignees<P>(
    db: &DatabaseConnection,
    params: P,
) -> Result<Vec<ActionWithAssignees>, Error>
where
    P: IntoQueryFilterMap + QuerySort<actions::Column>,
{
    let actions = query::find_by::<actions::Entity, actions::Column, P>(db, params).await?;

    // Batch fetch all assignees for all actions in one query (avoids N+1 issue)
    let action_ids = actions.iter().map(|a| a.id).collect();
    let mut assignees_map = actions_user::find_assignees_for_actions(db, action_ids).await?;

    // Build results with assignees from the map
    let mut result = Vec::with_capacity(actions.len());
    for action in actions {
        let assignee_ids = assignees_map.remove(&action.id).unwrap_or_default();
        result.push(ActionWithAssignees {
            action,
            assignee_ids,
        });
    }

    Ok(result)
}

/// Returns the user IDs currently assigned to the given action.
pub async fn find_assignee_ids(
    db: &DatabaseConnection,
    action_id: crate::Id,
) -> Result<Vec<crate::Id>, Error> {
    Ok(actions_user::find_user_ids_by_action_id(db, action_id).await?)
}

/// Best-effort SSE notify set for an action: the participants of the action's session. The DB
/// write is the contract; a failed lookup must NOT fail the mutation, so log and return None.
async fn action_notify_user_ids(
    db: &DatabaseConnection,
    coaching_session_id: Id,
) -> Option<Vec<Id>> {
    match coaching_session::find_participant_ids(db, coaching_session_id).await {
        Ok(ids) => Some(ids),
        Err(e) => {
            error!("action SSE: failed to resolve participants for session {coaching_session_id}: {e:?}");
            None
        }
    }
}

/// Publishes `ActionCreated` or `ActionUpdated` carrying the full action (with assignees).
pub(crate) async fn publish_action_changed(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    action: &ActionWithAssignees,
    created: bool,
) {
    let coaching_session_id = action.action.coaching_session_id;
    let Some(notify_user_ids) = action_notify_user_ids(db, coaching_session_id).await else {
        return;
    };
    let payload = match serde_json::to_value(action) {
        Ok(payload) => payload,
        Err(e) => {
            error!(
                "action SSE: failed to serialize action for session {coaching_session_id}: {e:?}"
            );
            return;
        }
    };
    let event = if created {
        DomainEvent::ActionCreated {
            coaching_session_id,
            action: payload,
            notify_user_ids,
        }
    } else {
        DomainEvent::ActionUpdated {
            coaching_session_id,
            action: payload,
            notify_user_ids,
        }
    };
    event_publisher.publish(event).await;
}

/// Creates an action in `relationship` (with optional assignees) owned by `assigner`, writes
/// each assignee's assignment email in the same transaction, and publishes `ActionCreated` to
/// both participants.
pub async fn create_with_assignees(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    config: &Config,
    relationship: &coaching_relationships::Model,
    action_model: Model,
    assigner: &users::Model,
    assignee_ids: Option<Vec<Id>>,
) -> Result<ActionWithAssignees, Error> {
    let notice = AssignmentNotice::of(
        db,
        config,
        relationship,
        action_model.goal_id,
        assignee_ids.as_deref().unwrap_or_default(),
    )
    .await;

    let coaching_session_id = action_model.coaching_session_id;
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let action = match entity_api::action::create_with_assignees(
        &txn,
        action_model,
        assigner.id,
        assignee_ids,
    )
    .await
    {
        Ok(action) => action,
        Err(err) => {
            // The lookup reads through the pool, so the failed transaction goes first.
            drop(txn);
            return Err(coaching_session::cancelled_under(db, coaching_session_id, err).await);
        }
    };
    AssignmentNotice::enqueue(
        notice.as_ref(),
        &txn,
        &action.action,
        &action.assignee_ids,
        assigner.id,
    )
    .await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;

    publish_action_changed(db, event_publisher, &action, true).await;
    Ok(action)
}

/// A new assignee list for an action of `relationship`.
pub struct Reassignment<'a> {
    pub relationship: &'a coaching_relationships::Model,
    pub assignee_ids: Vec<Id>,
}

/// Updates an action, and its assignees when `reassignment` is given, as `assigner`; writes
/// the assignment email of each assignee it adds in the same transaction, and publishes
/// `ActionUpdated`.
pub async fn update_with_assignees(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    config: &Config,
    id: Id,
    model: Model,
    assigner: &users::Model,
    reassignment: Option<Reassignment<'_>>,
) -> Result<ActionWithAssignees, Error> {
    // Loaded for every requested assignee: who was added is known only under the row lock.
    let notice = match &reassignment {
        Some(change) => {
            AssignmentNotice::of(
                db,
                config,
                change.relationship,
                model.goal_id,
                &change.assignee_ids,
            )
            .await
        }
        None => None,
    };

    let relationship = reassignment.as_ref().map(|change| change.relationship);
    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let (action, previous) = entity_api::action::update_with_assignees(
        &txn,
        id,
        model,
        reassignment.map(|change| change.assignee_ids),
    )
    .await?;
    // Who was added is decided from the assignees read under the row lock.
    let added = action.added_assignees(&previous);
    if let Some(relationship) = relationship {
        coaching_relationship::ensure_assignees_are_members(&txn, relationship, &added).await?;
    }
    AssignmentNotice::enqueue(notice.as_ref(), &txn, &action.action, &added, assigner.id).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;

    publish_action_changed(db, event_publisher, &action, false).await;
    Ok(action)
}

/// Updates an action's status and publishes `ActionUpdated` (with assignees re-read for the payload).
pub async fn update_status(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    id: Id,
    status: Status,
) -> Result<Model, Error> {
    let action = entity_api::action::update_status(db, id, status).await?;
    match entity_api::action::find_by_id_with_assignees(db, id).await {
        Ok(with_assignees) => {
            publish_action_changed(db, event_publisher, &with_assignees, false).await;
        }
        Err(e) => {
            error!("action SSE: failed to re-read assignees for action {id} after status update; skipping ActionUpdated: {e:?}");
        }
    }
    Ok(action)
}

/// Deletes an action and publishes `ActionDeleted`. Captures the session id before deletion.
pub async fn delete_by_id(
    db: &DatabaseConnection,
    event_publisher: &EventPublisher,
    id: Id,
) -> Result<(), Error> {
    let coaching_session_id = entity_api::action::find_by_id(db, id)
        .await?
        .coaching_session_id;
    entity_api::action::delete_by_id(db, id).await?;
    if let Some(notify_user_ids) = action_notify_user_ids(db, coaching_session_id).await {
        event_publisher
            .publish(DomainEvent::ActionDeleted {
                coaching_session_id,
                action_id: id,
                notify_user_ids,
            })
            .await;
    }
    Ok(())
}

#[cfg(test)]
#[cfg(feature = "mock")]
mod tests {
    use super::*;
    use crate::test_utils::mock::{
        both_participants_are_members, recording_publisher, user_with_email, Mailbox,
    };
    use crate::{coaching_relationships, coaching_sessions};
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};

    fn action_model(coaching_session_id: Id) -> Model {
        let now = chrono::Utc::now().fixed_offset();
        Model {
            id: Id::new_v4(),
            coaching_session_id,
            goal_id: None,
            user_id: Id::new_v4(),
            body: Some("Do the thing".to_string()),
            due_by: None,
            status: Status::default(),
            status_changed_at: now,
            created_at: now,
            updated_at: now,
        }
    }

    fn session_with_relationship(
        coaching_session_id: Id,
    ) -> (coaching_sessions::Model, coaching_relationships::Model) {
        let now = chrono::Utc::now().fixed_offset();
        let relationship_id = Id::new_v4();
        let session = coaching_sessions::Model {
            id: coaching_session_id,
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
            created_at: now,
            updated_at: now,
            hydrated_at: None,
            scheduled_by_user_id: Id::nil(),
            meeting_url_created_by_user_id: None,
        };
        let relationship = coaching_relationships::Model {
            id: relationship_id,
            organization_id: Id::new_v4(),
            coach_id: Id::new_v4(),
            coachee_id: Id::new_v4(),
            kind: crate::coaching_relationship_kind::Kind::Coaching,
            slug: "test-slug".to_string(),
            created_at: now,
            updated_at: now,
        };
        (session, relationship)
    }

    fn assert_one_action_event(
        events: &[DomainEvent],
        expected_session_id: Id,
        expect_created: bool,
    ) {
        assert_eq!(events.len(), 1, "expected exactly one published event");
        match &events[0] {
            DomainEvent::ActionCreated {
                coaching_session_id,
                ..
            } if expect_created => {
                assert_eq!(*coaching_session_id, expected_session_id);
            }
            DomainEvent::ActionUpdated {
                coaching_session_id,
                ..
            } if !expect_created => {
                assert_eq!(*coaching_session_id, expected_session_id);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn create_with_assignees_publishes_action_created() {
        let session_id = Id::new_v4();
        let action = action_model(session_id);
        let (publisher, events) = recording_publisher();

        // create (INSERT RETURNING) → participant lookup (find_also_related) → membership filter.
        // No assignee query (None).
        let (session, relationship) = session_with_relationship(session_id);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![action.clone()]])
            .append_query_results(vec![vec![(session, relationship.clone())]])
            .append_query_results([both_participants_are_members(&relationship)])
            .into_connection();

        let result = create_with_assignees(
            &db,
            &publisher,
            &Config::default(),
            &relationship,
            action.clone(),
            &user_with_email("owner@example.com"),
            None,
        )
        .await;

        assert!(result.is_ok());
        assert_one_action_event(&events.lock().unwrap(), session_id, true);
    }

    /// A create assigning the coachee writes the email after the action and its assignee,
    /// taking the outbox's conversation lock last before COMMIT, and calls no provider.
    #[tokio::test]
    async fn create_with_assignees_writes_the_email_last_in_its_transaction() {
        let session_id = Id::new_v4();
        let (session, relationship) = session_with_relationship(session_id);
        let (coach, coachee) = (
            user_with_email("coach@example.com"),
            user_with_email("coachee@example.com"),
        );
        let relationship = coaching_relationships::Model {
            coach_id: coach.id,
            coachee_id: coachee.id,
            ..relationship
        };
        let action = Model {
            user_id: coach.id,
            ..action_model(session_id)
        };
        let now = chrono::Utc::now().fixed_offset();
        let organization = entity::organizations::Model {
            id: relationship.organization_id,
            name: "Acme".into(),
            logo: None,
            slug: "acme".into(),
            created_at: now,
            updated_at: now,
            archived_at: None,
            archived_by: None,
        };
        let assignment = entity::actions_users::Model {
            id: Id::new_v4(),
            action_id: action.id,
            user_id: coachee.id,
            created_at: now,
            updated_at: now,
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[coach.clone()], [coachee.clone()]])
            .append_query_results([[organization]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_query_results([[action.clone()]])
            .append_query_results([[assignment]])
            .append_query_results([[(session, relationship.clone())]])
            .append_query_results([both_participants_are_members(&relationship)])
            .append_exec_results((0..10).map(|_| MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }))
            .into_connection();
        let (publisher, _) = recording_publisher();
        let mailbox = Mailbox::new().await;

        create_with_assignees(
            &db,
            &publisher,
            &mailbox.config(),
            &relationship,
            action,
            &coach,
            Some(vec![coachee.id]),
        )
        .await
        .expect("the create succeeds");

        assert!(mailbox.recipients().is_empty(), "no provider is called");
        let sql = db
            .into_transaction_log()
            .iter()
            .flat_map(|txn| txn.statements())
            .map(|stmt| stmt.sql.clone())
            .collect::<Vec<_>>();
        let at = |needle: &str| {
            sql.iter()
                .position(|q| q.contains(needle))
                .unwrap_or_else(|| panic!("no {needle}: {sql:?}"))
        };
        let begin = at("BEGIN");
        let action_row = at(r#"INSERT INTO "refactor_platform"."actions""#);
        let assignee_row = at(r#"INSERT INTO "refactor_platform"."actions_users""#);
        let outbox_lock = at("pg_advisory_xact_lock($1, $2)");
        let write = at(r#"INSERT INTO "refactor_platform"."email_outbox""#);
        let commit = at("COMMIT");
        assert!(
            begin < action_row
                && action_row < assignee_row
                && assignee_row < outbox_lock
                && outbox_lock < write
                && write < commit,
            "{sql:?}"
        );
    }

    #[tokio::test]
    async fn update_status_publishes_action_updated() {
        let session_id = Id::new_v4();
        let action = action_model(session_id);
        let (publisher, events) = recording_publisher();

        // update_status: find_by_id → UPDATE RETURNING → find_by_id_with_assignees (find_by_id +
        // assignees query) → participant lookup → membership filter.
        let (session, relationship) = session_with_relationship(session_id);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![action.clone()]])
            .append_query_results(vec![vec![action.clone()]])
            .append_query_results(vec![vec![action.clone()]])
            .append_query_results(vec![Vec::<entity::actions_users::Model>::new()])
            .append_query_results(vec![vec![(session, relationship.clone())]])
            .append_query_results([both_participants_are_members(&relationship)])
            .into_connection();

        let result = update_status(&db, &publisher, action.id, Status::default()).await;

        assert!(result.is_ok());
        assert_one_action_event(&events.lock().unwrap(), session_id, false);
    }

    #[tokio::test]
    async fn delete_by_id_publishes_action_deleted() {
        let session_id = Id::new_v4();
        let action = action_model(session_id);
        let (publisher, events) = recording_publisher();

        // delete: wrapper find_by_id → entity delete_by_id (find_by_id + DELETE) → participant
        // lookup → membership filter.
        let (session, relationship) = session_with_relationship(session_id);
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![action.clone()]])
            .append_query_results(vec![vec![action.clone()]])
            .append_exec_results(vec![MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_query_results(vec![vec![(session, relationship.clone())]])
            .append_query_results([both_participants_are_members(&relationship)])
            .into_connection();

        let result = delete_by_id(&db, &publisher, action.id).await;

        assert!(result.is_ok());
        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        match &recorded[0] {
            DomainEvent::ActionDeleted {
                coaching_session_id,
                action_id,
                ..
            } => {
                assert_eq!(*coaching_session_id, session_id);
                assert_eq!(*action_id, action.id);
            }
            other => panic!("expected ActionDeleted, got {other:?}"),
        }
    }
}

#[cfg(test)]
#[path = "action_sqlite_tests.rs"]
mod sqlite_tests;
