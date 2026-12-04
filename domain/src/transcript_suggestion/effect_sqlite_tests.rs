//! The once-ever claim a session's suggested actions email takes, against a real SQL engine.

use entity_api::coaching_session_suggested_actions_email::claim;

use crate::error::Error;
use crate::test_utils::sqlite::{database, seed_coaching_session, within_time_limit};

#[tokio::test]
async fn a_session_is_claimed_the_first_time_only() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let (session_id, _) = seed_coaching_session(&db).await;

        assert!(claim(&db, session_id).await?, "the first claim takes it");
        assert!(!claim(&db, session_id).await?, "the second finds it taken");
        Ok::<(), Error>(())
    })
    .await
}
