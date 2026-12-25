//! Helpers for mock database tests: membership fixtures and statement assertions.

use crate::test_utils::config::sending_to;
use crate::Id;
use crate::{coaching_relationships, organizations};
use mockito::{Matcher, Mock, ServerGuard};
use sea_orm::{DatabaseConnection, MockExecResult, Statement, Transaction, Value};
use service::config::Config;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Mock rows for the organization-membership filter, keeping both participants.
///
/// Every notify-set builder runs this filter after loading the relationship, so
/// mocks feeding those paths need one appended result per participant.
pub(crate) fn both_participants_are_members(
    relationship: &coaching_relationships::Model,
) -> Vec<BTreeMap<String, Value>> {
    members(&[relationship.coach_id, relationship.coachee_id])
}

/// The mock row of a query that selects one `id`, such as a check that a row passes a filter.
pub(crate) fn id_row(id: Id) -> BTreeMap<String, Value> {
    BTreeMap::from([("id".to_string(), id.into())])
}

/// An exec result for a write that changed one row.
pub(crate) fn exec_ok() -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

/// A coaching relationship between two new users in a new organization.
pub(crate) fn coaching_relationship() -> coaching_relationships::Model {
    let now = chrono::Utc::now();
    coaching_relationships::Model {
        id: Id::new_v4(),
        organization_id: Id::new_v4(),
        coach_id: Id::new_v4(),
        coachee_id: Id::new_v4(),
        kind: crate::coaching_relationship_kind::Kind::Coaching,
        slug: "test-slug".to_string(),
        created_at: now.into(),
        updated_at: now.into(),
    }
}

/// Organization `id`, named Acme.
pub(crate) fn organization(id: Id) -> organizations::Model {
    let now = chrono::Utc::now().fixed_offset();
    organizations::Model {
        id,
        name: "Acme".into(),
        logo: None,
        slug: "acme".into(),
        created_at: now,
        updated_at: now,
        archived_at: None,
        archived_by: None,
    }
}

/// Mock rows for the organization-membership filter, keeping exactly `user_ids`.
pub(crate) fn members(user_ids: &[Id]) -> Vec<BTreeMap<String, Value>> {
    user_ids
        .iter()
        .map(|&user_id| BTreeMap::from([("user_id".to_string(), user_id.into())]))
        .collect()
}

/// How many logged statements check membership, i.e. select from `user_roles`.
///
/// A user load that joins in its roles is not a membership check, so it does not count.
pub(crate) fn membership_statements(log: &[Transaction]) -> usize {
    log.iter()
        .flat_map(Transaction::statements)
        .filter(|statement| is_membership_check(&statement.sql))
        .count()
}

/// Whether `sql` checks membership, i.e. selects from `user_roles`.
pub(crate) fn is_membership_check(sql: &str) -> bool {
    sql.contains(r#"FROM "refactor_platform"."user_roles""#)
}

/// Every statement `db` ran, in order, across its transactions, with its bound values.
pub(crate) fn full_statements(db: DatabaseConnection) -> Vec<Statement> {
    db.into_transaction_log()
        .iter()
        .flat_map(Transaction::statements)
        .cloned()
        .collect()
}

/// The bound values of the first of `statements` starting with `prefix`.
pub(crate) fn values_of<'a>(
    statements: impl IntoIterator<Item = &'a Statement>,
    prefix: &str,
) -> Option<String> {
    statements
        .into_iter()
        .find(|statement| statement.sql.starts_with(prefix))
        .map(|statement| format!("{:?}", statement.values))
}

/// The SQL of every statement `db` ran, in order, across its transactions.
pub(crate) fn statements(db: DatabaseConnection) -> Vec<String> {
    full_statements(db)
        .into_iter()
        .map(|statement| statement.sql)
        .collect()
}

/// The start of every outbox write.
pub(crate) const OUTBOX_WRITE: &str = r#"INSERT INTO "refactor_platform"."email_outbox""#;

/// The start of every cancellation notice write.
pub(crate) const NOTICE_WRITE: &str =
    r#"INSERT INTO "refactor_platform"."coaching_session_cancellations""#;

/// Fails unless each of `needles` is in a statement of `sql` after the one holding the needle
/// before it, so a needle may name a repeated statement.
pub(crate) fn assert_in_order(sql: &[String], needles: &[&str]) {
    needles.iter().fold(0, |from, needle| {
        sql[from..]
            .iter()
            .position(|statement| statement.contains(needle))
            .map(|at| from + at + 1)
            .unwrap_or_else(|| panic!("no {needle} after statement {from}: {sql:?}"))
    });
}

/// One mock server standing in for Tiptap and Resend, recording who each email went to.
pub(crate) struct Mailbox {
    server: ServerGuard,
    sent: Arc<Mutex<Vec<String>>>,
    _mocks: [Mock; 2],
}

impl Mailbox {
    pub(crate) async fn new() -> Self {
        let mut server = mockito::Server::new_async().await;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let seen = sent.clone();
        let resend = server
            .mock("POST", "/emails")
            .match_request(move |request| {
                let to = request
                    .body()
                    .ok()
                    .and_then(|body| serde_json::from_slice::<serde_json::Value>(body).ok())
                    .and_then(|body| body["to"][0].as_str().map(String::from))
                    .unwrap_or_default();
                seen.lock().unwrap().push(to);
                true
            })
            .with_status(200)
            .with_body(r#"{"id":"email_test"}"#)
            .create_async()
            .await;
        let tiptap = server
            .mock("POST", Matcher::Regex("^/api/documents/".to_string()))
            .with_status(200)
            .create_async()
            .await;
        Self {
            server,
            sent,
            _mocks: [resend, tiptap],
        }
    }

    /// A config sending every session and series email, and Tiptap calls, here.
    pub(crate) fn config(&self) -> Config {
        sending_to(&self.server.url())
    }

    /// The `to` address of every email sent so far.
    pub(crate) fn recipients(&self) -> Vec<String> {
        self.sent.lock().unwrap().clone()
    }
}

/// The query result for a move that finds no pending move request on its sessions.
pub(crate) fn no_pending_move_requests() -> Vec<crate::coaching_session_move_requests::Model> {
    Vec::new()
}

/// A user with `email`, for fixtures whose recipients must be told apart.
pub(crate) fn user_with_email(email: &str) -> crate::users::Model {
    let now = chrono::Utc::now();
    crate::users::Model {
        id: Id::new_v4(),
        email: email.to_string(),
        first_name: email.to_string(),
        last_name: "Person".to_string(),
        display_name: None,
        password: None,
        github_username: None,
        github_profile_url: None,
        timezone: "UTC".to_string(),
        default_coaching_session_duration_minutes: 60,
        reschedule_notice_hours: crate::users::DEFAULT_RESCHEDULE_NOTICE_HOURS,
        working_hours_start: crate::working_hours::default_start(),
        working_hours_end: crate::working_hours::default_end(),
        roles: vec![],
        invite_status: None,
        created_at: now.into(),
        updated_at: now.into(),
    }
}
