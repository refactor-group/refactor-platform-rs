//! Which sessions a delete refuses, and what a delete leaves behind, against a real SQL
//! engine.

use chrono::Utc;
use entity::{
    agreements, cancelled_coaching_sessions, coaching_relationships, coaching_session_topics,
    coaching_session_views, coaching_sessions,
};
use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use service::config::Config;

use super::*;
use crate::audit_events::Action;
use crate::error::EntityErrorKind;
use crate::events::EventPublisher;
use crate::test_utils::audit_event::MemoryRecorder;
use crate::test_utils::sqlite::{
    database, seed_action, seed_agreement, seed_coaching_session, seed_topic, within_time_limit,
};

async fn read(db: &DatabaseConnection, id: Id) -> Option<coaching_sessions::Model> {
    coaching_sessions::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the session reads")
}

/// Deletes `session_id`, expecting the content refusal, and checks nothing changed.
async fn assert_refused(db: &DatabaseConnection, session_id: Id) {
    let before = read(db, session_id).await.expect("the session exists");

    let err = delete(
        db,
        &Config::default(),
        &MemoryRecorder::default(),
        Id::new_v4(),
        session_id,
        Id::new_v4(),
    )
    .await
    .expect_err("a session with content is refused");

    let DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Conflict {
        details: Some(details),
        ..
    })) = err.error_kind
    else {
        panic!("expected a conflict, got {err:?}");
    };
    assert_eq!(details["reason"], "sessions_have_content");
    assert_eq!(
        details["coaching_session_id"],
        serde_json::json!(session_id)
    );
    let after = read(db, session_id).await.expect("the session survives");
    assert_eq!(after.ical_sequence, before.ical_sequence);
}

async fn seed_view(db: &DatabaseConnection, session_id: Id, user_id: Id) -> Id {
    let now = Utc::now();
    coaching_session_views::ActiveModel {
        id: Set(Id::new_v4()),
        user_id: Set(user_id),
        coaching_session_id: Set(session_id),
        last_viewed_at: Set(now.into()),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the view is seeded")
    .id
}

#[tokio::test]
async fn sd_01_a_session_with_an_action_is_refused_and_unchanged() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, user_id) = seed_coaching_session(&db).await;
        seed_action(&db, session_id, user_id, "Follow up").await;

        assert_refused(&db, session_id).await;
    })
    .await;
}

#[tokio::test]
async fn sd_02_a_session_with_an_agreement_is_refused() {
    within_time_limit(async {
        let db = database().await;
        let (with_agreement, user_id) = seed_coaching_session(&db).await;
        seed_agreement(&db, with_agreement, user_id, "Agreed").await;

        assert_refused(&db, with_agreement).await;
    })
    .await;
}

#[tokio::test]
async fn sd_03_a_session_without_content_is_deleted_with_its_topics_and_views() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, user_id) = seed_coaching_session(&db).await;
        let topic_id = seed_topic(&db, session_id, user_id, "Agenda", 0, false).await;
        let view_id = seed_view(&db, session_id, user_id).await;

        delete(
            &db,
            &Config::default(),
            &MemoryRecorder::default(),
            Id::new_v4(),
            session_id,
            user_id,
        )
        .await
        .expect("the delete succeeds");

        assert_eq!(read(&db, session_id).await, None);
        let topic = coaching_session_topics::Entity::find_by_id(topic_id)
            .one(&db)
            .await
            .expect("the topic reads");
        assert_eq!(topic, None);
        let view = coaching_session_views::Entity::find_by_id(view_id)
            .one(&db)
            .await
            .expect("the view reads");
        assert_eq!(view, None);
    })
    .await;
}

/// A proof for one relationship cannot delete another's session.
#[tokio::test]
async fn a_permit_for_another_relationship_cannot_delete_the_session() {
    within_time_limit(async {
        let db = database().await;
        let (theirs, _) = seed_coaching_session(&db).await;
        let (target, _) = seed_coaching_session(&db).await;
        let their_relationship = read(&db, theirs)
            .await
            .expect("their session exists")
            .coaching_relationship_id;
        let permit = crate::test_utils::proof::coach_permit(
            coaching_relationship::find_by_id(&db, their_relationship)
                .await
                .expect("their relationship reads"),
        );
        let session = read(&db, target).await.expect("the session exists");

        let err = with_permit::delete(
            &db,
            &Config::default(),
            &EventPublisher::new(),
            &MemoryRecorder::default(),
            &permit,
            &session,
        )
        .await
        .expect_err("another relationship's session is refused");

        assert!(matches!(
            err.error_kind,
            DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Forbidden))
        ));
        assert_eq!(read(&db, target).await, Some(session));
    })
    .await;
}

/// Session `id`'s cancellation record, if it has one.
async fn cancellation(
    db: &DatabaseConnection,
    id: Id,
) -> Option<cancelled_coaching_sessions::Model> {
    cancelled_coaching_sessions::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the record reads")
}

/// Deletes `session_id` as `user_id`, recording into `recorder`.
async fn delete_as(
    db: &DatabaseConnection,
    recorder: &MemoryRecorder,
    session_id: Id,
    user_id: Id,
) {
    delete(
        db,
        &Config::default(),
        recorder,
        Id::new_v4(),
        session_id,
        user_id,
    )
    .await
    .expect("the delete succeeds");
}

/// A deleted session leaves a record of its cancellation, and the audit log says who did it.
#[tokio::test]
async fn a_deleted_session_is_recorded_as_cancelled_by_its_actor() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, user_id) = seed_coaching_session(&db).await;
        let relationship_id = read(&db, session_id)
            .await
            .expect("the session exists")
            .coaching_relationship_id;
        let recorder = MemoryRecorder::default();

        delete_as(&db, &recorder, session_id, user_id).await;

        let record = cancellation(&db, session_id).await.expect("it is recorded");
        assert_eq!(
            (
                record.reason,
                record.coaching_relationship_id,
                record.coaching_session_series_id
            ),
            (Reason::Cancelled, relationship_id, None)
        );
        let [event] = recorder.events().try_into().expect("one event");
        assert_eq!(
            (event.action, event.actor, event.subject_id),
            (
                Action::SessionCancelled,
                Some(Actor::new(user_id)),
                session_id
            )
        );
    })
    .await;
}

/// A delete the database refuses records no cancellation.
#[tokio::test]
async fn a_refused_delete_records_no_cancellation() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, user_id) = seed_coaching_session(&db).await;
        seed_action(&db, session_id, user_id, "Follow up").await;

        assert_refused(&db, session_id).await;

        assert_eq!(cancellation(&db, session_id).await, None);
    })
    .await;
}

/// Deleting the relationship takes its cancellation records with it.
#[tokio::test]
async fn deleting_the_relationship_removes_its_cancellation_records() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, user_id) = seed_coaching_session(&db).await;
        let relationship_id = read(&db, session_id)
            .await
            .expect("the session exists")
            .coaching_relationship_id;
        delete_as(&db, &MemoryRecorder::default(), session_id, user_id).await;

        coaching_relationships::Entity::delete_by_id(relationship_id)
            .exec(&db)
            .await
            .expect("the relationship deletes");

        assert_eq!(cancellation(&db, session_id).await, None);
    })
    .await;
}

/// A write the session's foreign key refuses because the session was deleted under it, as an
/// action or agreement create racing the cancel is, answers the session's 410.
#[tokio::test]
async fn a_write_racing_the_cancel_answers_its_410() {
    within_time_limit(async {
        let db = database().await;
        let (session_id, user_id) = seed_coaching_session(&db).await;
        delete_as(&db, &MemoryRecorder::default(), session_id, user_id).await;
        let now = Utc::now().fixed_offset();

        let refused = agreements::ActiveModel {
            id: Set(Id::new_v4()),
            coaching_session_id: Set(session_id),
            body: Set(Some("Agreed".into())),
            user_id: Set(user_id),
            created_at: Set(now),
            updated_at: Set(now),
        }
        .insert(&db)
        .await
        .expect_err("the foreign key refuses it");
        let err = cancelled_under(&db, session_id, refused.into()).await;

        assert!(
            matches!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Gone {
                    error: "coaching_session_cancelled",
                    ..
                }))
            ),
            "{err:?}"
        );
    })
    .await;
}
