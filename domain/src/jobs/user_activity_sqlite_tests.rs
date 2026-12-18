//! What a flush leaves in the table and in the recorder, against a real SQL engine.

use chrono::{TimeZone, Utc};
use entity::user_activity::{Entity, Model};
use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::{ConnectionTrait, DatabaseConnection, EntityTrait};

use super::*;
use crate::test_utils::jobs::job_context;
use crate::test_utils::sqlite::{database, seed_user, within_time_limit};
use crate::user_activity::Activity;

/// A fixed instant `hour` hours into 2026-12-01, UTC.
fn at(hour: u32) -> DateTimeWithTimeZone {
    Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0)
        .single()
        .expect("the instant is valid")
        .into()
}

/// Every stored activity row.
async fn rows(db: &DatabaseConnection) -> Vec<Model> {
    Entity::find()
        .all(db)
        .await
        .expect("the activity table reads")
}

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
        let mut stored: Vec<_> = rows(&ctx.db)
            .await
            .into_iter()
            .map(|row| (row.user_id, row.last_active_at, row.last_login_at))
            .collect();
        stored.sort();
        let mut expected = vec![(browsing, at(1), None), (logged_in, at(2), Some(at(2)))];
        expected.sort();
        assert_eq!(stored, expected);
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
        assert!(rows(&ctx.db).await.is_empty());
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
        assert_eq!(
            recorder.take(),
            vec![Activity {
                user_id,
                active_at: at(1),
                logged_in_at: Some(at(1)),
            }]
        );
    })
    .await
}
