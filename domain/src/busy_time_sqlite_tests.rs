//! Who may see a user's busy times, and which of the user's sessions fill them, against a
//! real SQL engine.

use chrono::TimeDelta;
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};

use super::tests::{hours, now};
use super::*;
use crate::coaching_sessions;
use crate::test_utils::sqlite::fixture::{
    make_colleagues, member_relationship, remove_roles, seed_relationship, seed_session,
};
use crate::test_utils::sqlite::{
    database, seed_membership, seed_organization, seed_user, within_time_limit,
};

/// One day from now.
fn window() -> Window {
    Window::new(now(), hours(24), now()).expect("a valid window")
}

/// TARGET coaches CALLER in O1, both members; TARGET coaches OTHER in O2 and is a colleague
/// of PEER in O1; COACH coaches TARGET in O3, which TARGET left. Each relationship has one
/// hour-long session: shared at hour 1, other at 3, colleague at 5, left at 7.
struct Scene {
    db: DatabaseConnection,
    target: Id,
    caller: Id,
    peer: Id,
    o1: Id,
    shared_relationship: Id,
    shared: Id,
    other: Id,
}

async fn scene() -> Scene {
    let db = database().await;
    let (target, caller, other_coachee, peer, coach) = (
        seed_user(&db).await,
        seed_user(&db).await,
        seed_user(&db).await,
        seed_user(&db).await,
        seed_user(&db).await,
    );
    let (o1, o2, o3) = (
        seed_organization(&db).await,
        seed_organization(&db).await,
        seed_organization(&db).await,
    );
    let shared_relationship = member_relationship(&db, o1, target, caller).await;
    let other_relationship = member_relationship(&db, o2, target, other_coachee).await;
    let colleagues = member_relationship(&db, o1, peer, target).await;
    make_colleagues(&db, colleagues).await;
    seed_membership(&db, coach, o3).await;
    let left = seed_relationship(&db, o3, coach, target).await;

    let shared = seed_session(&db, shared_relationship, None, hours(1)).await;
    let other = seed_session(&db, other_relationship, None, hours(3)).await;
    seed_session(&db, colleagues, None, hours(5)).await;
    seed_session(&db, left, None, hours(7)).await;
    Scene {
        db,
        target,
        caller,
        peer,
        o1,
        shared_relationship,
        shared,
        other,
    }
}

impl Scene {
    async fn may_view(&self, caller_id: Id, user_id: Id) -> Result<bool, Error> {
        Ok(may_view(&self.db, caller_id, user_id).await?.is_some())
    }

    /// TARGET's busy times as CALLER sees them, leaving out `except_session_id`.
    async fn busy(&self, except_session_id: Option<Id>) -> Result<Vec<Block>, Error> {
        let viewer = may_view(&self.db, self.caller, self.target)
            .await?
            .expect("the caller may view the target");
        Ok(find(&self.db, &viewer, window(), except_session_id)
            .await?
            .busy)
    }
}

/// An hour-long block starting `start` hours from now.
fn hour_at(start: i64) -> Block {
    Block {
        start: hours(start),
        end: hours(start + 1),
    }
}

/// BUSY-01
#[tokio::test]
async fn a_coachee_may_view_their_coach() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        assert!(s.may_view(s.caller, s.target).await?);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-02
#[tokio::test]
async fn a_coach_may_view_their_coachee() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        assert!(s.may_view(s.target, s.caller).await?);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-03
#[tokio::test]
async fn a_colleague_may_view_a_colleague() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        assert!(s.may_view(s.peer, s.target).await?);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-05
#[tokio::test]
async fn no_one_views_themselves() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        // A relationship pairing someone with themselves, so only the self rule refuses.
        seed_relationship(&s.db, s.o1, s.target, s.target).await;
        assert!(!s.may_view(s.target, s.target).await?);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-06
#[tokio::test]
async fn a_stranger_may_not_view() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        let stranger = seed_user(&s.db).await;
        seed_membership(&s.db, stranger, s.o1).await;
        assert!(!s.may_view(stranger, s.target).await?);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-08
#[tokio::test]
async fn no_one_views_a_person_removed_from_the_organization() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        remove_roles(&s.db, s.caller, s.o1).await;
        assert!(!s.may_view(s.target, s.caller).await?);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-04, BUSY-11
#[tokio::test]
async fn busy_times_span_organizations_and_kinds_but_skip_an_organization_the_user_left(
) -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        assert_eq!(s.busy(None).await?, [hour_at(1), hour_at(3), hour_at(5)]);
        Ok::<(), Error>(())
    })
    .await
}

/// Busy blocks once a shared session starts `before` the window and runs `minutes`.
async fn busy_with_session_starting(
    s: &Scene,
    before: TimeDelta,
    minutes: i16,
) -> Result<Vec<Block>, Error> {
    let early = seed_session(&s.db, s.shared_relationship, None, now() - before).await;
    coaching_sessions::ActiveModel {
        id: Set(early),
        duration_minutes: Set(minutes),
        ..Default::default()
    }
    .update(&s.db)
    .await
    .expect("the session's length is set");
    s.busy(None).await
}

/// BUSY-19
#[tokio::test]
async fn a_session_that_started_before_the_window_shows_trimmed_to_it() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        let busy = busy_with_session_starting(&s, TimeDelta::hours(2), 150).await?;
        assert_eq!(
            busy.first(),
            Some(&Block {
                start: now(),
                end: now() + TimeDelta::minutes(30),
            })
        );
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-19
#[tokio::test]
async fn the_longest_session_shows_its_last_minute_in_the_window() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        let before = TimeDelta::minutes(i64::from(MAX_DURATION_MINUTES - 1));
        let busy = busy_with_session_starting(&s, before, MAX_DURATION_MINUTES).await?;
        assert_eq!(
            busy.first(),
            Some(&Block {
                start: now(),
                end: now() + TimeDelta::minutes(1),
            })
        );
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-20
#[tokio::test]
async fn a_session_the_two_share_can_be_left_out() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        assert_eq!(s.busy(Some(s.shared)).await?, [hour_at(3), hour_at(5)]);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-21
#[tokio::test]
async fn a_session_with_someone_else_is_not_left_out() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        assert_eq!(
            s.busy(Some(s.other)).await?,
            [hour_at(1), hour_at(3), hour_at(5)]
        );
        Ok::<(), Error>(())
    })
    .await
}

/// MOVE-26
#[tokio::test]
async fn only_a_shared_session_is_left_out_of_a_busy_slot() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        let viewer = may_view(&s.db, s.caller, s.target)
            .await?
            .expect("the caller may view the target");
        let busy = |slot_hour: i64, except: Id| {
            let (db, viewer) = (&s.db, &viewer);
            async move {
                is_busy(
                    db,
                    viewer,
                    hours(slot_hour)..hours(slot_hour + 1),
                    Some(except),
                )
                .await
            }
        };
        assert!(!busy(1, s.shared).await?);
        assert!(busy(3, s.other).await?);
        Ok::<(), Error>(())
    })
    .await
}

/// BUSY-22
#[tokio::test]
async fn an_unknown_session_changes_nothing() -> Result<(), Error> {
    within_time_limit(async {
        let s = scene().await;
        assert_eq!(
            s.busy(Some(Id::new_v4())).await?,
            [hour_at(1), hour_at(3), hour_at(5)]
        );
        Ok::<(), Error>(())
    })
    .await
}
