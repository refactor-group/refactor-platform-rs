//! How a password is checked at sign-in and on a password change.

use std::time::{Duration, Instant};

use tokio::sync::Mutex;

use super::{
    argon2_slot_count, generate_hash, verify_password, EntityApiErrorKind, ARGON2_SLOTS, DECOY_HASH,
};

/// Held by tests that time checks or take every slot, so neither skews the other.
static SLOTS: Mutex<()> = Mutex::const_new(());

/// A stored hash of `password`.
async fn hash_of(password: &str) -> String {
    generate_hash(password.to_owned())
        .await
        .expect("argon2 hashes it")
}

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
    let hash = hash_of("right").await;

    assert!(verify_password("right", Some(&hash)).await.is_ok());
    time_to_refuse("wrong", Some(&hash)).await;
    // The decoy's own password never passes when there is no hash.
    time_to_refuse("decoy", None).await;
}

#[tokio::test]
async fn the_decoy_costs_what_a_real_hash_costs() {
    assert_eq!(cost(DECOY_HASH), cost(&hash_of("any").await));
}

#[tokio::test]
async fn a_missing_hash_takes_as_long_to_refuse_as_a_wrong_password() {
    let _slots = SLOTS.lock().await;
    let hash = hash_of("right").await;

    let wrong = time_to_refuse("wrong", Some(&hash)).await;
    let missing = time_to_refuse("wrong", None).await;

    assert!(
        missing * 4 >= wrong,
        "no hash refused in {missing:?}, a wrong password in {wrong:?}"
    );
}

#[tokio::test]
async fn checks_and_hashes_wait_while_every_slot_is_taken() {
    let _slots = SLOTS.lock().await;
    let hash = hash_of("right").await;
    let slots = u32::try_from(argon2_slot_count()).expect("a small count");
    let taken = ARGON2_SLOTS
        .clone()
        .acquire_many_owned(slots)
        .await
        .expect("the semaphore is open");

    let wait = Duration::from_millis(200);
    let check = tokio::time::timeout(wait, verify_password("right", Some(&hash))).await;
    let new_hash = tokio::time::timeout(wait, generate_hash("new".to_owned())).await;
    drop(taken);

    assert!(check.is_err(), "a check ran with no free slot");
    assert!(new_hash.is_err(), "a hash ran with no free slot");
    assert!(verify_password("right", Some(&hash)).await.is_ok());
}
