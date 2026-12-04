use chrono::TimeDelta;
use sea_orm::{DatabaseBackend, MockDatabase};

use super::{claim, fail, mark_sent, purge, release, supersede, Claimed, Model, New};
use crate::test_sql::{at_noon, sql, writing};
use crate::Id;

fn claimed() -> Claimed {
    Claimed {
        id: Id::new_v4(),
        kind: "session_scheduled".to_string(),
        attempts: 1,
        created_at: at_noon(),
        deadline: None,
        request: serde_json::Value::Null,
        claim_id: Id::new_v4(),
    }
}

#[tokio::test]
async fn claim_sql_is_unchanged() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();

    claim(&db, at_noon(), TimeDelta::minutes(5), 10, Id::new_v4())
        .await
        .expect("the claim runs");

    insta::assert_snapshot!("claim_sql", sql(db));
}

#[tokio::test]
async fn mark_sent_sql_is_unchanged() {
    let db = writing(&[1]);

    mark_sent(&db, &claimed(), at_noon())
        .await
        .expect("the row is marked sent");

    insta::assert_snapshot!("mark_sent_sql", sql(db));
}

#[tokio::test]
async fn fail_sql_is_unchanged() {
    let db = writing(&[1]);

    fail(&db, &claimed(), at_noon(), "rejected")
        .await
        .expect("the row fails");

    insta::assert_snapshot!("fail_sql", sql(db));
}

#[tokio::test]
async fn release_sql_is_unchanged() {
    let db = writing(&[1]);

    release(&db, &claimed(), at_noon(), at_noon(), "timed out")
        .await
        .expect("the row is released");

    insta::assert_snapshot!("release_sql", sql(db));
}

#[tokio::test]
async fn supersede_sql_is_unchanged() {
    let db = writing(&[1, 1]);
    let row = New {
        kind: "session_scheduled".to_string(),
        subject_key: "session:1".to_string(),
        recipient_user_id: Id::new_v4(),
        request: serde_json::Value::Null,
        deadline: None,
    };

    supersede(&db, &row, at_noon(), "superseded")
        .await
        .expect("the conversation is superseded");

    insta::assert_snapshot!("supersede_sql", sql(db));
}

#[tokio::test]
async fn purge_sql_is_unchanged() {
    let db = writing(&[1]);

    purge(&db, at_noon(), at_noon())
        .await
        .expect("finished rows are purged");

    insta::assert_snapshot!("purge_sql", sql(db));
}
