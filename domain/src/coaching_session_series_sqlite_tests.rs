//! What a "this and following" reschedule writes to a moved session, which leftover
//! sessions it treats as holding content, and who series writes record as each session's
//! scheduler, against a real SQL engine.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{NaiveDate, TimeDelta, Utc};
use entity::{agreements, coaching_session_series as series_entity, coaching_sessions};
use entity_api::coaching_session::Landing;
use entity_api::coaching_session_pending_reschedule;
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::{ActiveModelTrait, ActiveValue::Unchanged, DatabaseConnection, EntityTrait, Set};

use super::*;
use crate::error::{EntityErrorKind, InternalErrorKind};
use crate::events::EventPublisher;
use crate::test_utils::audit_event::MemoryRecorder;
use crate::test_utils::config::{composing, pointing_at_tiptap};
use crate::test_utils::email_outbox::emails;
use crate::test_utils::model::weekly;
use crate::test_utils::sqlite::fixture::{
    cancel_session, make_colleagues, member_relationship, move_series_into_the_past,
    move_session_into_the_past, record_move, remove_roles, set_session_start, set_timezone,
};
use crate::test_utils::sqlite::read_back::{
    only_relationship_cancellation, relationship_cancellations, relationship_sessions,
};
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, relationship_of, seed_action, seed_agreement,
    seed_coaching_session, seed_organization, seed_topic, seed_user, within_time_limit,
};

fn monday() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 11, 9)
        .unwrap()
        .and_hms_opt(15, 0, 0)
        .unwrap()
}

/// A series and the user who coaches it, seeded beside one standalone session.
struct Seeded {
    relationship_id: Id,
    user_id: Id,
    series_id: Id,
}

async fn seed_series(db: &DatabaseConnection) -> Seeded {
    let (session_id, user_id) = seed_coaching_session(db).await;
    let relationship_id = coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .expect("the session exists")
        .coaching_relationship_id;
    let now = Utc::now();
    let series_id = series_entity::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_relationship_id: Set(relationship_id),
        rule: Set(serde_json::json!({})),
        ical_sequence: Set(0),
        created_by_user_id: Set(user_id),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the series is seeded")
    .id;
    Seeded {
        relationship_id,
        user_id,
        series_id,
    }
}

async fn seed_series_session(
    db: &DatabaseConnection,
    seeded: &Seeded,
    date: NaiveDateTime,
) -> coaching_sessions::Model {
    seed_series_session_with_id(db, seeded, Id::new_v4(), date).await
}

async fn seed_series_session_with_id(
    db: &DatabaseConnection,
    seeded: &Seeded,
    id: Id,
    date: NaiveDateTime,
) -> coaching_sessions::Model {
    let now = Utc::now();
    coaching_sessions::ActiveModel {
        id: Set(id),
        coaching_relationship_id: Set(seeded.relationship_id),
        coaching_session_series_id: Set(Some(seeded.series_id)),
        ical_sequence: Set(2),
        ical_recurrence_id: Set(Some(date)),
        collab_document_name: Set(None),
        date: Set(date),
        duration_minutes: Set(60),
        title: Set(Some("Weekly".to_string())),
        meeting_url: Set(Some("https://meet.example/abc".to_string())),
        provider: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
        hydrated_at: Set(Some(now.into())),
        scheduled_by_user_id: Set(seeded.user_id),
        meeting_url_created_by_user_id: Set(None),
    }
    .insert(db)
    .await
    .expect("the series session is seeded")
}

/// The session as it is once first opened: it has a shared notes document.
async fn opened(
    db: &DatabaseConnection,
    session: coaching_sessions::Model,
) -> coaching_sessions::Model {
    coaching_sessions::ActiveModel {
        id: Unchanged(session.id),
        collab_document_name: Set(Some(format!("doc-{}", session.id))),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("the session is opened")
}

async fn reread(db: &DatabaseConnection, id: Id) -> coaching_sessions::Model {
    coaching_sessions::Entity::find_by_id(id)
        .one(db)
        .await
        .expect("the session reads")
        .expect("the session still exists")
}

#[tokio::test]
async fn move_to_slot_moves_only_the_target_and_keeps_what_hangs_off_it() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed_series(&db).await;
        let target = opened(&db, seed_series_session(&db, &seeded, monday()).await).await;
        let bystander = seed_series_session(&db, &seeded, monday() + TimeDelta::weeks(1)).await;
        let agreement_id = seed_agreement(&db, target.id, seeded.user_id, "Agreed").await;
        let new_series = series_entity::ActiveModel {
            id: Set(Id::new_v4()),
            coaching_relationship_id: Set(seeded.relationship_id),
            rule: Set(serde_json::json!({})),
            ical_sequence: Set(0),
            created_by_user_id: Set(seeded.user_id),
            created_at: Set(Utc::now().into()),
            updated_at: Set(Utc::now().into()),
        }
        .insert(&db)
        .await
        .expect("the new series is seeded")
        .id;
        let slot = monday() + TimeDelta::days(1) + TimeDelta::hours(2);

        entity_api::coaching_session::move_to_slot(
            &db,
            target.id,
            Landing {
                series_id: new_series,
                slot,
                date: slot,
                duration: Duration::from_minutes_unchecked(45),
            },
            Some(seeded.user_id),
        )
        .await
        .expect("the move succeeds");

        let moved = reread(&db, target.id).await;
        assert_eq!(moved.date, slot);
        assert_eq!(moved.ical_recurrence_id, Some(slot));
        assert_eq!(moved.coaching_session_series_id, Some(new_series));
        assert_eq!(moved.duration_minutes, 45);
        assert_eq!(moved.ical_sequence, target.ical_sequence + 1);
        assert_eq!(moved.title, target.title);
        assert_eq!(moved.meeting_url, target.meeting_url);
        assert_eq!(moved.collab_document_name, target.collab_document_name);
        assert_eq!(
            agreements::Entity::find_by_id(agreement_id)
                .one(&db)
                .await
                .expect("the agreement reads")
                .map(|agreement| agreement.coaching_session_id),
            Some(target.id),
        );

        let untouched = reread(&db, bystander.id).await;
        assert_eq!(untouched, bystander);
    })
    .await;
}

#[tokio::test]
async fn move_to_slot_keeps_a_date_of_its_own_while_taking_the_slot() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed_series(&db).await;
        let target = seed_series_session(&db, &seeded, monday()).await;
        let slot = monday() + TimeDelta::weeks(1);
        let own_date = slot + TimeDelta::days(1) + TimeDelta::hours(1);

        entity_api::coaching_session::move_to_slot(
            &db,
            target.id,
            Landing {
                series_id: seeded.series_id,
                slot,
                date: own_date,
                duration: Duration::from_minutes_unchecked(90),
            },
            Some(seeded.user_id),
        )
        .await
        .expect("the move succeeds");

        let moved = reread(&db, target.id).await;
        assert_eq!(moved.date, own_date);
        assert_eq!(moved.ical_recurrence_id, Some(slot));
        assert_eq!(moved.duration_minutes, 90);
        assert_eq!(moved.ical_sequence, target.ical_sequence + 1);
    })
    .await;
}

/// Greptile on #471: the session that takes over an overridden occurrence is published
/// above the old override, so the row is raised to match, and its next edit outranks both.
#[tokio::test]
async fn the_occupant_of_a_reused_occurrence_is_raised_above_the_old_override() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed_series(&db).await;
        let occupant = seed_series_session(&db, &seeded, monday()).await;
        let neighbour = seed_series_session(&db, &seeded, monday() + TimeDelta::weeks(1)).await;
        let old_override = 8;

        entity_api::coaching_session::raise_ical_sequence_at(
            &db,
            seeded.series_id,
            monday(),
            old_override + 1,
        )
        .await
        .expect("the raise succeeds");
        let next_edit = entity_api::coaching_session::increment_ical_sequence(&db, occupant.id)
            .await
            .expect("the edit bumps");

        assert_eq!(reread(&db, neighbour.id).await, neighbour);
        assert!(next_edit.ical_sequence > old_override + 1);

        // Never lowered: a floor below the row's own leaves it alone.
        entity_api::coaching_session::raise_ical_sequence_at(&db, seeded.series_id, monday(), 0)
            .await
            .expect("the raise succeeds");
        assert_eq!(
            reread(&db, occupant.id).await.ical_sequence,
            next_edit.ical_sequence
        );
    })
    .await;
}

#[tokio::test]
async fn find_ids_with_content_flags_each_kind_of_content_and_nothing_else() {
    // `with_empty_notes` has a document its caller confirmed is empty, so it isn't flagged.
    within_time_limit(async {
        let db = database().await;
        let seeded = seed_series(&db).await;
        let week = |n| monday() + TimeDelta::weeks(n);
        let with_action = seed_series_session(&db, &seeded, week(1)).await.id;
        let with_agreement = seed_series_session(&db, &seeded, week(2)).await.id;
        let with_topic = seed_series_session(&db, &seeded, week(3)).await.id;
        let with_deleted_topic = seed_series_session(&db, &seeded, week(4)).await.id;
        let empty = seed_series_session(&db, &seeded, week(5)).await.id;
        let not_asked_about = seed_series_session(&db, &seeded, week(6)).await.id;
        let with_shared_notes = opened(&db, seed_series_session(&db, &seeded, week(7)).await)
            .await
            .id;
        let with_empty_notes = opened(&db, seed_series_session(&db, &seeded, week(8)).await)
            .await
            .id;

        seed_action(&db, with_action, seeded.user_id, "Follow up").await;
        seed_agreement(&db, with_agreement, seeded.user_id, "Agreed").await;
        seed_topic(&db, with_topic, seeded.user_id, "Agenda", 0, false).await;
        seed_topic(&db, with_deleted_topic, seeded.user_id, "Agenda", 0, true).await;
        seed_action(&db, not_asked_about, seeded.user_id, "Follow up").await;

        let flagged = entity_api::coaching_session::find_ids_with_content(
            &db,
            &[
                with_action,
                with_agreement,
                with_topic,
                with_deleted_topic,
                empty,
                with_shared_notes,
                with_empty_notes,
            ],
            &[with_empty_notes].into_iter().collect(),
        )
        .await
        .expect("the query runs");

        assert_eq!(
            flagged,
            [with_action, with_agreement, with_topic, with_shared_notes]
                .into_iter()
                .collect()
        );
    })
    .await;
}

#[tokio::test]
async fn find_ids_with_content_of_no_sessions_is_empty() {
    within_time_limit(async {
        let db = database().await;
        let flagged =
            entity_api::coaching_session::find_ids_with_content(&db, &[], &HashSet::new())
                .await
                .expect("the query runs");
        assert!(flagged.is_empty());
    })
    .await;
}

#[tokio::test]
async fn find_by_series_id_breaks_date_ties_by_id() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed_series(&db).await;
        let later = seed_series_session(&db, &seeded, monday() + TimeDelta::weeks(1)).await;
        // The larger id goes in first, so only the id tie-break can put it second.
        let (first, second) = (Id::from_u128(1), Id::from_u128(2));
        seed_series_session_with_id(&db, &seeded, second, monday()).await;
        seed_series_session_with_id(&db, &seeded, first, monday()).await;

        let ordered: Vec<Id> =
            entity_api::coaching_session::find_by_series_id(&db, seeded.series_id)
                .await
                .expect("the read succeeds")
                .into_iter()
                .map(|session| session.id)
                .collect();

        assert_eq!(ordered, vec![first, second, later.id]);
    })
    .await;
}

async fn pending(db: &DatabaseConnection, id: Id) -> bool {
    coaching_session_pending_reschedule::find(db, id)
        .await
        .expect("the pending row reads")
        .is_some()
}

#[tokio::test]
async fn move_to_slot_records_who_moved_the_session() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed_series(&db).await;
        let target = seed_series_session(&db, &seeded, monday()).await;
        let bystander = seed_series_session(&db, &seeded, monday() + TimeDelta::weeks(1)).await;
        let mover = seed_user(&db).await;
        let slot = monday() + TimeDelta::hours(1);

        entity_api::coaching_session::move_to_slot(
            &db,
            target.id,
            Landing {
                series_id: seeded.series_id,
                slot,
                date: slot,
                duration: Duration::from_minutes_unchecked(60),
            },
            Some(mover),
        )
        .await
        .expect("the move succeeds");

        assert_eq!(reread(&db, target.id).await.scheduled_by_user_id, mover);
        assert_eq!(reread(&db, bystander.id).await, bystander);
    })
    .await;
}

#[tokio::test]
async fn move_to_slot_without_a_scheduler_keeps_the_one_recorded() {
    within_time_limit(async {
        let db = database().await;
        let seeded = seed_series(&db).await;
        let scheduler = seed_user(&db).await;
        let target = coaching_sessions::ActiveModel {
            id: Unchanged(seed_series_session(&db, &seeded, monday()).await.id),
            scheduled_by_user_id: Set(scheduler),
            ..Default::default()
        }
        .update(&db)
        .await
        .expect("the scheduler is seeded");
        let slot = monday() + TimeDelta::hours(1);

        entity_api::coaching_session::move_to_slot(
            &db,
            target.id,
            Landing {
                series_id: seeded.series_id,
                slot,
                date: slot,
                duration: Duration::from_minutes_unchecked(60),
            },
            None,
        )
        .await
        .expect("the move succeeds");

        let moved = reread(&db, target.id).await;
        assert_eq!(moved.date, slot);
        assert_eq!(moved.ical_recurrence_id, Some(slot));
        assert_eq!(moved.scheduled_by_user_id, scheduler);
    })
    .await;
}

/// A relationship whose coach and coachee both hold a role, in a database with the
/// migrations' defaults; returns it and its coach.
async fn scheduling_relationship(db: &DatabaseConnection) -> (Id, Id) {
    mirror_migration_defaults(db).await;
    let (coach_id, coachee_id) = (seed_user(db).await, seed_user(db).await);
    let organization_id = seed_organization(db).await;
    (
        member_relationship(db, organization_id, coach_id, coachee_id).await,
        coach_id,
    )
}

fn days_ahead(days: i64) -> NaiveDateTime {
    (Utc::now() + TimeDelta::days(days))
        .naive_utc()
        .date()
        .and_hms_opt(15, 0, 0)
        .expect("a valid time")
}

async fn schedulers(db: &DatabaseConnection, series_id: Id) -> Vec<Id> {
    entity_api::coaching_session::find_by_series_id(db, series_id)
        .await
        .expect("the sessions read")
        .into_iter()
        .map(|session| session.scheduled_by_user_id)
        .collect()
}

#[tokio::test]
async fn a_created_series_records_the_acting_user_on_every_session() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, coach_id) = scheduling_relationship(&db).await;

        let (series, _) = create_with_sessions(
            &db,
            &Config::default(),
            relationship_id,
            coach_id,
            Timing {
                start_at: days_ahead(7),
                recurrence: weekly(3),
                requested_duration: None,
            },
            None,
        )
        .await
        .expect("the series is created");

        assert_eq!(schedulers(&db, series.id).await, vec![coach_id; 3]);
    })
    .await;
}

async fn notices(db: &DatabaseConnection, session_id: Id) -> BTreeMap<Id, DateTimeWithTimeZone> {
    entity_api::coaching_session_notice::find_by_coaching_session(db, session_id)
        .await
        .expect("the notices read")
        .into_iter()
        .map(|row| (row.user_id, row.notice_given_at))
        .collect()
}

/// Each session's notice rows, in `sessions` order.
async fn all_notices(
    db: &DatabaseConnection,
    sessions: &[coaching_sessions::Model],
) -> Vec<BTreeMap<Id, DateTimeWithTimeZone>> {
    stream::iter(sessions)
        .then(|session| notices(db, session.id))
        .collect()
        .await
}

/// Every created session holds a notice row for the coach and the coachee, at its own
/// `created_at`.
#[tokio::test]
async fn a_created_series_stamps_both_participants_notice_at_each_sessions_creation() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, coach_id) = scheduling_relationship(&db).await;

        let (_, sessions) = create_with_sessions(
            &db,
            &Config::default(),
            relationship_id,
            coach_id,
            Timing {
                start_at: days_ahead(7),
                recurrence: weekly(3),
                requested_duration: None,
            },
            None,
        )
        .await
        .expect("the series is created");

        let coachee_id = relationship_of(&db, sessions[0].id).await.coachee_id;
        assert_eq!(sessions.len(), 3);
        let stamped = all_notices(&db, &sessions).await;
        for (session, notices) in sessions.iter().zip(stamped) {
            let at = reread(&db, session.id).await.created_at;
            assert_eq!(notices, BTreeMap::from([(coach_id, at), (coachee_id, at)]));
        }
    })
    .await;
}

/// A proof for one relationship cannot delete another's series.
#[tokio::test]
async fn a_permit_for_another_relationship_cannot_delete_the_series() {
    within_time_limit(async {
        let db = database().await;
        let theirs = seed_series(&db).await;
        let target = seed_series(&db).await;
        let permit = crate::test_utils::proof::coach_permit(
            coaching_relationship::find_by_id(&db, theirs.relationship_id)
                .await
                .expect("their relationship reads"),
        );
        let series = find_by_id(&db, target.series_id)
            .await
            .expect("the series reads");

        let err = with_permit::delete_with_future_sessions(
            &db,
            &Config::default(),
            &EventPublisher::new(),
            &MemoryRecorder::default(),
            &permit,
            &series,
        )
        .await
        .expect_err("another relationship's series is refused");

        assert!(matches!(
            err.error_kind,
            DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Forbidden))
        ));
        assert_eq!(
            find_by_id(&db, target.series_id)
                .await
                .expect("the series survives"),
            series
        );
    })
    .await;
}

/// Colleagues in Tokyo (coach seat) and New York (coachee seat), both holding a role;
/// returns the relationship and the two colleagues, coach seat first.
async fn colleagues_tokyo_and_new_york(db: &DatabaseConnection) -> (Id, Id, Id) {
    let (relationship_id, tokyo) = scheduling_relationship(db).await;
    make_colleagues(db, relationship_id).await;
    let new_york = coaching_relationship::find_by_id(db, relationship_id)
        .await
        .expect("the relationship reads")
        .coachee_id;
    set_timezone(db, tokyo, "Asia/Tokyo").await;
    set_timezone(db, new_york, "America/New_York").await;
    (relationship_id, tokyo, new_york)
}

/// 2027-03-01 15:00 UTC, a Monday two weeks before New York's clocks go forward.
fn before_new_york_springs_forward() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2027, 3, 1)
        .unwrap()
        .and_hms_opt(15, 0, 0)
        .unwrap()
}

/// Each session's start, in date order.
async fn starts(db: &DatabaseConnection, series_id: Id) -> Vec<NaiveDateTime> {
    entity_api::coaching_session::find_by_series_id(db, series_id)
        .await
        .expect("the sessions read")
        .into_iter()
        .map(|session| session.date)
        .collect()
}

fn stored_rule(series: &Model) -> SeriesRule {
    serde_json::from_value(series.rule.clone()).expect("the rule reads")
}

/// SER-25: a colleague series is written in the zone of the colleague who created it, and its
/// sessions keep that colleague's wall-clock time across their DST change.
#[tokio::test]
async fn a_colleague_series_follows_the_zone_of_the_colleague_who_created_it() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, _tokyo, new_york) = colleagues_tokyo_and_new_york(&db).await;

        let (series, _) = create_with_sessions(
            &db,
            &Config::default(),
            relationship_id,
            new_york,
            Timing {
                start_at: before_new_york_springs_forward(),
                recurrence: weekly(4),
                requested_duration: None,
            },
            None,
        )
        .await
        .expect("the series is created");

        assert_eq!(stored_rule(&series).timezone, "America/New_York");
        // 10:00 in New York throughout: 15:00 UTC in EST, 14:00 UTC once EDT starts on Mar 14.
        let at = |day, hour| {
            NaiveDate::from_ymd_opt(2027, 3, day)
                .unwrap()
                .and_hms_opt(hour, 0, 0)
                .unwrap()
        };
        assert_eq!(
            starts(&db, series.id).await,
            vec![at(1, 15), at(8, 15), at(15, 14), at(22, 14)]
        );
    })
    .await;
}

/// SER-26: rescheduling a colleague series re-publishes it in the zone of the colleague who
/// rescheduled it, not the one who created it.
#[tokio::test]
async fn a_rescheduled_colleague_series_follows_the_zone_of_the_colleague_who_moved_it() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, tokyo, new_york) = colleagues_tokyo_and_new_york(&db).await;
        let (series, sessions) = create_with_sessions(
            &db,
            &Config::default(),
            relationship_id,
            tokyo,
            Timing {
                start_at: days_ahead(7),
                recurrence: weekly(2),
                requested_duration: None,
            },
            None,
        )
        .await
        .expect("the series is created");
        assert_eq!(stored_rule(&series).timezone, "Asia/Tokyo");

        let rescheduled = move_following(&db, &composing(), &series, &sessions, 0, new_york)
            .await
            .expect("the series is rescheduled");

        assert_eq!(
            stored_rule(&rescheduled.series).timezone,
            "America/New_York"
        );
    })
    .await;
}

/// A coaching series rescheduled by someone other than the coach keeps the coach's zone.
#[tokio::test]
async fn a_rescheduled_coaching_series_keeps_the_coachs_zone() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, coach_id) = scheduling_relationship(&db).await;
        let coachee_id = coaching_relationship::find_by_id(&db, relationship_id)
            .await
            .expect("the relationship reads")
            .coachee_id;
        set_timezone(&db, coach_id, "Asia/Tokyo").await;
        set_timezone(&db, coachee_id, "America/New_York").await;
        let (series, sessions) = create_with_sessions(
            &db,
            &Config::default(),
            relationship_id,
            coach_id,
            Timing {
                start_at: days_ahead(7),
                recurrence: weekly(2),
                requested_duration: None,
            },
            None,
        )
        .await
        .expect("the series is created");

        let rescheduled = move_following(&db, &composing(), &series, &sessions, 0, coachee_id)
            .await
            .expect("the series is rescheduled");

        assert_eq!(stored_rule(&rescheduled.series).timezone, "Asia/Tokyo");
    })
    .await;
}

/// A weekly three-session series `creator` scheduled from a week out in `relationship_id`,
/// each session with a move pending from an hour earlier, and its sessions.
async fn series_with_pending_moves(
    db: &DatabaseConnection,
    relationship_id: Id,
    creator: Id,
) -> (Model, Vec<coaching_sessions::Model>) {
    let (series, sessions) = create_with_sessions(
        db,
        &Config::default(),
        relationship_id,
        creator,
        Timing {
            start_at: days_ahead(7),
            recurrence: weekly(3),
            requested_duration: None,
        },
        None,
    )
    .await
    .expect("the series is created");
    for session in &sessions {
        record_move(db, session).await;
    }
    (series, sessions)
}

/// Moves `sessions[from]` and every session after it an hour later, as `actor`.
async fn move_following(
    db: &DatabaseConnection,
    config: &Config,
    series: &Model,
    sessions: &[coaching_sessions::Model],
    from: usize,
    actor: Id,
) -> Result<Rescheduled, Error> {
    reschedule_following(
        db,
        config,
        &MemoryRecorder::default(),
        series.id,
        actor,
        FollowingReschedule {
            coaching_session_id: sessions[from].id,
            start_at: sessions[from].date + TimeDelta::hours(1),
            duration: None,
            recurrence: None,
        },
    )
    .await
}

/// Whether each of `sessions` still has a move pending.
async fn all_pending(db: &DatabaseConnection, sessions: &[coaching_sessions::Model]) -> Vec<bool> {
    stream::iter(sessions)
        .then(|session| pending(db, session.id))
        .collect()
        .await
}

/// A "this and following" reschedule writes both participants' emails, restamps both their
/// notices on the moved sessions and settles each move, all in its transaction.
#[tokio::test]
async fn a_following_reschedule_that_tells_both_stamps_and_settles_every_move() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, coach_id) = scheduling_relationship(&db).await;
        let (series, sessions) = series_with_pending_moves(&db, relationship_id, coach_id).await;
        let relationship = relationship_of(&db, sessions[0].id).await;
        let before = all_notices(&db, &sessions).await;

        move_following(&db, &composing(), &series, &sessions, 0, coach_id)
            .await
            .expect("the sessions move");

        assert_eq!(
            emails(&db)
                .await
                .iter()
                .map(|(row, _)| (row.kind.as_str(), row.recipient_user_id))
                .collect::<Vec<_>>(),
            [
                ("series_rescheduled", relationship.coachee_id),
                ("series_rescheduled", relationship.coach_id),
            ]
        );
        assert_eq!(all_pending(&db, &sessions).await, [false; 3]);
        for (before, after) in before.iter().zip(all_notices(&db, &sessions).await) {
            for user_id in [relationship.coach_id, relationship.coachee_id] {
                assert!(after[&user_id] > before[&user_id], "{user_id} is restamped");
            }
        }
    })
    .await;
}

/// A coach who left the organization gets no email, so only the coachee is restamped, and
/// each move settles: the coach owns the schedule, so the coachee was all it owed.
#[tokio::test]
async fn a_following_reschedule_restamps_only_the_participants_it_writes_to() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, coach_id) = scheduling_relationship(&db).await;
        let relationship = coaching_relationship::find_by_id(&db, relationship_id)
            .await
            .expect("the relationship reads");
        let (series, sessions) = series_with_pending_moves(&db, relationship_id, coach_id).await;
        remove_roles(&db, coach_id, relationship.organization_id).await;
        let before = all_notices(&db, &sessions).await;

        move_following(&db, &composing(), &series, &sessions, 0, coach_id)
            .await
            .expect("the sessions move");

        assert_eq!(all_pending(&db, &sessions).await, [false; 3]);
        let coachee_id = relationship.coachee_id;
        for (before, after) in before.iter().zip(all_notices(&db, &sessions).await) {
            assert!(
                after[&coachee_id] > before[&coachee_id],
                "the coachee is restamped"
            );
            assert_eq!(
                after[&coach_id], before[&coach_id],
                "the coach who left is not"
            );
        }
    })
    .await;
}

/// A reschedule that composes no email leaves its moves pending for the sweep's own email,
/// and stamps nobody.
#[tokio::test]
async fn a_following_reschedule_that_composes_no_email_leaves_its_moves_pending() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, coach_id) = scheduling_relationship(&db).await;
        let (series, sessions) = series_with_pending_moves(&db, relationship_id, coach_id).await;
        let before = all_notices(&db, &sessions).await;

        move_following(&db, &Config::default(), &series, &sessions, 0, coach_id)
            .await
            .expect("the sessions move");

        assert!(emails(&db).await.is_empty());
        assert_eq!(all_pending(&db, &sessions).await, [true; 3]);
        assert_eq!(all_notices(&db, &sessions).await, before);
    })
    .await;
}

/// The emails are written in the reschedule's transaction, so a failed write refuses the
/// whole request and changes nothing.
#[tokio::test]
async fn a_following_reschedule_whose_emails_fail_to_write_changes_nothing() {
    within_time_limit(async {
        let db = database().await;
        let (relationship_id, coach_id) = scheduling_relationship(&db).await;
        let (series, sessions) = series_with_pending_moves(&db, relationship_id, coach_id).await;
        let before = all_notices(&db, &sessions).await;
        db.execute_unprepared("DROP TABLE email_outbox")
            .await
            .expect("the outbox is dropped");

        move_following(&db, &composing(), &series, &sessions, 0, coach_id)
            .await
            .expect_err("the write fails");

        assert_eq!(
            find_by_id(&db, series.id).await.expect("the series reads"),
            series
        );
        assert_eq!(
            entity_api::coaching_session::find_by_series_id(&db, series.id)
                .await
                .expect("the sessions read"),
            sessions
        );
        assert_eq!(all_pending(&db, &sessions).await, [true; 3]);
        assert_eq!(all_notices(&db, &sessions).await, before);
    })
    .await;
}

/// A move from the first upcoming session reads as the whole series rescheduled; one that
/// leaves earlier upcoming sessions behind reads as part of it.
#[tokio::test]
async fn a_following_reschedule_names_the_whole_series_only_when_nothing_upcoming_stays() {
    within_time_limit(async {
        for (from, subject) in [
            (0, "rescheduled your series"),
            (1, "changed part of your series"),
        ] {
            let db = database().await;
            let (relationship_id, coach_id) = scheduling_relationship(&db).await;
            let (series, sessions) =
                series_with_pending_moves(&db, relationship_id, coach_id).await;

            move_following(&db, &composing(), &series, &sessions, from, coach_id)
                .await
                .expect("the sessions move");

            let (_, to_coachee) = emails(&db).await.into_iter().next().expect("an email");
            assert!(
                to_coachee.subject.ends_with(subject),
                "from {from}: {}",
                to_coachee.subject
            );
        }
    })
    .await;
}

/// A weekly series of `count` sessions from a week out, scheduled in a fresh relationship by its
/// coach; the coach, the series and its sessions.
async fn upcoming_series(
    db: &DatabaseConnection,
    count: u32,
) -> (Id, Model, Vec<coaching_sessions::Model>) {
    let (relationship_id, coach_id) = scheduling_relationship(db).await;
    let (series, sessions) = create_with_sessions(
        db,
        &Config::default(),
        relationship_id,
        coach_id,
        Timing {
            start_at: days_ahead(7),
            recurrence: weekly(count),
            requested_duration: None,
        },
        None,
    )
    .await
    .expect("the series is created");
    (coach_id, series, sessions)
}

/// Cancels `series` as `actor_id`, recording into `recorder`, composing its emails.
async fn cancel_series(
    db: &DatabaseConnection,
    recorder: &MemoryRecorder,
    series: &Model,
    actor_id: Id,
) {
    let relationship = coaching_relationship::find_by_id(db, series.coaching_relationship_id)
        .await
        .expect("the relationship reads");
    delete_with_future_sessions(db, &composing(), recorder, &relationship, series, actor_id)
        .await
        .expect("the series is cancelled");
}

/// The cancellation reason recorded for each of `sessions`, `None` where there is none.
async fn reasons(
    db: &DatabaseConnection,
    sessions: &[coaching_sessions::Model],
) -> Vec<Option<Reason>> {
    stream::iter(sessions)
        .then(|session| async move {
            entity::cancelled_coaching_sessions::Entity::find_by_id(session.id)
                .one(db)
                .await
                .expect("the record reads")
                .map(|record| record.reason)
        })
        .collect()
        .await
}

/// A series cancel records the series and each upcoming session it removes, and the audit log
/// names who cancelled it.
#[tokio::test]
async fn a_cancelled_series_records_itself_and_the_sessions_it_removed() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, sessions) = upcoming_series(&db, 2).await;
        let recorder = MemoryRecorder::default();

        cancel_series(&db, &recorder, &series, coach_id).await;

        assert_eq!(
            reasons(&db, &sessions).await,
            vec![Some(Reason::SeriesCancelled); 2]
        );
        let recorded = entity::cancelled_coaching_session_series::Entity::find_by_id(series.id)
            .one(&db)
            .await
            .expect("the record reads");
        assert!(recorded.is_some(), "the series is recorded");
        let [event] = recorder.events().try_into().expect("one event");
        assert_eq!(
            (event.action, event.subject_id),
            (crate::audit_events::Action::SeriesCancelled, series.id)
        );
    })
    .await;
}

/// Sessions a series cancel leaves behind, already past, stay as rows and get no record.
#[tokio::test]
async fn a_series_cancel_records_none_of_the_past_sessions_it_keeps() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, sessions) = upcoming_series(&db, 2).await;
        move_series_into_the_past(&db, series.id).await;

        cancel_series(&db, &MemoryRecorder::default(), &series, coach_id).await;

        assert_eq!(reasons(&db, &sessions).await, vec![None, None]);
    })
    .await;
}

/// A "this and following" reschedule that leaves a session no slot records it as rescheduled
/// away, and the audit log names who did it.
#[tokio::test]
async fn a_session_a_reschedule_drops_is_recorded_as_rescheduled_away() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, sessions) = upcoming_series(&db, 2).await;
        let recorder = MemoryRecorder::default();

        reschedule_following(
            &db,
            &Config::default(),
            &recorder,
            series.id,
            coach_id,
            FollowingReschedule {
                coaching_session_id: sessions[0].id,
                start_at: sessions[0].date + TimeDelta::hours(1),
                duration: None,
                recurrence: Some(weekly(1)),
            },
        )
        .await
        .expect("the series is rescheduled");

        assert_eq!(
            reasons(&db, &sessions).await,
            vec![None, Some(Reason::RescheduledAway)]
        );
        let [event] = recorder.events().try_into().expect("one event");
        assert_eq!(
            (
                event.action,
                event.subject_id,
                event.details["reason"].clone()
            ),
            (
                crate::audit_events::Action::SessionCancelled,
                sessions[1].id,
                serde_json::json!("rescheduled_away")
            )
        );
    })
    .await;
}

/// A two-session series whose second session was opened, so it has a notes document, and a
/// collab server at `collab` answering whether that document is empty with `emptiness`.
async fn series_with_opened_leftover(
    db: &DatabaseConnection,
    collab: &mut mockito::ServerGuard,
    emptiness: (usize, &str),
) -> (Id, Model, Vec<coaching_sessions::Model>) {
    let (coach_id, series, mut sessions) = upcoming_series(db, 2).await;
    sessions[1] = opened(db, sessions[1].clone()).await;
    let document = sessions[1].collab_document_name.clone().expect("opened");
    collab
        .mock("GET", format!("/api/documents/{document}").as_str())
        .match_query(mockito::Matcher::Any)
        .with_status(emptiness.0)
        .with_body(emptiness.1)
        .create_async()
        .await;
    (coach_id, series, sessions)
}

/// Keeps `sessions[0]` and drops the rest by rescheduling to one weekly session, as `coach_id`.
async fn keep_only_the_first(
    db: &DatabaseConnection,
    config: &Config,
    coach_id: Id,
    series: &Model,
    sessions: &[coaching_sessions::Model],
) -> Result<Rescheduled, Error> {
    reschedule_following(
        db,
        config,
        &MemoryRecorder::default(),
        series.id,
        coach_id,
        FollowingReschedule {
            coaching_session_id: sessions[0].id,
            start_at: sessions[0].date + TimeDelta::hours(1),
            duration: None,
            recurrence: Some(weekly(1)),
        },
    )
    .await
}

/// A session that was only opened has an empty notes document, which doesn't stop a
/// reschedule from dropping it; the document goes with it, only if it is still empty.
#[tokio::test]
async fn a_reschedule_drops_a_session_whose_notes_are_empty_and_deletes_them() {
    within_time_limit(async {
        let db = database().await;
        let mut collab = mockito::Server::new_async().await;
        let (coach_id, series, sessions) =
            series_with_opened_leftover(&db, &mut collab, (200, r#"{"empty":true}"#)).await;
        let document = sessions[1].collab_document_name.clone().expect("opened");
        let deleted = collab
            .mock("DELETE", format!("/api/documents/{document}").as_str())
            .match_query(mockito::Matcher::UrlEncoded(
                "if_empty".into(),
                "true".into(),
            ))
            .with_status(204)
            .create_async()
            .await;

        keep_only_the_first(
            &db,
            &pointing_at_tiptap(&collab.url()),
            coach_id,
            &series,
            &sessions,
        )
        .await
        .expect("the reschedule drops the session");

        assert_eq!(
            reasons(&db, &sessions).await,
            vec![None, Some(Reason::RescheduledAway)]
        );
        deleted.assert_async().await;
    })
    .await;
}

/// Notes with something in them, or notes the collab server can't vouch for, still refuse
/// the reschedule, and the document is left alone.
#[tokio::test]
async fn a_reschedule_keeps_a_session_whose_notes_are_not_confirmed_empty() {
    within_time_limit(async {
        for emptiness in [(200, r#"{"empty":false}"#), (500, ""), (404, "")] {
            let db = database().await;
            let mut collab = mockito::Server::new_async().await;
            let (coach_id, series, sessions) =
                series_with_opened_leftover(&db, &mut collab, emptiness).await;
            let deleted = collab
                .mock("DELETE", mockito::Matcher::Any)
                .expect(0)
                .create_async()
                .await;

            let err = keep_only_the_first(
                &db,
                &pointing_at_tiptap(&collab.url()),
                coach_id,
                &series,
                &sessions,
            )
            .await
            .expect_err("the reschedule is refused");

            let DomainErrorKind::Internal(InternalErrorKind::Entity(EntityErrorKind::Conflict {
                details: Some(details),
                ..
            })) = err.error_kind
            else {
                panic!("expected a conflict for {emptiness:?}, got {err:?}");
            };
            assert_eq!(details["reason"], "sessions_have_content");
            assert_eq!(
                details["coaching_session_ids"],
                serde_json::json!([sessions[1].id])
            );
            assert_eq!(reasons(&db, &sessions).await, vec![None, None]);
            deleted.assert_async().await;
        }
    })
    .await;
}

/// A dropped session with an action refuses the reschedule whatever its notes hold, so the
/// collab server isn't asked about them.
#[tokio::test]
async fn a_reschedule_refused_for_other_content_asks_nothing_about_notes() {
    within_time_limit(async {
        let db = database().await;
        let mut collab = mockito::Server::new_async().await;
        let (coach_id, series, mut sessions) = upcoming_series(&db, 2).await;
        sessions[1] = opened(&db, sessions[1].clone()).await;
        seed_action(&db, sessions[1].id, coach_id, "Follow up").await;
        let asked = collab
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;

        let err = keep_only_the_first(
            &db,
            &pointing_at_tiptap(&collab.url()),
            coach_id,
            &series,
            &sessions,
        )
        .await
        .expect_err("the reschedule is refused");

        assert!(
            matches!(
                err.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::Conflict { .. }
                ))
            ),
            "{err:?}"
        );
        asked.assert_async().await;
    })
    .await;
}

/// A second cancel of a series the first already removed records no audit event of its own.
#[tokio::test]
async fn a_repeated_series_cancel_is_audited_once() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, _) = upcoming_series(&db, 1).await;
        let recorder = MemoryRecorder::default();

        for _ in 0..2 {
            cancel_series(&db, &recorder, &series, coach_id).await;
        }

        assert_eq!(recorder.events().len(), 1);
    })
    .await;
}

/// A series cancel leaves one notice for the series, starting at the earliest upcoming
/// session it removed; a past session is kept and not counted.
#[tokio::test]
async fn a_series_cancel_leaves_one_notice_at_its_earliest_upcoming_session() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, sessions) = upcoming_series(&db, 3).await;
        move_session_into_the_past(&db, &sessions[0]).await;

        cancel_series(&db, &MemoryRecorder::default(), &series, coach_id).await;

        let notice = only_relationship_cancellation(&db, series.coaching_relationship_id).await;
        assert_eq!(
            (
                notice.cancelled_by_user_id,
                notice.coaching_session_id,
                notice.coaching_session_series_id,
                notice.session_start,
            ),
            (coach_id, None, Some(series.id), sessions[1].date)
        );
        assert_eq!(
            relationship_sessions(&db, series.coaching_relationship_id).await,
            BTreeSet::from([sessions[0].id])
        );
    })
    .await;
}

/// A series with nothing upcoming leaves no notice.
#[tokio::test]
async fn a_series_with_nothing_upcoming_leaves_no_notice() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, _) = upcoming_series(&db, 2).await;
        move_series_into_the_past(&db, series.id).await;

        cancel_series(&db, &MemoryRecorder::default(), &series, coach_id).await;

        assert!(
            relationship_cancellations(&db, series.coaching_relationship_id)
                .await
                .is_empty()
        );
    })
    .await;
}

/// A session cancelled before its series keeps its own notice, and the series' notice starts
/// at the next session.
#[tokio::test]
async fn a_session_cancelled_before_its_series_keeps_its_own_notice() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, sessions) = upcoming_series(&db, 3).await;
        let relationship = relationship_of(&db, sessions[0].id).await;
        cancel_session(&db, &Config::default(), sessions[0].id, coach_id).await;

        cancel_series(&db, &MemoryRecorder::default(), &series, coach_id).await;

        let named: Vec<_> = relationship_cancellations(&db, relationship.id)
            .await
            .into_iter()
            .map(|notice| (notice.coaching_session_id, notice.session_start))
            .collect();
        assert_eq!(
            named,
            vec![
                (Some(sessions[0].id), sessions[0].date),
                (None, sessions[1].date)
            ]
        );
    })
    .await;
}

/// A session that leaves for another series between the cancel's read and its delete is
/// removed but not named: the notice starts at, and the emails count, only this series' own.
#[tokio::test]
async fn a_series_cancel_names_only_the_sessions_still_in_the_series() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, sessions) = upcoming_series(&db, 3).await;
        let (other, _) = create_with_sessions(
            &db,
            &Config::default(),
            series.coaching_relationship_id,
            coach_id,
            Timing {
                start_at: days_ahead(100),
                recurrence: weekly(1),
                requested_duration: None,
            },
            None,
        )
        .await
        .expect("the other series is created");
        // The last session becomes the earliest, then leaves once the delete begins.
        let leaving = &sessions[2];
        set_session_start(&db, leaving.id, sessions[0].date - TimeDelta::days(1)).await;
        let blob = |id: Id| format!("X'{}'", id.simple());
        db.execute_unprepared(&format!(
            "CREATE TRIGGER refactor_platform.leaves_mid_cancel \
             BEFORE DELETE ON coaching_sessions WHEN OLD.id <> {leaving} \
             BEGIN UPDATE coaching_sessions SET coaching_session_series_id = {other} \
             WHERE id = {leaving}; END",
            leaving = blob(leaving.id),
            other = blob(other.id),
        ))
        .await
        .expect("the trigger is created");

        cancel_series(&db, &MemoryRecorder::default(), &series, coach_id).await;

        let notice = only_relationship_cancellation(&db, series.coaching_relationship_id).await;
        assert_eq!(notice.session_start, sessions[0].date);
        let counts: Vec<bool> = emails(&db)
            .await
            .into_iter()
            .map(|(_, email)| email.text.contains("Cancelled: 2 upcoming sessions"))
            .collect();
        assert_eq!(counts, [true, true]);
    })
    .await;
}

/// A second cancel of a series the first already removed leaves no second notice.
#[tokio::test]
async fn a_repeated_series_cancel_leaves_one_notice() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, _) = upcoming_series(&db, 2).await;

        for _ in 0..2 {
            cancel_series(&db, &MemoryRecorder::default(), &series, coach_id).await;
        }

        assert_eq!(
            relationship_cancellations(&db, series.coaching_relationship_id)
                .await
                .len(),
            1
        );
    })
    .await;
}

/// A reschedule that drops sessions is not a cancel, so it leaves no notice.
#[tokio::test]
async fn a_reschedule_that_drops_sessions_leaves_no_notice() {
    within_time_limit(async {
        let db = database().await;
        let (coach_id, series, sessions) = upcoming_series(&db, 2).await;

        keep_only_the_first(&db, &Config::default(), coach_id, &series, &sessions)
            .await
            .expect("the series is rescheduled");

        assert!(
            relationship_cancellations(&db, series.coaching_relationship_id)
                .await
                .is_empty()
        );
    })
    .await;
}
