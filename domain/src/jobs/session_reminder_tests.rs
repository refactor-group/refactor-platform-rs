//! The sweep's statement order and transaction shape, which only a mock records.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{NaiveDateTime, TimeDelta, Utc};
use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult, Value};

use super::*;
use crate::test_utils::config::composing_with;
use crate::test_utils::mock::both_participants_are_members;
use crate::{coaching_relationships, coaching_sessions, organizations, users, Id};
use entity::coaching_session_reminders;

/// One claimed `(session, recipient)` row as `claim_due_reminders` returns it.
fn claim_row(
    session_id: Id,
    user_id: Id,
    start: NaiveDateTime,
    claim_id: Id,
) -> BTreeMap<String, Value> {
    BTreeMap::from([
        ("coaching_session_id".to_string(), session_id.into()),
        ("user_id".to_string(), user_id.into()),
        ("sent_for_start".to_string(), start.into()),
        ("claim_id".to_string(), claim_id.into()),
    ])
}

fn session(relationship_id: Id, date: NaiveDateTime) -> coaching_sessions::Model {
    coaching_sessions::Model {
        id: Id::new_v4(),
        coaching_relationship_id: relationship_id,
        coaching_session_series_id: None,
        ical_sequence: 0,
        ical_recurrence_id: None,
        collab_document_name: None,
        date,
        duration_minutes: 60,
        title: None,
        meeting_url: None,
        provider: None,
        created_at: Utc::now().into(),
        updated_at: Utc::now().into(),
        hydrated_at: None,
        scheduled_by_user_id: Id::nil(),
        meeting_url_created_by_user_id: None,
    }
}

fn user(first_name: &str) -> users::Model {
    users::Model {
        id: Id::new_v4(),
        email: format!("{}@example.com", first_name.to_lowercase()),
        first_name: first_name.to_string(),
        last_name: "Smith".to_string(),
        display_name: None,
        password: None,
        github_username: None,
        github_profile_url: None,
        timezone: "UTC".to_string(),
        roles: vec![],
        invite_status: None,
        created_at: Utc::now().into(),
        updated_at: Utc::now().into(),
        default_coaching_session_duration_minutes: 60,
        reschedule_notice_hours: crate::users::DEFAULT_RESCHEDULE_NOTICE_HOURS,
        working_hours_start: crate::working_hours::default_start(),
        working_hours_end: crate::working_hours::default_end(),
    }
}

fn organization(id: Id) -> organizations::Model {
    organizations::Model {
        id,
        name: "Acme".to_string(),
        logo: None,
        slug: "acme".to_string(),
        archived_at: None,
        archived_by: None,
        created_at: Utc::now().into(),
        updated_at: Utc::now().into(),
    }
}

fn exec_ok() -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

/// A due reminder is loaded on the pool, then written in one transaction that locks the
/// session, then the claim, reads whether the recipient is still owed it, then locks the
/// outbox's conversation, and writes no other way: the
/// provider is never called. A second tick, whose claim finds nothing current, writes nothing.
#[tokio::test]
async fn a_reminder_locks_the_session_then_its_claim_then_the_conversation_in_one_transaction() {
    let mut server = mockito::Server::new_async().await;
    let provider = server
        .mock("POST", mockito::Matcher::Any)
        .expect(0)
        .create_async()
        .await;
    let (coach, coachee) = (user("Cal"), user("Dee"));
    let relationship = coaching_relationships::Model {
        id: Id::new_v4(),
        organization_id: Id::new_v4(),
        coach_id: coach.id,
        coachee_id: coachee.id,
        kind: crate::coaching_relationship_kind::Kind::Coaching,
        slug: "rel".to_string(),
        created_at: Utc::now().into(),
        updated_at: Utc::now().into(),
    };
    let session = session(
        relationship.id,
        Utc::now().naive_utc() + TimeDelta::hours(2),
    );
    let claim_id = Id::new_v4();
    let claim = coaching_session_reminders::Model {
        id: Id::new_v4(),
        user_id: coachee.id,
        coaching_session_id: session.id,
        sent_for_start: session.date,
        claim_id,
        created_at: Utc::now().into(),
        updated_at: Utc::now().into(),
    };
    let db = Arc::new(
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![claim_row(
                session.id,
                coachee.id,
                session.date,
                claim_id,
            )]])
            .append_query_results([vec![session.clone()]])
            .append_query_results([vec![relationship.clone()]])
            .append_query_results([vec![coach]])
            .append_query_results([vec![coachee]])
            .append_query_results([vec![organization(relationship.organization_id)]])
            .append_query_results([vec![session.clone()]])
            .append_query_results([vec![claim]])
            .append_query_results([vec![relationship.clone()]])
            .append_query_results([both_participants_are_members(&relationship)])
            // the conversation lock and the outbox write
            .append_exec_results([exec_ok(), exec_ok()])
            // the second tick's claim
            .append_query_results([Vec::<BTreeMap<String, Value>>::new()])
            .into_connection(),
    );
    let ctx = Context {
        db: db.clone(),
        config: composing_with(&[
            "--resend-api-key=test_key",
            &format!("--resend-base-url={}", server.url()),
        ]),
    };
    let sweep = Sweep::from_config(&ctx.config).expect("the sweep is configured");

    let first = sweep.run(&ctx).await.expect("the first tick runs");
    let second = sweep.run(&ctx).await.expect("the second tick runs");

    assert_eq!((first.processed, first.attempted), (1, 1));
    assert_eq!((second.processed, second.attempted), (0, 0));
    provider.assert_async().await;
    drop(ctx);
    let log = Arc::try_unwrap(db)
        .expect("the context has been dropped")
        .into_transaction_log()
        .into_iter()
        .map(|txn| {
            txn.statements()
                .iter()
                .map(|statement| statement.sql.clone())
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let writes = log
        .iter()
        .filter(|sql| sql.iter().any(|q| q.contains("email_outbox")))
        .collect::<Vec<_>>();
    let [txn] = writes[..] else {
        panic!("one transaction writes the outbox: {log:?}");
    };
    let steps = [
        "BEGIN",
        r#"FROM "refactor_platform"."coaching_sessions""#,
        r#"FROM "refactor_platform"."coaching_session_reminders""#,
        r#"FROM "refactor_platform"."coaching_relationships""#,
        r#"FROM "refactor_platform"."user_roles""#,
        "pg_advisory_xact_lock",
        r#"INSERT INTO "refactor_platform"."email_outbox""#,
        "COMMIT",
    ];
    assert_eq!(txn.len(), steps.len(), "{txn:?}");
    assert!(
        txn.iter().zip(steps).all(|(sql, step)| sql.contains(step)),
        "{txn:?}"
    );
    assert!(
        txn[1..3].iter().all(|lock| lock.ends_with("FOR UPDATE")),
        "{txn:?}"
    );
}
