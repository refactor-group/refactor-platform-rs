use super::actor::Actor;
use super::error::{EntityApiErrorKind, Error};
use super::mutate::{self, UpdateMap};
use axum_login::{AuthnBackend, UserId};
use chrono::{NaiveTime, Utc};
use chrono_tz::Tz;

use entity::users::{check_reschedule_notice_hours, ActiveModel, Column, Entity, Model};
use entity::working_hours::{self, Field, Invalid};
use entity::{roles, user_roles, Id};
use log::*;
use password_auth;
use sea_orm::{
    entity::prelude::*,
    sea_query::{Expr, Func},
    Condition, ConnectionTrait, DatabaseConnection, DatabaseTransaction, ExprTrait,
    IntoActiveModel, RuntimeErr, Set, SqlErr, TransactionTrait,
};
use serde::Deserialize;
use std::num::NonZero;
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::Duration;
use tokio::sync::Semaphore;
use utoipa::{IntoParams, ToSchema};

pub use entity::users::Role;

/// The IANA zone `raw` names, or UTC when it does not parse.
pub fn zone_or_utc(raw: &str) -> Tz {
    raw.parse().unwrap_or(chrono_tz::UTC)
}

/// Postgres index backing the global uniqueness of `users.email`.
const EMAIL_UNIQUE_INDEX: &str = "users_email_key";

/// Postgres CHECK constraints on `users` working hours.
const WORKING_HOURS_ORDER_CHECK: &str = "users_working_hours_order";
const WORKING_HOURS_START_STEP_CHECK: &str = "users_working_hours_start_step";
const WORKING_HOURS_END_STEP_CHECK: &str = "users_working_hours_end_step";

/// Inserts `user_model` with `password_hash`, made by [`generate_hash`], as its password;
/// `user_model.password` is ignored.
pub async fn create(
    db: &impl ConnectionTrait,
    user_model: Model,
    password_hash: Option<String>,
) -> Result<Model, Error> {
    debug!("New User Relationship Model to be inserted: {user_model:?}");

    let now = Utc::now();
    let user_active_model: ActiveModel = ActiveModel {
        email: Set(user_model.email),
        first_name: Set(user_model.first_name),
        last_name: Set(user_model.last_name),
        display_name: Set(user_model.display_name),
        password: Set(password_hash),
        github_username: Set(user_model.github_username),
        github_profile_url: Set(user_model.github_profile_url),
        timezone: Set(user_model.timezone),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
        ..Default::default()
    };

    let mut created_user = user_active_model
        .insert(db)
        .await
        // `users.email` is globally unique. Surface the collision as a 4xx pointing at
        // the multi-org path instead of letting it bubble up as a bare 500. Matched on
        // the constraint name rather than the message, which is locale and version
        // sensitive, and would also catch unrelated indexes containing "email".
        .map_err(|err| match err.sql_err() {
            Some(SqlErr::UniqueConstraintViolation(constraint))
                if constraint.contains(EMAIL_UNIQUE_INDEX) =>
            {
                Error {
                    source: Some(err),
                    error_kind: EntityApiErrorKind::ValidationError {
                        message:
                            "A user with that email already exists. Add them as an existing member instead."
                                .into(),
                        details: None,
                    },
                }
            }
            _ => Error::from(err),
        })?;

    // Newly created users will not have roles at this point so we will add an empty vec manually
    created_user.roles = Vec::new();
    Ok(created_user)
}

pub async fn create_by_organization(
    db: &impl TransactionTrait<Transaction = DatabaseTransaction>,
    actor: Actor,
    organization_id: Id,
    user_model: Model,
    password_hash: Option<String>,
) -> Result<Model, Error> {
    let txn = db.begin().await?;

    let organization = crate::organization::find_by_id(&txn, organization_id).await?;
    if organization.archived_at.is_some() {
        return Err(Error {
            source: None,
            error_kind: EntityApiErrorKind::OrganizationArchived,
        });
    }

    let mut user = create(&txn, user_model, password_hash).await?;

    // Audits the grant as a side effect, so no separate record call is needed.
    let role =
        crate::user_role::create(&txn, actor, user.id, organization_id, roles::Role::User).await?;

    user.roles = vec![role];

    txn.commit().await?;

    Ok(user)
}

pub async fn find_by_email(db: &impl ConnectionTrait, email: &str) -> Result<Option<Model>, Error> {
    let results = Entity::find()
        .filter(Column::Email.eq(email))
        .find_with_related(user_roles::Entity)
        .all(db)
        .await?;
    match results.into_iter().next() {
        Some((mut user, roles)) => {
            user.roles = roles;
            Ok(Some(user))
        }
        None => Ok(None),
    }
}

/// Finds a user by email, case-insensitively, with their roles hydrated.
///
/// Distinct from [`find_by_email`], which stays exact-match because login depends
/// on it. Returns `None` in the `Ok` variant when no user matches.
pub async fn find_by_email_ci(
    db: &impl ConnectionTrait,
    email: &str,
) -> Result<Option<Model>, Error> {
    let results = Entity::find()
        .filter(Expr::expr(Func::lower(Expr::col(Column::Email))).eq(Func::lower(email)))
        .find_with_related(user_roles::Entity)
        .all(db)
        .await?;

    Ok(results.into_iter().next().map(|(mut user, roles)| {
        user.roles = roles;
        user
    }))
}

/// Drops every role that belongs to another organization, keeping global roles.
///
/// `Model::roles` is serialized to API clients, so an unscoped listing would tell
/// one organization's admin which other organizations each member belongs to.
pub fn scope_roles_to_organization(user: &mut Model, organization_id: Id) {
    user.roles
        .retain(|role| role.organization_id.is_none_or(|id| id == organization_id));
}

pub async fn find_by_id(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    let results = Entity::find_by_id(id)
        .find_with_related(user_roles::Entity)
        .all(db)
        .await?;

    match results.into_iter().next() {
        Some((mut user, roles)) => {
            user.roles = roles;
            Ok(user)
        }
        None => Err(Error {
            source: None,
            error_kind: EntityApiErrorKind::RecordNotFound,
        }),
    }
}

/// `find_by_id` without hydrating roles.
///
/// The join costs a row per role and is wasted on callers that only need the person:
/// their name, email, and timezone. Returning an empty `roles` is safe for those and
/// wrong for anyone making an authorization decision, so reach for `find_by_id` there.
pub async fn find_by_id_without_roles(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    Entity::find_by_id(id).one(db).await?.ok_or(Error {
        source: None,
        error_kind: EntityApiErrorKind::RecordNotFound,
    })
}

/// `find_by_id` holding an exclusive lock on the row until the transaction ends.
///
/// Membership changes and account deletion both read a user's set of roles and
/// then act on it, but neither sees the other's uncommitted rows. Contending on
/// the one row they share serializes them.
///
/// Unlike `find_by_id`, the returned model has no roles hydrated: Postgres
/// refuses to lock the nullable side of the join that would fetch them.
///
/// Callers must run inside a transaction for the lock to outlive this call.
pub async fn find_by_id_for_update(db: &impl ConnectionTrait, id: Id) -> Result<Model, Error> {
    crate::query::find_by_id_for_update::<Entity>(db, id).await
}

pub async fn find_by_organization(
    db: &DatabaseConnection,
    organization_id: Id,
) -> Result<Vec<Model>, Error> {
    let results = Entity::find()
        .find_with_related(user_roles::Entity)
        .all(db)
        .await?;

    Ok(results
        .into_iter()
        .filter_map(|(mut user, roles)| {
            roles
                .iter()
                .any(|role| role.organization_id == Some(organization_id))
                .then(|| {
                    user.roles = roles;
                    scope_roles_to_organization(&mut user, organization_id);
                    user
                })
        })
        .collect())
}

/// Checks if a user has admin privileges for an organization.
///
/// Returns `true` if the user is:
/// - A SuperAdmin (has `SuperAdmin` role with `organization_id = NULL`), OR
/// - An Admin for the specific organization (has `Admin` role for the given organization)
///
/// This function encapsulates the SeaORM query logic for role checking,
/// keeping database-specific implementation details out of the domain layer.
pub async fn has_admin_access(
    db: &impl ConnectionTrait,
    user_id: Id,
    organization_id: Id,
) -> Result<bool, Error> {
    let admin_role = user_roles::Entity::find()
        .filter(user_roles::Column::UserId.eq(user_id))
        .filter(
            Condition::any()
                // SuperAdmin with organization_id = NULL
                .add(
                    Condition::all()
                        .add(user_roles::Column::Role.eq(Role::SuperAdmin))
                        .add(user_roles::Column::OrganizationId.is_null()),
                )
                // Admin for this specific organization
                .add(
                    Condition::all()
                        .add(user_roles::Column::Role.eq(Role::Admin))
                        .add(user_roles::Column::OrganizationId.eq(organization_id)),
                ),
        )
        .one(db)
        .await?;

    Ok(admin_role.is_some())
}

/// Finds all users matching the given IDs, including their associated roles.
pub async fn find_by_ids(db: &impl ConnectionTrait, ids: &[Id]) -> Result<Vec<Model>, Error> {
    let results = Entity::find()
        .filter(Column::Id.is_in(ids.to_vec()))
        .find_with_related(user_roles::Entity)
        .all(db)
        .await?;

    Ok(results
        .into_iter()
        .map(|(mut user, roles)| {
            user.roles = roles;
            user
        })
        .collect())
}

/// Working hours parsed from a request, `None` where the field was not sent.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WorkingHoursPatch {
    pub start: Option<NaiveTime>,
    pub end: Option<NaiveTime>,
}

/// Parses optional `"HH:MM"` working hours; the start is checked first.
pub fn parse_working_hours(
    start: Option<&str>,
    end: Option<&str>,
) -> Result<WorkingHoursPatch, Error> {
    Ok(WorkingHoursPatch {
        start: start
            .map(|value| working_hours::parse(Field::Start, value))
            .transpose()?,
        end: end
            .map(|value| working_hours::parse(Field::End, value))
            .transpose()?,
    })
}

/// Checks the update map's working hours, filling a missing one from `existing`.
///
/// A map that sets neither passes, since the stored pair is already in order.
pub fn validate_working_hours_in_update_map(
    update_map: &UpdateMap,
    existing: &Model,
) -> Result<(), Error> {
    let start = working_hours_in_update_map(update_map, Field::Start)?;
    let end = working_hours_in_update_map(update_map, Field::End)?;
    if start.is_none() && end.is_none() {
        return Ok(());
    }
    working_hours::check_order(
        start.unwrap_or(existing.working_hours_start),
        end.unwrap_or(existing.working_hours_end),
    )
    .map_err(Error::from)
}

/// Refuses an update-map `reschedule_notice_hours` outside the notice a coach may ask for.
pub fn validate_reschedule_notice_in_update_map(update_map: &UpdateMap) -> Result<(), Error> {
    update_map
        .check_small_int("reschedule_notice_hours", check_reschedule_notice_hours)
        .map(|_| ())
}

/// The update map's time for `field`; any non-time value is rejected.
fn working_hours_in_update_map(
    update_map: &UpdateMap,
    field: Field,
) -> Result<Option<NaiveTime>, Error> {
    match update_map.get_value(&field.to_string()) {
        None => Ok(None),
        Some(Value::ChronoTime(Some(time))) => Ok(Some(*time)),
        Some(_) => Err(Error::from(Invalid::NotOnStep(field))),
    }
}

/// Writes `update_map` onto `existing`, surfacing a working-hours CHECK violation as invalid input.
///
/// Two concurrent single-field updates can each pass the pair check and still
/// break the order together; the database constraint is the last word.
pub async fn update_fields(
    db: &impl ConnectionTrait,
    existing: Model,
    update_map: UpdateMap,
) -> Result<Model, Error> {
    let active_model = existing.into_active_model();
    mutate::update::<ActiveModel, Column>(db, active_model, update_map)
        .await
        .map_err(
            |err| match err.source.as_ref().and_then(violated_working_hours_check) {
                Some(invalid) => Error {
                    error_kind: EntityApiErrorKind::WorkingHours(invalid),
                    ..err
                },
                None => err,
            },
        )
}

/// The working-hours rule a failed write broke, matched on the constraint name.
fn violated_working_hours_check(err: &DbErr) -> Option<Invalid> {
    let (DbErr::Exec(RuntimeErr::SqlxError(sqlx_err))
    | DbErr::Query(RuntimeErr::SqlxError(sqlx_err))) = err
    else {
        return None;
    };
    match sqlx_err.as_database_error()?.constraint()? {
        WORKING_HOURS_ORDER_CHECK => Some(Invalid::StartNotBeforeEnd),
        WORKING_HOURS_START_STEP_CHECK => Some(Invalid::NotOnStep(Field::Start)),
        WORKING_HOURS_END_STEP_CHECK => Some(Invalid::NotOnStep(Field::End)),
        _ => None,
    }
}

pub async fn delete(db: &impl ConnectionTrait, user_id: Id) -> Result<(), Error> {
    Entity::delete_by_id(user_id).exec(db).await?;
    Ok(())
}

/// A hash of "decoy" with `generate_hash`'s argon2 cost, checked when there is no real hash.
const DECOY_HASH: &str =
    "$argon2id$v=19$m=19456,t=2,p=1$vjyHz1tyRng/mjFS0UKqsQ$DHJDSX0QarfTCmxLkHaXK9ZfJSxQK3r1MS9a47nEcKw";

/// One argon2 run (check or hash) per core at a time; each holds about 19 MiB while it runs.
static ARGON2_SLOTS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(argon2_slot_count())));

/// How many argon2 runs may go at once: one per core.
fn argon2_slot_count() -> usize {
    thread::available_parallelism().map_or(1, NonZero::get)
}

/// The longest a request waits for an argon2 slot before it is refused as busy.
const ARGON2_SLOT_WAIT: Duration = Duration::from_secs(5);

/// Runs `argon2` on a blocking thread once a slot is free. `Transient` (a 503) when no slot
/// frees within [`ARGON2_SLOT_WAIT`], so a flood cannot queue requests without end.
async fn in_argon2_slot<T: Send + 'static>(
    argon2: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    let slot = tokio::time::timeout(ARGON2_SLOT_WAIT, Arc::clone(&ARGON2_SLOTS).acquire_owned())
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(Error {
            source: None,
            error_kind: EntityApiErrorKind::Transient,
        })?;
    // The task owns the slot, so a dropped request cannot free it while argon2 still runs.
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        argon2()
    })
    .await
    .map_err(|_| Error {
        source: None,
        error_kind: EntityApiErrorKind::SystemError,
    })
}

/// Checks `password` against `hash`. With no hash it checks the decoy and refuses, so the
/// time taken does not reveal whether an account or password exists. Refused as busy when
/// no argon2 slot frees in time.
pub async fn verify_password(password: &str, hash: Option<&str>) -> Result<(), Error> {
    let (password, checked) = (password.to_owned(), hash.unwrap_or(DECOY_HASH).to_owned());
    let matched =
        in_argon2_slot(move || password_auth::verify_password(password, &checked).is_ok()).await?
            && hash.is_some();
    matched.then_some(()).ok_or(Error {
        source: None,
        error_kind: EntityApiErrorKind::RecordUnauthenticated,
    })
}

/// Hashes `password` for storage. Refused as busy when no argon2 slot frees in time.
pub async fn generate_hash(password: String) -> Result<String, Error> {
    in_argon2_slot(move || password_auth::generate_hash(password)).await
}

#[derive(Debug, Clone)]
pub struct Backend {
    db: Arc<DatabaseConnection>,
}

#[derive(Debug, Clone, ToSchema, IntoParams, Deserialize)]
#[schema(as = domain::user::Credentials)] // OpenAPI schema
pub struct Credentials {
    pub email: String,
    pub password: String,
    pub next: Option<String>,
}

impl Backend {
    pub fn new(db: &Arc<DatabaseConnection>) -> Self {
        Self {
            // Arc is cloned, but the source DatabaseConnection refers to the same instance
            // as the one passed in to new() (see the Arc documentation for more info)
            db: Arc::clone(db),
        }
    }
}

impl AuthnBackend for Backend {
    type User = Model;
    type Credentials = Credentials;
    type Error = Error;

    async fn authenticate(
        &self,
        creds: Self::Credentials,
    ) -> Result<Option<Self::User>, Self::Error> {
        // An unknown email still costs a password check.
        let user = find_by_email(self.db.as_ref(), &creds.email).await?;
        let hash = user.as_ref().and_then(|user| user.password.as_deref());
        verify_password(&creds.password, hash).await?;
        Ok(user)
    }

    async fn get_user(&self, user_id: &UserId<Self>) -> Result<Option<Self::User>, Self::Error> {
        let results = Entity::find_by_id(*user_id)
            .find_with_related(user_roles::Entity)
            .all(self.db.as_ref())
            .await?;
        match results.into_iter().next() {
            Some((mut user, roles)) => {
                user.roles = roles;
                Ok(Some(user))
            }
            None => Ok(None),
        }
    }
}

pub type AuthSession = axum_login::AuthSession<Backend>;

#[cfg(test)]
#[cfg(feature = "mock")]
mod test {
    use super::*;
    use entity::Id;
    use sea_orm::{DatabaseBackend, MockDatabase, Transaction};

    #[tokio::test]
    async fn find_by_email_returns_a_single_record() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let user_email = "test@test.com";
        let _ = find_by_email(&db, user_email).await;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "users"."id" AS "A_id", "users"."email" AS "A_email", "users"."first_name" AS "A_first_name", "users"."last_name" AS "A_last_name", "users"."display_name" AS "A_display_name", "users"."password" AS "A_password", "users"."github_username" AS "A_github_username", "users"."github_profile_url" AS "A_github_profile_url", "users"."timezone" AS "A_timezone", "users"."default_coaching_session_duration_minutes" AS "A_default_coaching_session_duration_minutes", "users"."reschedule_notice_hours" AS "A_reschedule_notice_hours", "users"."working_hours_start" AS "A_working_hours_start", "users"."working_hours_end" AS "A_working_hours_end", "users"."created_at" AS "A_created_at", "users"."updated_at" AS "A_updated_at", "user_roles"."id" AS "B_id", CAST("user_roles"."role" AS "text") AS "B_role", "user_roles"."organization_id" AS "B_organization_id", "user_roles"."user_id" AS "B_user_id", "user_roles"."created_at" AS "B_created_at", "user_roles"."updated_at" AS "B_updated_at" FROM "refactor_platform"."users" LEFT JOIN "refactor_platform"."user_roles" ON "users"."id" = "user_roles"."user_id" WHERE "users"."email" = $1 ORDER BY "users"."id" ASC"#,
                [user_email.into()]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_by_id_returns_a_single_record() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let user_id = Id::new_v4();
        let _ = find_by_id(&db, user_id).await;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "users"."id" AS "A_id", "users"."email" AS "A_email", "users"."first_name" AS "A_first_name", "users"."last_name" AS "A_last_name", "users"."display_name" AS "A_display_name", "users"."password" AS "A_password", "users"."github_username" AS "A_github_username", "users"."github_profile_url" AS "A_github_profile_url", "users"."timezone" AS "A_timezone", "users"."default_coaching_session_duration_minutes" AS "A_default_coaching_session_duration_minutes", "users"."reschedule_notice_hours" AS "A_reschedule_notice_hours", "users"."working_hours_start" AS "A_working_hours_start", "users"."working_hours_end" AS "A_working_hours_end", "users"."created_at" AS "A_created_at", "users"."updated_at" AS "A_updated_at", "user_roles"."id" AS "B_id", CAST("user_roles"."role" AS "text") AS "B_role", "user_roles"."organization_id" AS "B_organization_id", "user_roles"."user_id" AS "B_user_id", "user_roles"."created_at" AS "B_created_at", "user_roles"."updated_at" AS "B_updated_at" FROM "refactor_platform"."users" LEFT JOIN "refactor_platform"."user_roles" ON "users"."id" = "user_roles"."user_id" WHERE "users"."id" = $1 ORDER BY "users"."id" ASC"#,
                [user_id.into()]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn find_by_organization_returns_users_who_are_coaches_or_coachees() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let organization_id = Id::new_v4();
        let _ = find_by_organization(&db, organization_id).await;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"SELECT "users"."id" AS "A_id", "users"."email" AS "A_email", "users"."first_name" AS "A_first_name", "users"."last_name" AS "A_last_name", "users"."display_name" AS "A_display_name", "users"."password" AS "A_password", "users"."github_username" AS "A_github_username", "users"."github_profile_url" AS "A_github_profile_url", "users"."timezone" AS "A_timezone", "users"."default_coaching_session_duration_minutes" AS "A_default_coaching_session_duration_minutes", "users"."reschedule_notice_hours" AS "A_reschedule_notice_hours", "users"."working_hours_start" AS "A_working_hours_start", "users"."working_hours_end" AS "A_working_hours_end", "users"."created_at" AS "A_created_at", "users"."updated_at" AS "A_updated_at", "user_roles"."id" AS "B_id", CAST("user_roles"."role" AS "text") AS "B_role", "user_roles"."organization_id" AS "B_organization_id", "user_roles"."user_id" AS "B_user_id", "user_roles"."created_at" AS "B_created_at", "user_roles"."updated_at" AS "B_updated_at" FROM "refactor_platform"."users" LEFT JOIN "refactor_platform"."user_roles" ON "users"."id" = "user_roles"."user_id" ORDER BY "users"."id" ASC"#,
                []
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn create_by_organization_returns_a_new_user_model() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let user_id = Id::new_v4();
        let organization_id = Id::new_v4();
        let user_role_id = Id::new_v4();
        let actor_user_id = Id::new_v4();

        let user_model = entity::users::Model {
            id: user_id,
            email: "test@test.com".to_owned(),
            first_name: "Test".to_owned(),
            last_name: "User".to_owned(),
            display_name: None,
            password: Some("password123".to_owned()),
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
        };

        let user_role_model = entity::user_roles::Model {
            id: user_role_id,
            user_id,
            organization_id: Some(organization_id),
            role: entity::roles::Role::User,
            created_at: now.into(),
            updated_at: now.into(),
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[test_org(organization_id, false)]])
            .append_query_results([[user_model.clone()]])
            .append_query_results([[user_role_model.clone()]])
            .append_query_results([[test_role_change(
                actor_user_id,
                user_id,
                organization_id,
                entity::roles::Role::User,
            )]])
            .into_connection();

        let user = create_by_organization(
            &db,
            Actor::new(actor_user_id),
            organization_id,
            user_model.clone(),
            None,
        )
        .await?;

        assert_eq!(user.id, user_model.id);
        assert_eq!(user.email, user_model.email);
        assert_eq!(user.first_name, user_model.first_name);
        assert_eq!(user.last_name, user_model.last_name);
        // The returned user should have the role populated
        assert_eq!(user.roles.len(), 1);
        assert_eq!(user.roles[0].role, entity::roles::Role::User);

        Ok(())
    }

    #[tokio::test]
    async fn create_by_organization_returns_error_on_duplicate_email() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let user_id = Id::new_v4();
        let organization_id = Id::new_v4();

        let user_model = entity::users::Model {
            id: user_id,
            email: "test@test.com".to_owned(),
            first_name: "Test".to_owned(),
            last_name: "User".to_owned(),
            display_name: None,
            password: Some("password123".to_owned()),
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
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[test_org(organization_id, false)]])
            .append_query_errors([sea_orm::DbErr::Custom("Duplicate email".to_string())])
            .into_connection();

        let result = create_by_organization(
            &db,
            Actor::new(Id::new_v4()),
            organization_id,
            user_model,
            None,
        )
        .await;
        assert!(result.is_err());

        Ok(())
    }

    /// The audit row `create_by_organization` writes alongside the default role.
    fn test_role_change(
        actor_user_id: Id,
        target_user_id: Id,
        organization_id: Id,
        new_role: entity::roles::Role,
    ) -> entity::user_role_changes::Model {
        entity::user_role_changes::Model {
            id: Id::new_v4(),
            actor_user_id: Some(actor_user_id),
            target_user_id,
            organization_id: Some(organization_id),
            previous_role: None,
            new_role: Some(new_role),
            changed_at: chrono::Utc::now().into(),
        }
    }

    fn test_org(id: Id, archived: bool) -> entity::organizations::Model {
        let now = chrono::Utc::now();
        entity::organizations::Model {
            id,
            name: "Test Org".to_owned(),
            logo: None,
            slug: "test-org".to_owned(),
            created_at: now.into(),
            updated_at: now.into(),
            archived_at: archived.then(|| now.into()),
            archived_by: archived.then(Id::new_v4),
        }
    }

    #[tokio::test]
    async fn create_by_organization_rejects_archived_organization() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let organization_id = Id::new_v4();

        let user_model = entity::users::Model {
            id: Id::new_v4(),
            email: "test@test.com".to_owned(),
            first_name: "Test".to_owned(),
            last_name: "User".to_owned(),
            display_name: None,
            password: Some("password123".to_owned()),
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
        };

        // After begin, the guard issues find_by_id(org) first; archived org
        // returns before any user/role insert.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[test_org(organization_id, true)]])
            .into_connection();

        let result = create_by_organization(
            &db,
            Actor::new(Id::new_v4()),
            organization_id,
            user_model,
            None,
        )
        .await;

        let err = result.expect_err("expected archived-org rejection");
        assert!(matches!(
            err.error_kind,
            EntityApiErrorKind::OrganizationArchived
        ));

        Ok(())
    }

    #[tokio::test]
    async fn delete_deletes_a_user() -> Result<(), Error> {
        let db = MockDatabase::new(DatabaseBackend::Postgres).into_connection();

        let user_id = Id::new_v4();
        let _ = delete(&db, user_id).await;

        assert_eq!(
            db.into_transaction_log(),
            [Transaction::from_sql_and_values(
                DatabaseBackend::Postgres,
                r#"DELETE FROM "refactor_platform"."users" WHERE "users"."id" = $1"#,
                [user_id.into()]
            )]
        );

        Ok(())
    }

    #[tokio::test]
    async fn has_admin_access_returns_true_for_super_admin() -> Result<(), Error> {
        let user_id = Id::new_v4();
        let organization_id = Id::new_v4();
        let role_id = Id::new_v4();
        let now = chrono::Utc::now();

        // Create a SuperAdmin role with NULL organization_id
        let super_admin_role = user_roles::Model {
            id: role_id,
            user_id,
            role: Role::SuperAdmin,
            organization_id: None,
            created_at: now.into(),
            updated_at: now.into(),
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![super_admin_role]])
            .into_connection();

        let result = has_admin_access(&db, user_id, organization_id).await?;

        assert!(
            result,
            "SuperAdmin should have admin access to any organization"
        );

        Ok(())
    }

    #[tokio::test]
    async fn has_admin_access_returns_true_for_organization_admin() -> Result<(), Error> {
        let user_id = Id::new_v4();
        let organization_id = Id::new_v4();
        let role_id = Id::new_v4();
        let now = chrono::Utc::now();

        // Create an Admin role for the specific organization
        let org_admin_role = user_roles::Model {
            id: role_id,
            user_id,
            role: Role::Admin,
            organization_id: Some(organization_id),
            created_at: now.into(),
            updated_at: now.into(),
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![org_admin_role]])
            .into_connection();

        let result = has_admin_access(&db, user_id, organization_id).await?;

        assert!(
            result,
            "Organization Admin should have admin access to their organization"
        );

        Ok(())
    }

    #[tokio::test]
    async fn has_admin_access_returns_false_for_regular_user() -> Result<(), Error> {
        let user_id = Id::new_v4();
        let organization_id = Id::new_v4();

        // Mock returns empty result (no admin roles found)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<user_roles::Model>::new()])
            .into_connection();

        let result = has_admin_access(&db, user_id, organization_id).await?;

        assert!(!result, "Regular users should not have admin access");

        Ok(())
    }

    #[tokio::test]
    async fn has_admin_access_returns_false_for_admin_of_different_organization(
    ) -> Result<(), Error> {
        let user_id = Id::new_v4();
        let organization_id_a = Id::new_v4(); // Organization being queried
        let _organization_id_b = Id::new_v4(); // Organization where user is admin

        // Mock returns empty result (no matching admin role for org A)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<user_roles::Model>::new()])
            .into_connection();

        let result = has_admin_access(&db, user_id, organization_id_a).await?;

        assert!(
            !result,
            "Admin of different organization should not have access"
        );

        Ok(())
    }

    #[tokio::test]
    async fn has_admin_access_returns_false_for_nonexistent_user() -> Result<(), Error> {
        let nonexistent_user_id = Id::new_v4();
        let organization_id = Id::new_v4();

        // Mock returns empty result (user doesn't exist)
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<user_roles::Model>::new()])
            .into_connection();

        let result = has_admin_access(&db, nonexistent_user_id, organization_id).await?;

        assert!(!result, "Nonexistent user should not have admin access");

        Ok(())
    }

    #[tokio::test]
    async fn authenticate_rejects_login_when_password_is_none() -> Result<(), Error> {
        let now = chrono::Utc::now();
        let user = entity::users::Model {
            id: Id::new_v4(),
            email: "test@test.com".to_owned(),
            first_name: "Test".to_owned(),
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
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            // find_by_email uses find_with_related
            .append_query_results::<(entity::users::Model, Option<entity::user_roles::Model>), _, _>(
                vec![vec![(user, None)]],
            )
            .into_connection();

        let backend = Backend::new(&Arc::new(db));
        let creds = Credentials {
            email: "test@test.com".to_string(),
            password: "any_password".to_string(),
            next: None,
        };

        let result = backend.authenticate(creds).await;

        let err = result.unwrap_err();
        assert_eq!(err.error_kind, EntityApiErrorKind::RecordUnauthenticated);

        Ok(())
    }

    #[tokio::test]
    async fn has_admin_access_with_admin_role_for_multiple_organizations() -> Result<(), Error> {
        let user_id = Id::new_v4();
        let organization_id_a = Id::new_v4();
        let organization_id_b = Id::new_v4();
        let role_id = Id::new_v4();
        let now = chrono::Utc::now();

        // Create an Admin role for organization A
        let org_admin_role = user_roles::Model {
            id: role_id,
            user_id,
            role: Role::Admin,
            organization_id: Some(organization_id_a),
            created_at: now.into(),
            updated_at: now.into(),
        };

        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![vec![org_admin_role]])
            .into_connection();

        // Should have access to organization A
        let result_a = has_admin_access(&db, user_id, organization_id_a).await?;
        assert!(result_a, "Should have admin access to organization A");

        // Create new mock for organization B query (no matching role)
        let db_b = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results(vec![Vec::<user_roles::Model>::new()])
            .into_connection();

        // Should NOT have access to organization B
        let result_b = has_admin_access(&db_b, user_id, organization_id_b).await?;
        assert!(!result_b, "Should not have admin access to organization B");

        Ok(())
    }
}

#[cfg(test)]
#[path = "user_working_hours_tests.rs"]
mod working_hours_tests;

#[cfg(test)]
#[path = "user_password_tests.rs"]
mod password_tests;
