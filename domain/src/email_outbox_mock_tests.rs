use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, TransactionTrait};

use super::*;
use crate::test_utils::email_outbox::outgoing_email;
use crate::test_utils::mock::statements;

fn envelope(subject: Subject, recipient_id: Id) -> Envelope {
    Envelope {
        kind: "test",
        subject,
        recipient_id,
        email: outgoing_email("test"),
        deadline: None,
    }
}

#[tokio::test]
async fn enqueue_locks_each_conversation_once_before_writing() {
    let done = MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    };
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_exec_results([done.clone(), done.clone(), done])
        .into_connection();
    let (relationship, coachee, coach) = (Id::new_v4(), Id::new_v4(), Id::new_v4());

    let txn = db.begin().await.expect("the transaction begins");
    enqueue(
        &txn,
        [
            envelope(Subject::CoachingRelationship(relationship), coachee),
            envelope(Subject::CoachingRelationship(relationship), coachee),
            envelope(Subject::CoachingRelationship(relationship), coach),
        ],
    )
    .await
    .expect("the emails are enqueued");
    txn.commit().await.expect("the transaction commits");

    let sql = statements(db);
    assert_eq!(sql.len(), 5, "{sql:?}");
    assert_eq!(sql[0], "BEGIN", "{sql:?}");
    assert!(
        sql[1..3]
            .iter()
            .all(|statement| statement.contains("pg_advisory_xact_lock")),
        "one lock per conversation comes first, inside the transaction: {sql:?}"
    );
    assert!(sql[3].starts_with("INSERT INTO"), "{sql:?}");
    assert_eq!(sql[4], "COMMIT", "{sql:?}");
}
