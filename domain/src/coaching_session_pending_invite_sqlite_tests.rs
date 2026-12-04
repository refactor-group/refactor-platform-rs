//! Who may claim an owed invite, and what a stale claim and repeated failures leave behind,
//! against a real SQL engine.

use std::collections::BTreeSet;

use chrono::{NaiveDate, NaiveDateTime, TimeDelta};
use entity::coaching_session_pending_invites;
use entity_api::coaching_session_pending_invite::{self, Claimed, Target};
use entity_api::coaching_session_pending_reschedule::{Released, LEASE, MAX_ATTEMPTS};
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait};

use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_coaching_session, within_time_limit,
};
use crate::Id;

fn now() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(2026, 12, 1)
        .and_then(|day| day.and_hms_opt(12, 0, 0))
        .expect("valid test time")
}

/// A database owing one session invite to one user.
async fn owing_one() -> DatabaseConnection {
    let db = database().await;
    mirror_migration_defaults(&db).await;
    let (session_id, user_id) = seed_coaching_session(&db).await;
    coaching_session_pending_invite::queue(
        &db,
        &BTreeSet::from([Target::Session(session_id)]),
        &[user_id],
    )
    .await
    .expect("the invite is owed");
    db
}

async fn claim(db: &DatabaseConnection, when: NaiveDateTime, claim_id: Id) -> Vec<Claimed> {
    coaching_session_pending_invite::claim(db, when, claim_id, 10)
        .await
        .expect("the claim runs")
}

async fn claim_one(db: &DatabaseConnection, when: NaiveDateTime) -> Claimed {
    let [claimed] =
        <[_; 1]>::try_from(claim(db, when, Id::new_v4()).await).expect("one invite is claimed");
    claimed
}

/// Each owed invite's failed attempts and claim.
async fn owed(db: &DatabaseConnection) -> Vec<(i16, Option<Id>)> {
    coaching_session_pending_invites::Entity::find()
        .all(db)
        .await
        .expect("the owed invites read")
        .into_iter()
        .map(|row| (row.attempts, row.claim_id))
        .collect()
}

#[tokio::test]
async fn a_claimed_invite_is_not_claimed_again_while_its_lease_holds() {
    within_time_limit(async {
        let db = owing_one().await;
        claim_one(&db, now()).await;

        let just_before = now() + LEASE - TimeDelta::seconds(1);
        assert!(claim(&db, just_before, Id::new_v4()).await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn an_invite_whose_lease_lapsed_is_claimed_again() {
    within_time_limit(async {
        let db = owing_one().await;
        claim_one(&db, now()).await;
        let second = Id::new_v4();

        let reclaimed = claim(&db, now() + LEASE, second).await;

        assert_eq!(reclaimed.len(), 1);
        assert_eq!(reclaimed[0].claim_id, second);
        assert_eq!(owed(&db).await, vec![(0, Some(second))]);
    })
    .await;
}

#[tokio::test]
async fn a_claim_retaken_after_its_lease_lapsed_neither_completes_nor_releases() {
    within_time_limit(async {
        let db = owing_one().await;
        let stale = claim_one(&db, now()).await;
        let retaken = claim_one(&db, now() + LEASE).await;

        let completed = coaching_session_pending_invite::complete(&db, &stale)
            .await
            .expect("the stale complete runs");
        let released = coaching_session_pending_invite::release(&db, &stale)
            .await
            .expect("the stale release runs");

        assert!(!completed);
        assert_eq!(released, Released::Superseded);
        assert_eq!(owed(&db).await, vec![(0, Some(retaken.claim_id))]);
    })
    .await;
}

#[tokio::test]
async fn an_invite_released_max_attempts_times_is_given_up() {
    within_time_limit(async {
        let db = owing_one().await;
        let mut outcomes = Vec::new();
        for _ in 0..MAX_ATTEMPTS {
            let claimed = claim_one(&db, now()).await;
            outcomes.push(
                coaching_session_pending_invite::release(&db, &claimed)
                    .await
                    .expect("the release runs"),
            );
        }

        let expected: Vec<_> = (1..MAX_ATTEMPTS)
            .map(|_| Released::Retrying)
            .chain([Released::GaveUp])
            .collect();
        assert_eq!(outcomes, expected);
        assert_eq!(owed(&db).await, Vec::new());
    })
    .await;
}

#[tokio::test]
async fn the_last_failure_gives_up_before_another_sweep_can_claim_the_invite() {
    within_time_limit(async {
        let db = owing_one().await;
        for _ in 1..MAX_ATTEMPTS {
            let claimed = claim_one(&db, now()).await;
            coaching_session_pending_invite::release(&db, &claimed)
                .await
                .expect("the release runs");
        }
        // Stands in for another sweep claiming the row the moment its claim is cleared.
        db.execute_unprepared(
            "CREATE TRIGGER refactor_platform.another_sweep \
             AFTER UPDATE ON coaching_session_pending_invites \
             WHEN NEW.claim_id IS NULL \
             BEGIN UPDATE coaching_session_pending_invites \
             SET claim_id = NEW.id, claimed_at = OLD.claimed_at WHERE id = NEW.id; END",
        )
        .await
        .expect("the trigger is created");
        let last = claim_one(&db, now()).await;

        let released = coaching_session_pending_invite::release(&db, &last)
            .await
            .expect("the release runs");

        assert_eq!(released, Released::GaveUp);
        assert_eq!(owed(&db).await, Vec::new());
        assert!(claim(&db, now() + LEASE, Id::new_v4()).await.is_empty());
    })
    .await;
}
