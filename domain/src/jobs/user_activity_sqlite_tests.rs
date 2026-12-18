//! What a flush leaves in the table and in the recorder, against a real SQL engine.

use std::collections::BTreeMap;

use sea_orm::ConnectionTrait;

use super::*;
use crate::test_utils::jobs::job_context;
use crate::test_utils::sqlite::read_back::user_activity;
use crate::test_utils::sqlite::{at, database, seed_user, within_time_limit};
use crate::user_activity::Activity;

#[tokio::test]
async fn a_run_writes_each_pending_user_and_empties_the_recorder() -> Result<(), Error> {
    within_time_limit(async {
        let db = database().await;
        let (browsing, logged_in) = (seed_user(&db).await, seed_user(&db).await);
        let recorder = Arc::new(Recorder::default());
        recorder.saw(browsing, at(1));
        recorder.logged_in(logged_in, at(2));
        let ctx = job_context(db);

        let outcome = Flush::new(Arc::clone(&recorder)).run(&ctx).await?;

        assert_eq!(outcome.processed, 2);
        assert_eq!(
            user_activity(&ctx.db).await,
            BTreeMap::from([(browsing, (at(1), None)), (logged_in, (at(2), Some(at(2)))),])
        );
        assert!(recorder.take().is_empty());
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn a_run_with_nothing_pending_writes_nothing() -> Result<(), Error> {
    within_time_limit(async {
        let ctx = job_context(database().await);

        let outcome = Flush::new(Arc::default()).run(&ctx).await?;

        assert_eq!(outcome.processed, 0);
        assert!(user_activity(&ctx.db).await.is_empty());
        Ok::<(), Error>(())
    })
    .await
}

#[tokio::test]
async fn a_failed_write_keeps_the_batch_for_the_next_run() {
    within_time_limit(async {
        let db = database().await;
        let user_id = seed_user(&db).await;
        let recorder = Arc::new(Recorder::default());
        recorder.logged_in(user_id, at(1));
        db.execute_unprepared("DROP TABLE refactor_platform.user_activity")
            .await
            .expect("the activity table drops");
        let ctx = job_context(db);

        let outcome = Flush::new(Arc::clone(&recorder)).run(&ctx).await;

        assert!(outcome.is_err(), "the write fails");
        assert_eq!(recorder.take(), vec![Activity::logged_in(user_id, at(1))]);
    })
    .await
}
