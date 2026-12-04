use chrono::TimeDelta;
use sea_orm::{DatabaseBackend, MockDatabase};

use super::{claim_due, complete, release, Claimed, Completed, Model, Released, Schedule, Timing};
use crate::test_sql::{at_noon, sql, writing};
use crate::Id;

fn claimed() -> Claimed {
    Claimed {
        coaching_session_id: Id::new_v4(),
        claim_id: Id::new_v4(),
        revision: 0,
        announced: Schedule {
            date: at_noon(),
            duration_minutes: 60,
        },
    }
}

#[tokio::test]
async fn claim_due_sql_is_unchanged() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();
    let timing = Timing {
        settle: TimeDelta::seconds(60),
        settle_max: TimeDelta::seconds(300),
        lease: TimeDelta::seconds(120),
    };

    claim_due(&db, at_noon(), timing, Id::new_v4(), 10)
        .await
        .expect("the claim runs");

    insta::assert_snapshot!("claim_due_sql", sql(db));
}

/// Both statements: the settle misses, so the rebase runs.
#[tokio::test]
async fn complete_sql_is_unchanged() {
    let db = writing(&[0, 1]);
    let sent = claimed().announced;

    let completed = complete(&db, &claimed(), sent)
        .await
        .expect("the row completes");
    assert_eq!(completed, Completed::StillPending);

    insta::assert_snapshot!("complete_sql", sql(db));
}

/// Both statements: the give-up misses, so the release runs.
#[tokio::test]
async fn release_sql_is_unchanged() {
    let db = writing(&[0, 1]);

    let released = release(&db, &claimed()).await.expect("the row is released");
    assert_eq!(released, Released::Retrying);

    insta::assert_snapshot!("release_sql", sql(db));
}
