//! How a password is checked at sign-in and on a password change.

use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use super::{
    generate_hash, password_check_slots, verify_password, EntityApiErrorKind, DECOY_HASH,
    PASSWORD_CHECKS,
};

/// Held by tests that time checks or take every slot, so neither skews the other.
static SLOTS: Mutex<()> = Mutex::const_new(());

/// How long `password` against `hash` takes to refuse.
async fn time_to_refuse(password: &str, hash: Option<&str>) -> Duration {
    let started = Instant::now();
    let refused = verify_password(password, hash).await;
    assert_eq!(
        refused.map_err(|error| error.error_kind),
        Err(EntityApiErrorKind::RecordUnauthenticated)
    );
    started.elapsed()
}

/// The `$argon2id$v=..$m=..,t=..,p=..` prefix of a PHC hash string.
fn cost(hash: &str) -> String {
    hash.split('$').take(4).collect::<Vec<_>>().join("$")
}

#[tokio::test]
async fn only_the_matching_password_passes() {
    let hash = generate_hash("right".to_owned());

    assert!(verify_password("right", Some(&hash)).await.is_ok());
    time_to_refuse("wrong", Some(&hash)).await;
    // The decoy's own password never passes when there is no hash.
    time_to_refuse("decoy", None).await;
}

#[tokio::test]
async fn the_decoy_costs_what_a_real_hash_costs() {
    assert_eq!(cost(DECOY_HASH), cost(&generate_hash("any".to_owned())));
}

#[tokio::test]
async fn a_missing_hash_takes_as_long_to_refuse_as_a_wrong_password() {
    let _slots = SLOTS.lock().await;
    let hash = generate_hash("right".to_owned());

    let wrong = time_to_refuse("wrong", Some(&hash)).await;
    let missing = time_to_refuse("wrong", None).await;

    assert!(
        missing * 4 >= wrong,
        "no hash refused in {missing:?}, a wrong password in {wrong:?}"
    );
}

#[tokio::test]
async fn a_check_waits_while_every_slot_is_taken() {
    let _slots = SLOTS.lock().await;
    let hash = generate_hash("right".to_owned());
    let slots = u32::try_from(password_check_slots()).expect("a small count");
    let taken = PASSWORD_CHECKS
        .clone()
        .acquire_many_owned(slots)
        .await
        .expect("the semaphore is open");

    let waiting = tokio::time::timeout(
        Duration::from_millis(200),
        verify_password("right", Some(&hash)),
    )
    .await;
    drop(taken);

    assert!(waiting.is_err(), "a check ran with no free slot");
    assert!(verify_password("right", Some(&hash)).await.is_ok());
}
