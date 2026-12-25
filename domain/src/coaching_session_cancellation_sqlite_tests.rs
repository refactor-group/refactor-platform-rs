//! Which cancellation notices a reader is shown, and who may mark one seen, against a real SQL
//! engine. The notices are left by real cancels.

use chrono::{TimeDelta, Utc};
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, Set};
use service::config::Config;

use super::{find_by_id, find_shown_to_caller, mark_seen, Cancellation, Model};
use crate::coaching_relationships;
use crate::coaching_session_cancellations::{ActiveModel, Column, Entity};
use crate::error::{DomainErrorKind, EntityErrorKind, Error, InternalErrorKind};
use crate::organization::unarchive;
use crate::test_utils::sqlite::fixture::{
    archive_organization, cancel_session, make_colleagues, remove_roles,
    seed_coachees_session_starting_in, seed_members_session_starting_in, seed_session_starting_in,
};
use crate::test_utils::sqlite::read_back::{relationship_cancellations, user};
use crate::test_utils::sqlite::{
    database, refusal, seed_membership, seed_role, seed_user, within_time_limit,
};
use crate::users::Role;
use crate::Id;

/// A week from now.
fn a_week() -> TimeDelta {
    TimeDelta::weeks(1)
}

/// `by` cancels `session_id` in `relationship`; the notice it left.
async fn cancel(
    db: &DatabaseConnection,
    relationship: &coaching_relationships::Model,
    session_id: Id,
    by: Id,
) -> Model {
    cancel_session(db, &Config::default(), session_id, by).await;
    relationship_cancellations(db, relationship.id)
        .await
        .into_iter()
        .find(|notice| notice.coaching_session_id == Some(session_id))
        .expect("the cancel leaves a notice")
}

/// The coach of `relationship` cancels a new session starting `after` from now; the notice.
async fn cancel_in(
    db: &DatabaseConnection,
    relationship: &coaching_relationships::Model,
    after: TimeDelta,
) -> Model {
    let session_id = seed_session_starting_in(db, relationship.id, after).await;
    cancel(db, relationship, session_id, relationship.coach_id).await
}

/// A coach cancels a session a week out with `coachee`, in a new organization; the
/// relationship and the coachee's notice.
async fn cancelled_for(
    db: &DatabaseConnection,
    coachee: Id,
) -> (coaching_relationships::Model, Model) {
    let (relationship, session_id) = seed_coachees_session_starting_in(db, coachee, a_week()).await;
    let notice = cancel(db, &relationship, session_id, relationship.coach_id).await;
    (relationship, notice)
}

/// [`cancelled_for`] a new coachee.
async fn cancelled(db: &DatabaseConnection) -> (coaching_relationships::Model, Model) {
    let coachee = seed_user(db).await;
    cancelled_for(db, coachee).await
}

/// The notices `reader` is shown now, in `organization_id` when given, in order.
async fn shown(
    db: &DatabaseConnection,
    reader: Id,
    organization_id: Option<Id>,
) -> Vec<Cancellation> {
    find_shown_to_caller(db, &user(db, reader).await, organization_id)
        .await
        .expect("the notices read")
}

/// The ids of the notices `reader` is shown now, everywhere, in order.
async fn shown_ids(db: &DatabaseConnection, reader: Id) -> Vec<Id> {
    shown(db, reader, None)
        .await
        .into_iter()
        .map(|notice| notice.id)
        .collect()
}

/// `by` marks `notice` in `relationship` seen.
async fn seen(
    db: &DatabaseConnection,
    by: Id,
    notice: &Model,
    relationship: &coaching_relationships::Model,
) -> Result<(), Error> {
    mark_seen(db, &user(db, by).await, notice, relationship).await
}

/// `notice` as stored now.
async fn stored(db: &DatabaseConnection, notice: &Model) -> Model {
    find_by_id(db, notice.id).await.expect("the notice reads")
}

/// Rewrites the columns `change` sets on notice `id`, its id among them when set.
async fn change(db: &DatabaseConnection, id: Id, change: ActiveModel) {
    Entity::update_many()
        .set(change)
        .filter(Column::Id.eq(id))
        .exec(db)
        .await
        .expect("the notice changes");
}

/// Moves `notice`'s session start an hour into the past; the notice as stored then.
async fn pass(db: &DatabaseConnection, notice: &Model) -> Model {
    change(
        db,
        notice.id,
        ActiveModel {
            session_start: Set((Utc::now() - TimeDelta::hours(1)).naive_utc()),
            ..Default::default()
        },
    )
    .await;
    stored(db, notice).await
}

#[tokio::test]
async fn only_unseen_notices_cancelled_by_someone_else_are_shown() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, first) = seed_members_session_starting_in(&db, a_week()).await;
        make_colleagues(&db, relationship.id).await;
        let second = seed_session_starting_in(&db, relationship.id, a_week() * 2).await;
        let (x, y) = (relationship.coachee_id, relationship.coach_id);

        let by_x = cancel(&db, &relationship, first, x).await;
        let by_y = cancel(&db, &relationship, second, y).await;

        assert_eq!(shown_ids(&db, x).await, vec![by_y.id]);
        assert_eq!(shown_ids(&db, y).await, vec![by_x.id]);
    })
    .await;
}

#[tokio::test]
async fn notices_are_shown_by_cancel_time_then_id() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, first) = cancelled(&db).await;
        let notices = [
            first,
            cancel_in(&db, &relationship, a_week() * 2).await,
            cancel_in(&db, &relationship, a_week() * 3).await,
        ];
        let tied = Utc::now().fixed_offset();
        // The first two tie, stored against their id order; the last is the oldest.
        let [lower, higher] = [Id::from_u128(1), Id::from_u128(2)];
        for (notice, id, cancelled_at) in [
            (&notices[0], higher, tied),
            (&notices[1], lower, tied),
            (&notices[2], notices[2].id, tied - TimeDelta::minutes(1)),
        ] {
            change(
                &db,
                notice.id,
                ActiveModel {
                    id: Set(id),
                    cancelled_at: Set(cancelled_at),
                    ..Default::default()
                },
            )
            .await;
        }

        assert_eq!(
            shown_ids(&db, relationship.coachee_id).await,
            vec![notices[2].id, lower, higher]
        );
    })
    .await;
}

#[tokio::test]
async fn the_organization_filter_narrows_and_each_notice_carries_its_relationships_organization() {
    within_time_limit(async {
        let db = database().await;
        let (first, in_first) = cancelled(&db).await;
        let (second, in_second) = cancelled_for(&db, first.coachee_id).await;
        let carried = |notices: Vec<Cancellation>| -> Vec<(Id, Id)> {
            notices
                .into_iter()
                .map(|notice| (notice.id, notice.organization_id))
                .collect()
        };

        assert_eq!(
            carried(shown(&db, first.coachee_id, Some(second.organization_id)).await),
            vec![(in_second.id, second.organization_id)]
        );
        assert_eq!(
            carried(shown(&db, first.coachee_id, None).await),
            vec![
                (in_first.id, first.organization_id),
                (in_second.id, second.organization_id)
            ]
        );
    })
    .await;
}

#[tokio::test]
async fn a_notice_whose_session_start_has_passed_is_not_shown() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;
        assert_eq!(
            shown_ids(&db, relationship.coachee_id).await,
            vec![notice.id]
        );

        pass(&db, &notice).await;

        assert!(shown_ids(&db, relationship.coachee_id).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_notice_in_an_archived_organization_is_hidden_until_it_is_unarchived() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;

        archive_organization(&db, relationship.organization_id, relationship.coach_id).await;
        assert!(shown_ids(&db, relationship.coachee_id).await.is_empty());

        unarchive(&db, relationship.organization_id)
            .await
            .expect("the organization is unarchived");
        assert_eq!(
            shown_ids(&db, relationship.coachee_id).await,
            vec![notice.id]
        );
    })
    .await;
}

#[tokio::test]
async fn a_notice_in_an_organization_the_reader_left_is_hidden_until_they_return() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;
        let reader = relationship.coachee_id;

        remove_roles(&db, reader, relationship.organization_id).await;
        assert!(shown_ids(&db, reader).await.is_empty());

        seed_membership(&db, reader, relationship.organization_id).await;
        assert_eq!(shown_ids(&db, reader).await, vec![notice.id]);
    })
    .await;
}

#[tokio::test]
async fn a_super_admin_participant_is_shown_notices_in_an_organization_they_left() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;
        let reader = relationship.coachee_id;
        seed_role(&db, reader, Role::SuperAdmin, None).await;

        remove_roles(&db, reader, relationship.organization_id).await;

        assert_eq!(shown_ids(&db, reader).await, vec![notice.id]);
    })
    .await;
}

#[tokio::test]
async fn marking_seen_hides_the_notice_and_keeps_the_first_time() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;
        let reader = relationship.coachee_id;

        seen(&db, reader, &notice, &relationship)
            .await
            .expect("the reader marks it seen");
        let first_seen = stored(&db, &notice).await.seen_at;
        assert!(first_seen.is_some());
        assert!(shown_ids(&db, reader).await.is_empty());

        seen(&db, reader, &notice, &relationship)
            .await
            .expect("marking seen again succeeds");
        assert_eq!(stored(&db, &notice).await.seen_at, first_seen);
    })
    .await;
}

#[tokio::test]
async fn marking_one_notice_seen_leaves_a_newer_one_shown() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, older) = cancelled(&db).await;
        let newer = cancel_in(&db, &relationship, a_week()).await;

        seen(&db, relationship.coachee_id, &older, &relationship)
            .await
            .expect("the older notice is marked seen");

        assert_eq!(
            shown_ids(&db, relationship.coachee_id).await,
            vec![newer.id]
        );
    })
    .await;
}

#[tokio::test]
async fn the_canceller_and_a_non_participant_are_refused_and_nothing_changes() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;
        let outsider = seed_user(&db).await;
        seed_membership(&db, outsider, relationship.organization_id).await;

        for by in [relationship.coach_id, outsider] {
            let refused = seen(&db, by, &notice, &relationship)
                .await
                .expect_err("refused");
            assert_eq!(refusal(refused).0, 403, "{by}");
        }

        assert_eq!(stored(&db, &notice).await, notice);
    })
    .await;
}

#[tokio::test]
async fn marking_seen_in_an_archived_organization_is_refused_and_nothing_changes() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;
        archive_organization(&db, relationship.organization_id, relationship.coach_id).await;

        let refused = seen(&db, relationship.coachee_id, &notice, &relationship)
            .await
            .expect_err("refused");

        assert!(
            matches!(
                refused.error_kind,
                DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::OrganizationArchived
                ))
            ),
            "{refused:?}"
        );
        assert_eq!(stored(&db, &notice).await, notice);
    })
    .await;
}

#[tokio::test]
async fn a_notice_whose_session_start_has_passed_can_still_be_marked_seen() {
    within_time_limit(async {
        let db = database().await;
        let (relationship, notice) = cancelled(&db).await;
        let passed = pass(&db, &notice).await;

        seen(&db, relationship.coachee_id, &passed, &relationship)
            .await
            .expect("a passed notice is marked seen");
    })
    .await;
}
