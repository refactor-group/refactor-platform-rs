use sea_orm::{DatabaseBackend, MockDatabase};

use super::{claim, complete, release, Claimed, Model, Target};
use crate::lease::Released;
use crate::test_sql::{at_noon, sql, writing};
use crate::Id;

fn claimed() -> Claimed {
    Claimed {
        id: Id::new_v4(),
        user_id: Id::new_v4(),
        target: Target::Session(Id::new_v4()),
        claim_id: Id::new_v4(),
    }
}

#[tokio::test]
async fn claim_sql_is_unchanged() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results(vec![Vec::<Model>::new()])
        .into_connection();

    claim(&db, at_noon(), Id::new_v4(), 10)
        .await
        .expect("the claim runs");

    insta::assert_snapshot!("claim_sql", sql(db));
}

#[tokio::test]
async fn complete_sql_is_unchanged() {
    let db = writing(&[1]);

    assert!(complete(&db, &claimed()).await.expect("the row completes"));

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
