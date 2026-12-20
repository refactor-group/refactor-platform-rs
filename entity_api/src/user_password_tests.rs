//! How a password is checked at sign-in and on a password change.

use std::time::{Duration, Instant};

use super::{check_password, decoy_hash, generate_hash, EntityApiErrorKind};

/// How long `password` against `hash` takes to refuse.
async fn time_to_refuse(password: &str, hash: Option<String>) -> Duration {
    let started = Instant::now();
    let refused = check_password(password.to_owned(), hash).await;
    assert_eq!(
        refused.map_err(|error| error.error_kind),
        Err(EntityApiErrorKind::RecordUnauthenticated)
    );
    started.elapsed()
}

#[tokio::test]
async fn only_the_matching_password_passes() {
    let hash = generate_hash("right".to_owned());

    assert!(check_password("right".to_owned(), Some(hash.clone()))
        .await
        .is_ok());
    time_to_refuse("wrong", Some(hash)).await;
    // The decoy's own password never passes when there is no hash.
    time_to_refuse("decoy", None).await;
}

#[tokio::test]
async fn a_missing_hash_takes_as_long_to_refuse_as_a_wrong_password() {
    let hash = generate_hash("right".to_owned());
    decoy_hash();

    let wrong = time_to_refuse("wrong", Some(hash)).await;
    let missing = time_to_refuse("wrong", None).await;

    assert!(
        missing * 4 >= wrong,
        "no hash refused in {missing:?}, a wrong password in {wrong:?}"
    );
}
