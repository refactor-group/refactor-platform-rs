//! What activity writes leave in the table and which members the organization read lists.

use chrono::{TimeZone, Utc};
use entity::roles::Role;
use entity::user_activity::{Entity, Model};
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::{DatabaseConnection, EntityTrait};

use super::{find_by_organization, record, Activity, MemberActivity};
use crate::error::Error;
use crate::test_utils::sqlite::{
    database, seed_membership, seed_organization, seed_role, seed_user, within_time_limit,
};
use crate::Id;

/// A fixed instant `hour` hours into 2026-12-01, UTC.
fn at(hour: u32) -> DateTimeWithTimeZone {
    Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0)
        .single()
        .expect("the instant is valid")
        .into()
}

/// Three distinct instants, earliest first.
fn instants() -> (
    DateTimeWithTimeZone,
    DateTimeWithTimeZone,
    DateTimeWithTimeZone,
) {
    (at(1), at(2), at(3))
}

/// An activity of `user_id` at `active_at`, with a login at `logged_in_at` if any.
fn activity(
    user_id: Id,
    active_at: DateTimeWithTimeZone,
    logged_in_at: Option<DateTimeWithTimeZone>,
) -> Activity {
    Activity {
        user_id,
        active_at,
        logged_in_at,
    }
}

/// The user's stored row, or `None` when there is none.
async fn stored(db: &DatabaseConnection, user_id: Id) -> Option<Model> {
    Entity::find_by_id(user_id)
        .one(db)
        .await
        .expect("the activity row reads")
}

/// The user's stored `(last_active_at, last_login_at)`.
async fn stored_times(
    db: &DatabaseConnection,
    user_id: Id,
) -> (DateTimeWithTimeZone, Option<DateTimeWithTimeZone>) {
    stored(db, user_id)
        .await
        .map(|row| (row.last_active_at, row.last_login_at))
        .expect("the activity row exists")
}

#[tokio::test]
async fn a_first_record_creates_the_row_with_the_login_only_when_there_was_one() -> Result<(), Error>
{
    within_time_limit(async {
        let db = database().await;
        let (logged_in, browsing) = (seed_user(&db).await, seed_user(&db).await);
        let (t1, _, _) = instants();

        record(
            &db,
            &[
                activity(logged_in, t1, Some(t1)),
                activity(browsing, t1, None),
            ],
        )
        .await?;

        assert_eq!(stored_times(&db, logged_in).await, (t1, Some(t1)));
        assert_eq!(stored_times(&db, browsing).await, (t1, None));
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn a_later_activity_without_a_login_advances_activity_and_keeps_the_login(
) -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        let (t1, t2, _) = instants();
        record(&db, &[activity(user_id, t1, Some(t1))]).await?;

        record(&db, &[activity(user_id, t2, None)]).await?;

        assert_eq!(stored_times(&db, user_id).await, (t2, Some(t1)));
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn an_older_activity_changes_nothing() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        let (t1, t2, _) = instants();
        record(&db, &[activity(user_id, t2, Some(t2))]).await?;
        let before = stored(&db, user_id).await;

        record(&db, &[activity(user_id, t1, Some(t1))]).await?;

        assert_eq!(stored_times(&db, user_id).await, (t2, Some(t2)));
        assert_eq!(stored(&db, user_id).await, before);
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn a_newer_login_is_kept_even_when_its_activity_is_older_than_the_stored_one(
) -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        let (t1, t2, t3) = instants();
        record(&db, &[activity(user_id, t3, Some(t1))]).await?;

        record(&db, &[activity(user_id, t2, Some(t2))]).await?;

        assert_eq!(stored_times(&db, user_id).await, (t3, Some(t2)));
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn a_newer_activity_carrying_an_older_login_keeps_the_stored_login() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        let (t1, t2, t3) = instants();
        record(&db, &[activity(user_id, t2, Some(t2))]).await?;

        record(&db, &[activity(user_id, t3, Some(t1))]).await?;

        assert_eq!(stored_times(&db, user_id).await, (t3, Some(t2)));
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn an_older_activity_without_any_login_leaves_the_row_without_one() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        let (t1, _, t3) = instants();
        record(&db, &[activity(user_id, t3, None)]).await?;

        record(&db, &[activity(user_id, t1, None)]).await?;

        assert_eq!(stored_times(&db, user_id).await, (t3, None));
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn an_activity_of_an_unknown_user_is_dropped_and_the_rest_written() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let (known, unknown) = (seed_user(&db).await, Id::new_v4());
        let (t1, _, _) = instants();

        let written = record(
            &db,
            &[activity(unknown, t1, Some(t1)), activity(known, t1, None)],
        )
        .await?;

        assert_eq!(written, 1);
        assert_eq!(stored_times(&db, known).await, (t1, None));
        assert_eq!(stored(&db, unknown).await, None);
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn an_empty_batch_writes_nothing() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;

        let written = record(&db, &[]).await?;

        assert_eq!(written, 0);
        assert!(Entity::find()
            .all(&db)
            .await
            .expect("the activity table reads")
            .is_empty());
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn an_organization_read_lists_each_of_its_members_once_with_their_activity(
) -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let (org_a, org_b) = (seed_organization(&db).await, seed_organization(&db).await);
        let (t1, t2, t3) = instants();

        let with_row = seed_user(&db).await;
        seed_membership(&db, with_row, org_a).await;
        let without_row = seed_user(&db).await;
        seed_membership(&db, without_row, org_a).await;
        let in_both = seed_user(&db).await;
        seed_membership(&db, in_both, org_a).await;
        seed_membership(&db, in_both, org_b).await;
        let only_in_b = seed_user(&db).await;
        seed_membership(&db, only_in_b, org_b).await;
        let super_admin = seed_user(&db).await;
        seed_role(&db, super_admin, Role::SuperAdmin, None).await;
        let two_roles = seed_user(&db).await;
        seed_membership(&db, two_roles, org_a).await;
        seed_role(&db, two_roles, Role::Admin, Some(org_a)).await;

        record(
            &db,
            &[
                activity(with_row, t2, Some(t1)),
                activity(in_both, t3, None),
                activity(only_in_b, t3, Some(t3)),
                activity(super_admin, t3, Some(t3)),
                activity(two_roles, t1, Some(t1)),
            ],
        )
        .await?;

        let member = |user_id, last_login_at, last_active_at| MemberActivity {
            user_id,
            last_login_at,
            last_active_at,
        };
        let in_both_activity = member(in_both, None, Some(t3));
        let mut expected_a = vec![
            member(with_row, Some(t1), Some(t2)),
            member(without_row, None, None),
            in_both_activity.clone(),
            member(two_roles, Some(t1), Some(t1)),
        ];
        expected_a.sort_by_key(|row| row.user_id);
        let mut expected_b = vec![in_both_activity, member(only_in_b, Some(t3), Some(t3))];
        expected_b.sort_by_key(|row| row.user_id);

        assert_eq!(find_by_organization(&db, org_a).await?, expected_a);
        assert_eq!(find_by_organization(&db, org_b).await?, expected_b);
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn one_user_twice_in_a_batch_is_written_once_with_both_merged() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        let (t1, t2, _) = instants();

        let written = record(
            &db,
            &[activity(user_id, t1, Some(t1)), activity(user_id, t2, None)],
        )
        .await?;

        assert_eq!(written, 1);
        assert_eq!(stored_times(&db, user_id).await, (t2, Some(t1)));
        Ok::<(), Error>(())
    })
    .await
}
