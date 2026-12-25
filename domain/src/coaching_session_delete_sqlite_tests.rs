//! Which sessions a delete refuses, and what a delete leaves behind, against a real SQL
//! engine.

use chrono::{TimeDelta, Utc};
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
use crate::test_utils::config::composing;
use crate::test_utils::sqlite::fixture::{
    make_colleagues, remove_roles, seed_members_session_starting_in, seed_session_starting_in,
};
use crate::test_utils::sqlite::read_back::{relationship_cancellations, take_outbox_addressees};
use crate::test_utils::sqlite::{
    database, relationship_of, seed_action, seed_agreement, seed_coaching_session, seed_topic,
    within_time_limit,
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

    let relationship = relationship_of(db, session_id).await;
    let err = delete(
        db,
        &Config::default(),
        &MemoryRecorder::default(),
        &relationship,
        session_id,
        relationship.coach_id,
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

        cancel(&db, session_id, user_id).await;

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

/// Deletes `session_id` as `user_id`, recording into `recorder`, composing its emails.
async fn delete_as(
    db: &DatabaseConnection,
    recorder: &MemoryRecorder,
    session_id: Id,
    user_id: Id,
) {
    delete(
        db,
        &composing(),
        recorder,
        &relationship_of(db, session_id).await,
        session_id,
        user_id,
    )
    .await
    .expect("the delete succeeds");
}

/// Deletes `session_id` as `user_id`, composing its emails.
async fn cancel(db: &DatabaseConnection, session_id: Id, user_id: Id) {
    delete_as(db, &MemoryRecorder::default(), session_id, user_id).await;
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
        cancel(&db, session_id, user_id).await;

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
        cancel(&db, session_id, user_id).await;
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

/// [`seed_members_session_starting_in`], a week out.
async fn members_upcoming_session(db: &DatabaseConnection) -> (coaching_relationships::Model, Id) {
    seed_members_session_starting_in(db, TimeDelta::weeks(1)).await
}

/// A cancel leaves the other participant one unseen notice naming the session and its start.
#[tokio::test]
async fn a_cancel_leaves_one_notice_for_the_session() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, session_id) = members_upcoming_session(&db).await;
        let start = read(&db, session_id)
            .await
            .expect("the session exists")
            .date;

        cancel(&db, session_id, relationship.coach_id).await;

        let [notice] = relationship_cancellations(&db, relationship.id)
            .await
            .try_into()
            .expect("one notice");
        assert_eq!(
            (
                notice.coaching_relationship_id,
                notice.cancelled_by_user_id,
                notice.coaching_session_id,
                notice.coaching_session_series_id,
                notice.session_start,
                notice.seen_at,
            ),
            (
                relationship.id,
                relationship.coach_id,
                Some(session_id),
                None,
                start,
                None
            )
        );
    })
    .await;
}

/// Whether a cancel is owed is decided once: a session ahead by a minute leaves a notice and
/// both emails, one a minute past leaves neither.
#[tokio::test]
async fn the_notice_and_the_emails_agree_on_whether_a_session_was_still_ahead() {
    within_time_limit(async {
        let db = database().await;
        let mut owed = Vec::new();
        for after in [TimeDelta::minutes(1), TimeDelta::minutes(-1)] {
            let (relationship, session_id) = seed_members_session_starting_in(&db, after).await;
            cancel(&db, session_id, relationship.coach_id).await;
            owed.push((
                relationship_cancellations(&db, relationship.id).await.len(),
                take_outbox_addressees(&db).await.len(),
            ));
        }

        assert_eq!(owed, vec![(1, 2), (0, 0)]);
    })
    .await;
}

/// A delete the database refuses leaves no notice.
#[tokio::test]
async fn a_refused_delete_leaves_no_notice() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, session_id) = members_upcoming_session(&db).await;
        seed_action(&db, session_id, relationship.coach_id, "Follow up").await;

        assert_refused(&db, session_id).await;

        assert!(relationship_cancellations(&db, relationship.id)
            .await
            .is_empty());
    })
    .await;
}

/// A second cancel of a session already gone leaves no second notice.
#[tokio::test]
async fn a_second_cancel_of_a_session_leaves_one_notice() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, session_id) = members_upcoming_session(&db).await;
        cancel(&db, session_id, relationship.coach_id).await;

        delete(
            &db,
            &composing(),
            &MemoryRecorder::default(),
            &relationship,
            session_id,
            relationship.coachee_id,
        )
        .await
        .expect_err("the session is already gone");

        assert_eq!(
            relationship_cancellations(&db, relationship.id).await.len(),
            1
        );
    })
    .await;
}

/// A participant no longer in the organization is left no notice.
#[tokio::test]
async fn a_cancel_leaves_no_notice_for_a_participant_who_left() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, session_id) = members_upcoming_session(&db).await;
        remove_roles(&db, relationship.coachee_id, relationship.organization_id).await;

        cancel(&db, session_id, relationship.coach_id).await;

        assert!(relationship_cancellations(&db, relationship.id)
            .await
            .is_empty());
    })
    .await;
}

/// Only the other participant's membership counts: a canceller who left still leaves the
/// notice for a member.
#[tokio::test]
async fn a_canceller_who_left_still_leaves_the_notice() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, session_id) = members_upcoming_session(&db).await;
        remove_roles(&db, relationship.coach_id, relationship.organization_id).await;

        cancel(&db, session_id, relationship.coach_id).await;

        assert_eq!(
            relationship_cancellations(&db, relationship.id).await.len(),
            1
        );
    })
    .await;
}

/// Deleting the relationship takes its notices with it.
#[tokio::test]
async fn deleting_the_relationship_removes_its_notices() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, session_id) = members_upcoming_session(&db).await;
        cancel(&db, session_id, relationship.coach_id).await;
        assert_eq!(
            relationship_cancellations(&db, relationship.id).await.len(),
            1
        );

        coaching_relationships::Entity::delete_by_id(relationship.id)
            .exec(&db)
            .await
            .expect("the relationship deletes");

        assert!(relationship_cancellations(&db, relationship.id)
            .await
            .is_empty());
    })
    .await;
}

/// Either colleague may cancel, and each cancel leaves its notice for the other.
#[tokio::test]
async fn either_colleagues_cancel_leaves_the_other_a_notice() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, first) = members_upcoming_session(&db).await;
        make_colleagues(&db, relationship.id).await;
        let second = seed_session_starting_in(&db, relationship.id, TimeDelta::weeks(2)).await;

        cancel(&db, first, relationship.coachee_id).await;
        cancel(&db, second, relationship.coach_id).await;

        let by: Vec<_> = relationship_cancellations(&db, relationship.id)
            .await
            .into_iter()
            .map(|notice| (notice.coaching_session_id, notice.cancelled_by_user_id))
            .collect();
        assert_eq!(
            by,
            vec![
                (Some(first), relationship.coachee_id),
                (Some(second), relationship.coach_id)
            ]
        );
    })
    .await;
}
