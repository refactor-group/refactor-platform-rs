use super::*;
use crate::audit_event::DatabaseRecorder;
use crate::error::DomainErrorKind;
use crate::test_utils::audit_event::MemoryRecorder;
use crate::test_utils::mock::Mailbox;
use crate::working_hours::{Field, Invalid};
use crate::{coaching_relationships, organizations, user_roles, IntoUpdateMap, UpdateMap};
use chrono::NaiveTime;
use sea_orm::{DatabaseBackend, DbErr, MockDatabase, MockExecResult, Value};

fn organization(id: Id) -> organizations::Model {
    let now = chrono::Utc::now();
    organizations::Model {
        id,
        name: "Test Org".to_owned(),
        logo: None,
        slug: "test-org".to_owned(),
        created_at: now.into(),
        updated_at: now.into(),
        archived_at: None,
        archived_by: None,
    }
}

fn user(id: Id) -> users::Model {
    let now = chrono::Utc::now();
    users::Model {
        id,
        email: "member@test.com".to_owned(),
        first_name: "Member".to_owned(),
        last_name: "User".to_owned(),
        display_name: None,
        password: None,
        github_username: None,
        github_profile_url: None,
        timezone: "UTC".to_string(),
        default_coaching_session_duration_minutes: crate::duration::Duration::default_minutes(),
        reschedule_notice_hours: crate::users::DEFAULT_RESCHEDULE_NOTICE_HOURS,
        working_hours_start: crate::working_hours::default_start(),
        working_hours_end: crate::working_hours::default_end(),
        created_at: now.into(),
        updated_at: now.into(),
        roles: vec![],
        invite_status: None,
    }
}

fn user_role_model(user_id: Id, organization_id: Id) -> user_roles::Model {
    let now = chrono::Utc::now();
    user_roles::Model {
        id: Id::new_v4(),
        user_id,
        organization_id: Some(organization_id),
        role: Role::User,
        created_at: now.into(),
        updated_at: now.into(),
    }
}

/// Every statement the mock saw, flattened across transactions.
fn statements(db: sea_orm::DatabaseConnection) -> Vec<String> {
    db.into_transaction_log()
        .iter()
        .flat_map(|transaction| {
            transaction
                .statements()
                .iter()
                .map(|statement| statement.sql.clone())
        })
        .collect()
}

/// Mocks the queries `entity_api::user::create_by_organization` issues,
/// including the role-change audit insert.
fn mock_user_creation(
    db: MockDatabase,
    actor_user_id: Id,
    organization_id: Id,
    new_user: users::Model,
) -> MockDatabase {
    let role = user_role_model(new_user.id, organization_id);
    let audit = role_change(actor_user_id, new_user.id, organization_id);
    db.append_query_results([[organization(organization_id)]])
        .append_query_results([[new_user]])
        .append_query_results([[role]])
        .append_query_results([[audit]])
}

fn role_change(
    actor_user_id: Id,
    target_user_id: Id,
    organization_id: Id,
) -> entity::user_role_changes::Model {
    entity::user_role_changes::Model {
        id: Id::new_v4(),
        actor_user_id: Some(actor_user_id),
        target_user_id,
        organization_id: Some(organization_id),
        previous_role: None,
        new_role: Some(Role::User),
        changed_at: chrono::Utc::now().into(),
    }
}

/// Mocks the lookups `entity_api::coaching_relationship::create` runs before it
/// inserts: the organization, both parties, their memberships, the pair's advisory
/// lock, the duplicate check.
fn mock_relationship_preflight(
    db: MockDatabase,
    organization_id: Id,
    coach: users::Model,
    coachee: users::Model,
) -> MockDatabase {
    let membership = [organization(organization_id)];
    db.append_query_results([[organization(organization_id)]])
        .append_query_results::<(users::Model, Option<user_roles::Model>), _, _>([
            vec![(coach, None)],
            vec![(coachee, None)],
        ])
        .append_query_results([Vec::<user_roles::Model>::new()])
        .append_query_results([membership.clone()])
        .append_query_results([Vec::<user_roles::Model>::new()])
        .append_query_results([membership])
        .append_exec_results([MockExecResult {
            last_insert_id: 0,
            rows_affected: 1,
        }])
        .append_query_results([Vec::<coaching_relationships::Model>::new()])
}

#[tokio::test]
async fn create_in_organization_without_a_coach_commits_the_user_and_role_only() -> Result<(), Error>
{
    let organization_id = Id::new_v4();
    let new_user = user(Id::new_v4());

    let actor_user_id = Id::new_v4();

    let db = mock_user_creation(
        MockDatabase::new(DatabaseBackend::Postgres),
        actor_user_id,
        organization_id,
        new_user.clone(),
    )
    .into_connection();

    let created = create_in_organization(
        &db,
        &Config::default(),
        &MemoryRecorder::default(),
        &user(actor_user_id),
        &organization(organization_id),
        new_user.clone(),
        None,
    )
    .await?;

    assert_eq!(created.id, new_user.id);

    let sql = statements(db);
    assert!(sql.iter().any(|s| s == "COMMIT"), "{sql:?}");
    assert!(!sql.iter().any(|s| s == "ROLLBACK"), "{sql:?}");
    assert!(
        !sql.iter()
            .any(|s| s.contains("INSERT") && s.contains("coaching_relationships")),
        "no coach was requested, so no relationship may be inserted: {sql:?}"
    );

    Ok(())
}

/// The default role a new member gets is still a grant, so it is audited, and the
/// audit row has to land before the commit.
#[tokio::test]
async fn create_in_organization_audits_the_default_role_inside_the_transaction() -> Result<(), Error>
{
    let organization_id = Id::new_v4();
    let new_user = user(Id::new_v4());
    let actor_user_id = Id::new_v4();

    let db = mock_user_creation(
        MockDatabase::new(DatabaseBackend::Postgres),
        actor_user_id,
        organization_id,
        new_user.clone(),
    )
    .into_connection();

    create_in_organization(
        &db,
        &Config::default(),
        &MemoryRecorder::default(),
        &user(actor_user_id),
        &organization(organization_id),
        new_user.clone(),
        None,
    )
    .await?;

    let statements: Vec<sea_orm::Statement> = db
        .into_transaction_log()
        .iter()
        .flat_map(|transaction| transaction.statements().to_vec())
        .collect();

    let audits: Vec<&sea_orm::Statement> = statements
        .iter()
        .filter(|statement| {
            statement.sql.contains("INSERT") && statement.sql.contains("user_role_changes")
        })
        .collect();
    assert_eq!(audits.len(), 1, "exactly one audit row per created member");

    let index = statements
        .iter()
        .position(|statement| std::ptr::eq(statement, audits[0]))
        .expect("the audit insert must be in the log");
    let commit = statements
        .iter()
        .position(|statement| statement.sql == "COMMIT")
        .expect("the creation must commit");
    assert!(index < commit, "the audit row must precede the commit");

    let values = audits[0]
        .values
        .as_ref()
        .map(|values| values.0.clone())
        .unwrap_or_default();
    assert!(values.contains(&sea_orm::Value::Uuid(Some(actor_user_id))));
    assert!(values.contains(&sea_orm::Value::Uuid(Some(new_user.id))));
    // A first grant of the default role: no previous role.
    assert!(values.contains(&sea_orm::Value::String(None)));
    assert!(values.contains(&sea_orm::Value::String(Some(Role::User.to_string()))));

    Ok(())
}

/// The welcome email is written under the outbox's lock, then its link stored, after the
/// user, its role change and the audit event, before COMMIT, and no provider is called.
#[tokio::test]
async fn create_in_organization_writes_the_email_then_its_setup_link_after_the_audit_event(
) -> Result<(), Error> {
    let organization_id = Id::new_v4();
    let new_user = user(Id::new_v4());
    let actor_user_id = Id::new_v4();
    let token = magic_link_tokens::Model {
        id: Id::new_v4(),
        user_id: new_user.id,
        token_hash: String::new(),
        expires_at: chrono::Utc::now().into(),
        created_at: chrono::Utc::now().into(),
        purpose: crate::token_purpose::TokenPurpose::Setup,
    };
    let event = entity::audit_events::Model {
        id: Id::new_v4(),
        organization_id,
        actor_user_id: Some(actor_user_id),
        action: "member_added".to_owned(),
        subject_type: "user".to_owned(),
        subject_id: new_user.id,
        details: serde_json::json!({}),
        occurred_at: chrono::Utc::now().into(),
        prev_hash: None,
        hash: String::new(),
    };

    // the audit event's lock, chain read and insert; the outbox's lock, supersede and insert;
    // then the old link's delete and the new link's insert
    let db = mock_user_creation(
        MockDatabase::new(DatabaseBackend::Postgres),
        actor_user_id,
        organization_id,
        new_user.clone(),
    )
    .append_exec_results([exec_result()])
    .append_query_results([Vec::<entity::audit_events::Model>::new()])
    .append_query_results([[event]])
    .append_exec_results((0..5).map(|_| exec_result()))
    .append_query_results([[token]])
    .into_connection();
    let mailbox = Mailbox::new().await;

    // checked after the order, since a write out of order trips the mock's results
    let outcome = create_in_organization(
        &db,
        &mailbox.config(),
        &DatabaseRecorder,
        &user(actor_user_id),
        &organization(organization_id),
        new_user,
        None,
    )
    .await;

    assert!(mailbox.recipients().is_empty(), "no provider is called");
    let sql = statements(db);
    let at = |needle: &str| {
        sql.iter()
            .position(|statement| statement.contains(needle))
            .unwrap_or_else(|| panic!("no {needle}: {sql:?}"))
    };
    let begin = at("BEGIN");
    let created = at(r#"INSERT INTO "refactor_platform"."users""#);
    let role_change = at(r#"INSERT INTO "refactor_platform"."user_role_changes""#);
    let audit = at(r#"INSERT INTO "refactor_platform"."audit_events""#);
    // the audit event takes the same kind of lock first
    let outbox_lock = sql
        .iter()
        .rposition(|statement| statement.contains("pg_advisory_xact_lock($1, $2)"))
        .expect("the outbox locks its conversation");
    let write = at(r#"INSERT INTO "refactor_platform"."email_outbox""#);
    let old_link = at(r#"DELETE FROM "refactor_platform"."magic_link_tokens""#);
    let link = at(r#"INSERT INTO "refactor_platform"."magic_link_tokens""#);
    let commit = at("COMMIT");
    assert!(
        begin < created
            && created < role_change
            && role_change < audit
            && audit < outbox_lock
            && outbox_lock < write
            && write < old_link
            && old_link < link
            && link < commit,
        "{sql:?}"
    );

    outcome.map(drop)
}

fn exec_result() -> MockExecResult {
    MockExecResult {
        last_insert_id: 0,
        rows_affected: 1,
    }
}

/// The assertion the whole atomic-add change rests on: if the relationship
/// insert fails, nothing commits, so the caller never reaches the invite email.
#[tokio::test]
async fn create_in_organization_rolls_back_when_the_relationship_insert_fails() {
    let organization_id = Id::new_v4();
    let new_user = user(Id::new_v4());
    let coach = user(Id::new_v4());
    let actor_user_id = Id::new_v4();

    let db = mock_relationship_preflight(
        mock_user_creation(
            MockDatabase::new(DatabaseBackend::Postgres),
            actor_user_id,
            organization_id,
            new_user.clone(),
        ),
        organization_id,
        coach.clone(),
        new_user.clone(),
    )
    .append_query_errors([DbErr::Custom("relationship insert failed".to_owned())])
    .into_connection();

    create_in_organization(
        &db,
        &Config::default(),
        &MemoryRecorder::default(),
        &user(actor_user_id),
        &organization(organization_id),
        new_user,
        Some(InviteeRelationship {
            with_user_id: coach.id,
            kind: crate::coaching_relationship_kind::Kind::Coaching,
            role: None,
        }),
    )
    .await
    .expect_err("expected the failed relationship insert to fail the whole call");

    let sql = statements(db);
    assert!(
        sql.iter()
            .any(|s| s.contains("INSERT") && s.contains("coaching_relationships")),
        "the failure must be the relationship insert, not an earlier lookup: {sql:?}"
    );
    assert!(
        sql.iter().any(|s| s == "ROLLBACK"),
        "the transaction must roll back: {sql:?}"
    );
    assert!(
        !sql.iter().any(|s| s == "COMMIT"),
        "nothing may commit, or the user would be invited without their coach: {sql:?}"
    );
}

#[tokio::test]
async fn create_in_organization_commits_the_user_and_the_relationship_together() -> Result<(), Error>
{
    let organization_id = Id::new_v4();
    let new_user = user(Id::new_v4());
    let coach = user(Id::new_v4());
    let now = chrono::Utc::now();
    let actor_user_id = Id::new_v4();

    let db = mock_relationship_preflight(
        mock_user_creation(
            MockDatabase::new(DatabaseBackend::Postgres),
            actor_user_id,
            organization_id,
            new_user.clone(),
        ),
        organization_id,
        coach.clone(),
        new_user.clone(),
    )
    .append_query_results([[coaching_relationships::Model {
        id: Id::new_v4(),
        organization_id,
        coach_id: coach.id,
        coachee_id: new_user.id,
        kind: crate::coaching_relationship_kind::Kind::Coaching,
        slug: "member-member".to_owned(),
        created_at: now.into(),
        updated_at: now.into(),
    }]])
    .into_connection();

    create_in_organization(
        &db,
        &Config::default(),
        &MemoryRecorder::default(),
        &user(actor_user_id),
        &organization(organization_id),
        new_user,
        Some(InviteeRelationship {
            with_user_id: coach.id,
            kind: crate::coaching_relationship_kind::Kind::Coaching,
            role: None,
        }),
    )
    .await?;

    let sql = statements(db);
    let commits = sql.iter().filter(|s| s.as_str() == "COMMIT").count();
    assert_eq!(commits, 1, "{sql:?}");
    assert!(!sql.iter().any(|s| s == "ROLLBACK"), "{sql:?}");
    assert!(
        sql.iter()
            .any(|s| s.contains("INSERT") && s.contains("coaching_relationships")),
        "{sql:?}"
    );

    Ok(())
}

fn time(hour: u32, minute: u32) -> NaiveTime {
    NaiveTime::from_hms_opt(hour, minute, 0).expect("valid test time")
}

/// An update map handed straight to `update`.
struct Changes(UpdateMap);

impl IntoUpdateMap for Changes {
    fn into_update_map(self) -> UpdateMap {
        self.0
    }
}

fn working_hours_start(start: NaiveTime) -> Changes {
    let mut map = UpdateMap::new();
    map.insert(
        "working_hours_start".to_string(),
        Some(Value::ChronoTime(Some(start))),
    );
    Changes(map)
}

/// A mock that answers `find_by_id` with `stored`, which works 08:00 to 17:30.
fn mock_stored_user(stored: &users::Model) -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results::<(users::Model, Option<user_roles::Model>), _, _>([vec![(
            stored.clone(),
            None,
        )]])
}

#[tokio::test]
async fn update_rejects_a_start_after_the_stored_end_without_writing() {
    let stored = user(Id::new_v4());
    let db = mock_stored_user(&stored).into_connection();

    let err = update(&db, stored.id, working_hours_start(time(18, 0)))
        .await
        .expect_err("18:00 is after the stored 17:30 end");

    assert_eq!(
        err.error_kind,
        DomainErrorKind::Validation(
            "working_hours_start must be before working_hours_end".to_string()
        )
    );
    let sql = statements(db);
    assert!(!sql.iter().any(|s| s.starts_with("UPDATE")), "{sql:?}");
}

#[tokio::test]
async fn update_writes_a_start_before_the_stored_end() -> Result<(), Error> {
    let stored = user(Id::new_v4());
    let updated = users::Model {
        working_hours_start: time(9, 30),
        ..stored.clone()
    };
    let db = mock_stored_user(&stored)
        .append_query_results([[updated]])
        .into_connection();

    let result = update(&db, stored.id, working_hours_start(time(9, 30))).await?;
    assert_eq!(result.working_hours_start, time(9, 30));

    let sql = statements(db);
    let update_sql = sql
        .iter()
        .find(|s| s.starts_with("UPDATE"))
        .expect("an UPDATE is issued");
    let set_clause = update_sql
        .split_once(" SET ")
        .and_then(|(_, rest)| rest.split_once(" WHERE "))
        .map(|(set, _)| set)
        .expect("the UPDATE has a SET clause");
    assert!(
        set_clause.contains("\"working_hours_start\""),
        "{update_sql}"
    );

    Ok(())
}

#[test]
fn working_hours_entity_error_converts_to_a_validation_error() {
    let err = Error::from(EntityApiError {
        source: None,
        error_kind: EntityApiErrorKind::WorkingHours(Invalid::NotOnStep(Field::End)),
    });

    assert_eq!(
        err.error_kind,
        DomainErrorKind::Validation(
            "working_hours_end must be HH:MM on a 30-minute step".to_string()
        )
    );
}
