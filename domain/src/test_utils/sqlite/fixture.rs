//! The relationship access matrix's fixture (section 2 of
//! `docs/test-plans/relationship_access_manual_testing.md`), seeded into SQLite.
//!
//! S4 and S5 are left out of the shared fixture: tests seed them with
//! [`seed_content_free_session`], so no list row includes them.

use std::collections::BTreeMap;
use tokio::sync::OnceCell;

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeDelta, Utc};
use entity::coaching_relationship_kind::Kind;
use entity::coaching_relationships::{Permit, PermitRule};
use entity::meeting_provider::Provider;
use entity::meeting_recording::MeetingRecordingStatus;
use entity::roles::Role;
use entity::status::Status;
use entity::transcript_analysis::Status as AnalysisStatus;
use entity::transcript_participant::MatchSource;
use entity::transcript_suggestion::Status as SuggestionStatus;
use entity::transcript_suggestion_target::Target;
use entity::transcription::TranscriptionStatus;
use entity::{
    actions, actions_users, coaching_relationships, coaching_session_images,
    coaching_session_move_requests, coaching_session_requests, coaching_session_series,
    coaching_sessions, coaching_sessions_goals, goals, meeting_recording, oauth_connections,
    organizations, transcript_analysis, transcript_participant, transcript_segment,
    transcript_suggestion, transcription, user_role_changes, user_roles, users, Id,
};
use entity_api::coaching_session_pending_reschedule::{self, Schedule};
use entity_api::request::Table;
use entity_api::user::generate_hash;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Unchanged, ColumnTrait, ConnectionTrait, DatabaseConnection,
    EntityTrait, PrimaryKeyTrait, QueryFilter, Set, Value,
};
use service::config::Config;

use crate::action::ActionWithAssignees;
use crate::coaching_session::SessionDate;
use crate::duration::Duration;
use crate::test_utils::audit_event::MemoryRecorder;
use crate::transcript_suggestion::ActionProposal;

use super::{
    coach_of, read_back, relationship_of, seed_action, seed_agreement, seed_membership,
    seed_organization, seed_role, seed_topic, seed_user, seed_user_as,
};

/// The password every fixture person logs in with.
pub const PASSWORD: &str = "kumquat-password";

/// The search rows look for this word, which every seeded body and title holds.
const SEARCH_WORD: &str = "kumquat";

/// `label` followed by the search word, the body every fixture row carries.
fn searchable(label: &str) -> String {
    format!("{label} {SEARCH_WORD}")
}

/// IMG1's stored bytes: a PNG signature.
pub const IMG1_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n";

/// IMG1's content type.
pub const IMG1_CONTENT_TYPE: &str = "image/png";

/// The matrix's cast, by fixture name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Caller {
    Coach,
    Coachee,
    OtherCoach,
    Member,
    Admin,
    Outsider,
    Super,
    Removed,
}

impl Caller {
    pub const ALL: [Caller; 8] = [
        Caller::Coach,
        Caller::Coachee,
        Caller::OtherCoach,
        Caller::Member,
        Caller::Admin,
        Caller::Outsider,
        Caller::Super,
        Caller::Removed,
    ];

    /// The login email, for example `other_coach@access.test`.
    pub fn email(self) -> String {
        let name = match self {
            Caller::Coach => "coach",
            Caller::Coachee => "coachee",
            Caller::OtherCoach => "other_coach",
            Caller::Member => "member",
            Caller::Admin => "admin",
            Caller::Outsider => "outsider",
            Caller::Super => "super",
            Caller::Removed => "removed",
        };
        format!("{name}@access.test")
    }
}

/// Ids of every seeded row, named as in the matrix.
pub struct Fixture {
    pub users: BTreeMap<Caller, Id>,
    pub o1: Id,
    pub o2: Id,
    pub r1: Id,
    pub r2: Id,
    pub r3: Id,
    pub s1: Id,
    pub s2: Id,
    pub s3: Id,
    pub sr1: Id,
    pub sr1_sessions: [Id; 2],
    pub sr3: Id,
    pub sr3_sessions: [Id; 2],
    pub a1: Id,
    pub a2: Id,
    pub a3: Id,
    pub a4: Id,
    pub a5: Id,
    pub a6: Id,
    pub a7: Id,
    pub g1: Id,
    pub g2: Id,
    pub ag1: Id,
    pub t1: Id,
    pub t2: Id,
    pub img1: Id,
    /// Where IMG1's bytes live in the object store; the store itself is the caller's.
    pub img1_storage_key: String,
    pub tr1: Id,
    /// The completed transcription of S3 that SG3 comes from; the matrix leaves it unnamed.
    pub tr3: Id,
    pub sg1: Id,
    pub sg2: Id,
    pub sg3: Id,
}

impl Fixture {
    /// The caller's user id.
    pub fn user(&self, caller: Caller) -> Id {
        self.users[&caller]
    }
}

/// Seeds the whole cast and its rows. Every session is in the future and already
/// hydrated, with a collaboration document; first-read hydration needs Postgres.
pub async fn seed_fixture(db: &DatabaseConnection) -> Fixture {
    let (o1, o2) = (seed_organization(db).await, seed_organization(db).await);

    let mut users = BTreeMap::new();
    for caller in Caller::ALL {
        users.insert(caller, seed_person(db, caller).await);
    }
    let id = |caller: Caller| users[&caller];

    for (caller, role, organization_id) in [
        (Caller::Coach, Role::User, Some(o1)),
        (Caller::Coachee, Role::User, Some(o1)),
        (Caller::OtherCoach, Role::User, Some(o1)),
        (Caller::Member, Role::User, Some(o1)),
        (Caller::Admin, Role::Admin, Some(o1)),
        (Caller::Outsider, Role::User, Some(o2)),
        (Caller::Super, Role::SuperAdmin, None),
    ] {
        seed_role(db, id(caller), role, organization_id).await;
    }

    let r1 = seed_relationship(db, o1, id(Caller::Coach), id(Caller::Coachee)).await;
    let r2 = seed_relationship(db, o1, id(Caller::OtherCoach), id(Caller::Coachee)).await;
    let r3 = seed_relationship(db, o1, id(Caller::Coach), id(Caller::Removed)).await;

    let soon = on_the_minute(Utc::now() + TimeDelta::days(3));
    let s1 = seed_session(db, r1, None, soon).await;
    let s2 = seed_session(db, r2, None, soon).await;
    let s3 = seed_session(db, r3, None, soon).await;
    let (sr1, sr1_sessions) = seed_series(db, r1, id(Caller::Coach)).await;
    let (sr3, sr3_sessions) = seed_series(db, r3, id(Caller::Coach)).await;

    let g1 = seed_goal(db, r1, s1, id(Caller::Coach)).await;
    let g2 = seed_goal(db, r2, s2, id(Caller::OtherCoach)).await;

    let coach = id(Caller::Coach);
    let other_coach = id(Caller::OtherCoach);
    let a1 = seed_assigned_action(db, s1, coach, Some(coach)).await;
    let a2 = seed_assigned_action(db, s1, coach, Some(id(Caller::Coachee))).await;
    let a3 = seed_assigned_action(db, s1, coach, None).await;
    let a4 = seed_assigned_action(db, s2, other_coach, Some(other_coach)).await;
    let a5 = seed_assigned_action(db, s2, other_coach, Some(id(Caller::Coachee))).await;
    let a6 = seed_assigned_action(db, s3, coach, Some(id(Caller::Removed))).await;
    let a7 = seed_assigned_action(db, s3, coach, None).await;

    let ag1 = seed_agreement(db, s1, coach, &searchable("Agreement")).await;
    let t1 = seed_topic(db, s1, coach, &searchable("Topic"), 0, false).await;
    let t2 = seed_topic(db, s1, id(Caller::Coachee), &searchable("Topic"), 1, false).await;
    let (img1, img1_storage_key) = seed_image(db, s1, coach).await;

    let tr1 = seed_transcript(db, s1, coach, id(Caller::Coachee)).await;
    let tr3 = seed_transcript(db, s3, coach, id(Caller::Removed)).await;
    let suggest = |transcript: &Transcript, session_id, assignee| {
        let plan = format!("Send the {SEARCH_WORD} plan");
        let proposal = proposal(session_id, &plan, vec![assignee], None, None);
        seed_suggestion(
            db,
            transcript.analysis,
            transcript.coachee_segment,
            proposal,
            None,
        )
    };
    let sg1 = suggest(&tr1, s1, coach).await;
    let sg2 = suggest(&tr1, s1, id(Caller::Coachee)).await;
    let sg3 = suggest(&tr3, s3, id(Caller::Removed)).await;

    Fixture {
        users,
        o1,
        o2,
        r1,
        r2,
        r3,
        s1,
        s2,
        s3,
        sr1,
        sr1_sessions,
        sr3,
        sr3_sessions,
        a1,
        a2,
        a3,
        a4,
        a5,
        a6,
        a7,
        g1,
        g2,
        ag1,
        t1,
        t2,
        img1,
        img1_storage_key,
        tr1: tr1.transcription,
        tr3: tr3.transcription,
        sg1,
        sg2,
        sg3,
    }
}

/// A future session with no actions or agreements, like the matrix's S4 (in R1) and
/// S5 (in R3). Seed it per test so list rows never see it.
pub async fn seed_content_free_session(db: &DatabaseConnection, relationship_id: Id) -> Id {
    seed_session(
        db,
        relationship_id,
        None,
        on_the_minute(Utc::now() + TimeDelta::days(4)),
    )
    .await
}

/// A session of `relationship_id` starting `after` from now, on the minute as every stored
/// start is, with no actions or agreements. Seed it per test so list rows never see it.
pub async fn seed_session_starting_in(
    db: &DatabaseConnection,
    relationship_id: Id,
    after: TimeDelta,
) -> Id {
    seed_session(db, relationship_id, None, on_the_minute(Utc::now() + after)).await
}

/// A session starting `after` from now, on the minute, in a new coaching relationship of two
/// new members of a new organization; the relationship and the session.
pub async fn seed_members_session_starting_in(
    db: &DatabaseConnection,
    after: TimeDelta,
) -> (coaching_relationships::Model, Id) {
    let coachee = seed_user(db).await;
    seed_coachees_session_starting_in(db, coachee, after).await
}

/// [`seed_members_session_starting_in`] for `coachee`, who becomes a member of the new
/// organization with a new coach.
pub async fn seed_coachees_session_starting_in(
    db: &DatabaseConnection,
    coachee: Id,
    after: TimeDelta,
) -> (coaching_relationships::Model, Id) {
    let organization_id = seed_organization(db).await;
    let coach = seed_user(db).await;
    let relationship_id = member_relationship(db, organization_id, coach, coachee).await;
    let session_id = seed_session_starting_in(db, relationship_id, after).await;
    (relationship_of(db, session_id).await, session_id)
}

/// A session of `relationship_id` as a series creates or reschedules it: never opened, so it
/// has no shared document yet. Seed it per test so list rows never see it.
pub async fn seed_unopened_session(db: &DatabaseConnection, relationship_id: Id) -> Id {
    let id = seed_content_free_session(db, relationship_id).await;
    coaching_sessions::ActiveModel {
        id: Set(id),
        collab_document_name: Set(None),
        hydrated_at: Set(None),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("the session is unopened");
    id
}

/// A relationship in `organization_id` with one session holding an action assigned to the
/// coach, one to the coachee and one to nobody. Seed it per test so list rows never see it.
pub async fn seed_relationship_with_actions(
    db: &DatabaseConnection,
    organization_id: Id,
    coach: Id,
    coachee: Id,
) -> (Id, [Id; 3]) {
    let relationship = seed_relationship(db, organization_id, coach, coachee).await;
    let session = seed_content_free_session(db, relationship).await;
    let actions = [
        seed_assigned_action(db, session, coach, Some(coach)).await,
        seed_assigned_action(db, session, coach, Some(coachee)).await,
        seed_assigned_action(db, session, coach, None).await,
    ];
    (relationship, actions)
}

/// An action in a new session of `relationship_id`, written by its coach and assigned to each of
/// `assignees`. Seed it per test so list rows never see it.
pub async fn seed_action_assigned_to(
    db: &DatabaseConnection,
    relationship_id: Id,
    assignees: &[Id],
) -> Id {
    let session = seed_content_free_session(db, relationship_id).await;
    let author = coach_of(db, relationship_id).await;
    let id = seed_action(db, session, author, &searchable("Action")).await;
    for &user_id in assignees {
        assign(db, id, user_id).await;
    }
    id
}

/// Drops every role `user_id` holds in `organization_id`, with no audit row.
pub async fn remove_roles(db: &DatabaseConnection, user_id: Id, organization_id: Id) {
    user_roles::Entity::delete_many()
        .filter(user_roles::Column::UserId.eq(user_id))
        .filter(user_roles::Column::OrganizationId.eq(organization_id))
        .exec(db)
        .await
        .expect("the roles are removed");
}

/// Replaces every role `user_id` holds in `organization_id` with `role`, with no audit row.
pub async fn set_role(db: &DatabaseConnection, user_id: Id, role: Role, organization_id: Id) {
    remove_roles(db, user_id, organization_id).await;
    seed_role(db, user_id, role, Some(organization_id)).await;
}

/// Replaces `user_id`'s roles in `organization_id` with a SuperAdmin role scoped to it. The
/// model refuses to save such a row, so it is inserted directly, as older data may hold one.
pub async fn set_scoped_super_admin(db: &DatabaseConnection, user_id: Id, organization_id: Id) {
    remove_roles(db, user_id, organization_id).await;
    let now = Utc::now();
    user_roles::Entity::insert(user_roles::ActiveModel {
        id: Set(Id::new_v4()),
        role: Set(Role::SuperAdmin),
        organization_id: Set(Some(organization_id)),
        user_id: Set(user_id),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    })
    .exec(db)
    .await
    .expect("the scoped role is seeded");
}

/// Marks `organization_id` archived by `archived_by`.
pub async fn archive_organization(db: &DatabaseConnection, organization_id: Id, archived_by: Id) {
    organizations::ActiveModel {
        id: Set(organization_id),
        archived_at: Set(Some(Utc::now().into())),
        archived_by: Set(Some(archived_by)),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("the organization is archived");
}

/// Stores `relationship` as a colleague relationship, which no route can make yet.
pub async fn make_colleagues(db: &DatabaseConnection, relationship: Id) {
    coaching_relationships::ActiveModel {
        id: Set(relationship),
        kind: Set(Kind::Colleague),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("the relationship becomes a colleague one");
}

/// `user_id`'s permit under `Rule` in relationship `relationship_id`, both read as stored.
pub async fn permit<Rule: PermitRule>(
    db: &DatabaseConnection,
    relationship_id: Id,
    user_id: Id,
) -> Permit<Rule> {
    let relationship = entity_api::coaching_relationship::find_by_id(db, relationship_id)
        .await
        .expect("the relationship reads");
    Permit::verify(relationship, &read_back::user(db, user_id).await)
        .expect("the rule allows the member")
}

/// Records `requester_id`'s pending request to move session `session_id` to `requested_start`,
/// with no checks on who asks or when.
pub async fn request_move(
    db: &DatabaseConnection,
    session_id: Id,
    requester_id: Id,
    requested_start: NaiveDateTime,
    note: Option<String>,
) -> Result<coaching_session_move_requests::Model, entity_api::error::Error> {
    let session = coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .expect("the session exists");
    entity_api::coaching_session_move_request::create(
        db,
        &session,
        requester_id,
        requested_start,
        note,
    )
    .await
}

/// Records that `session` moved an hour later than participants were last told.
pub async fn record_move(db: &DatabaseConnection, session: &coaching_sessions::Model) {
    coaching_session_pending_reschedule::record_change(
        db,
        session.id,
        Schedule {
            date: session.date - TimeDelta::hours(1),
            duration_minutes: session.duration_minutes,
        },
        Schedule::from(session),
        Utc::now().naive_utc(),
        coaching_session_pending_reschedule::LEASE,
    )
    .await
    .expect("the change is pending");
}

/// Records `requester_id`'s pending request for an hour-long session at `requested_start` in
/// relationship `relationship_id`, with no checks on who asks or when.
pub async fn request_session(
    db: &DatabaseConnection,
    relationship_id: Id,
    requester_id: Id,
    requested_start: NaiveDateTime,
) -> Result<coaching_session_requests::Model, entity_api::error::Error> {
    entity_api::coaching_session_request::create(
        db,
        relationship_id,
        requester_id,
        requested_start,
        Duration::default(),
        None,
    )
    .await
}

/// Writes `changes` to `E`'s request `request_id`, with no checks.
pub async fn change_request<E: Table>(
    db: &DatabaseConnection,
    request_id: Id,
    changes: E::ActiveModel,
) {
    let changed = E::update_many()
        .set(changes)
        .filter(E::id_column().eq(request_id))
        .exec(db)
        .await
        .expect("the request changes");
    assert_eq!(changed.rows_affected, 1, "request {request_id} exists");
}

/// Writes `value` to `column` of `E`'s request `request_id`, with no checks.
pub async fn set_request_column<E: Table>(
    db: &DatabaseConnection,
    request_id: Id,
    column: E::Column,
    value: impl Into<Value>,
) {
    let mut changes = <E::ActiveModel as ActiveModelTrait>::default();
    changes.set(column, value.into());
    change_request::<E>(db, request_id, changes).await;
}

/// Makes `E`'s request `request_id` `ago` old.
pub async fn age_request<E: Table>(db: &DatabaseConnection, request_id: Id, ago: TimeDelta) {
    set_request_column::<E>(
        db,
        request_id,
        E::created_at_column(),
        (Utc::now() - ago).fixed_offset(),
    )
    .await;
}

/// Has every write that declines one of `E`'s requests remove its requester's roles with it,
/// so the removal lands after anything read before that write.
pub async fn remove_requester_roles_on_decline<E: Table>(db: &DatabaseConnection) {
    db.execute_unprepared(&format!(
        "CREATE TRIGGER refactor_platform.removed_on_decline \
         AFTER UPDATE OF status ON {} WHEN NEW.status = 'declined' \
         BEGIN DELETE FROM user_roles WHERE user_id = NEW.requester_id; END",
        E::default().table_name(),
    ))
    .await
    .expect("the trigger is created");
}

/// Deletes `E`'s row `id` with foreign keys paused, so the rows that name it stay behind.
pub async fn delete_leaving_orphans<E: EntityTrait>(db: &DatabaseConnection, id: Id)
where
    Id: Into<<E::PrimaryKey as PrimaryKeyTrait>::ValueType>,
{
    db.execute_unprepared("PRAGMA foreign_keys = OFF")
        .await
        .expect("foreign keys are paused");
    E::delete_by_id(id)
        .exec(db)
        .await
        .expect("the row is deleted");
    db.execute_unprepared("PRAGMA foreign_keys = ON")
        .await
        .expect("foreign keys are restored");
}

/// Makes `E`'s request `request_id` ask for `start`, which a request can't be made for once
/// that has passed.
pub async fn set_requested_start<E: Table>(
    db: &DatabaseConnection,
    request_id: Id,
    start: NaiveDateTime,
) {
    set_request_column::<E>(db, request_id, E::requested_start_column(), start).await;
}

/// Puts `user_id` in the IANA zone `timezone`.
pub async fn set_timezone(db: &DatabaseConnection, user_id: Id, timezone: &str) {
    users::ActiveModel {
        id: Set(user_id),
        timezone: Set(timezone.to_string()),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("the timezone is set");
}

/// The audit row an admin's removal of `user_id` from `organization_id` leaves, which lets
/// that organization's admins attach the user again.
pub async fn record_removal(db: &DatabaseConnection, user_id: Id, organization_id: Id) {
    user_role_changes::ActiveModel {
        id: Set(Id::new_v4()),
        actor_user_id: Set(None),
        target_user_id: Set(user_id),
        organization_id: Set(Some(organization_id)),
        previous_role: Set(Some(Role::User)),
        new_role: Set(None),
        changed_at: Set(Utc::now().into()),
    }
    .insert(db)
    .await
    .expect("the removal is recorded");
}

/// A recording of `session_id` whose bot is still joining; returns the bot id.
pub async fn seed_active_recording(db: &DatabaseConnection, session_id: Id) -> String {
    let now = Utc::now();
    let bot_id = format!("bot-{}", Id::new_v4());
    meeting_recording::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session_id),
        bot_id: Set(Some(bot_id.clone())),
        status: Set(MeetingRecordingStatus::Joining),
        video_url: Set(None),
        audio_url: Set(None),
        duration_seconds: Set(None),
        started_at: Set(None),
        ended_at: Set(None),
        error_message: Set(None),
        end_reason: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the recording is seeded");
    bot_id
}

/// A completed transcription of `session_id` that was never scanned for actions.
pub async fn seed_unscanned_transcription(
    db: &DatabaseConnection,
    session_id: Id,
    coach: Id,
    coachee: Id,
) -> Id {
    seed_completed_transcription(db, session_id, coach, coachee)
        .await
        .0
}

/// Moves every session of the series a year back, so the series has none upcoming.
pub async fn move_series_into_the_past(db: &DatabaseConnection, series_id: Id) {
    let sessions = coaching_sessions::Entity::find()
        .filter(coaching_sessions::Column::CoachingSessionSeriesId.eq(series_id))
        .all(db)
        .await
        .expect("the sessions read");
    for session in &sessions {
        move_session_into_the_past(db, session).await;
    }
}

/// Moves `session` a year back.
pub async fn move_session_into_the_past(
    db: &DatabaseConnection,
    session: &coaching_sessions::Model,
) {
    set_session_start(db, session.id, session.date - TimeDelta::days(365)).await;
}

/// Moves session `session_id` to start at `date`, with no checks.
pub async fn set_session_start(db: &DatabaseConnection, session_id: Id, date: NaiveDateTime) {
    coaching_sessions::ActiveModel {
        id: Unchanged(session_id),
        date: Set(date),
        ..Default::default()
    }
    .update(db)
    .await
    .expect("the session moves");
}

/// Cancels session `session_id` as `by` through the domain delete, under `config`, recording
/// into `recorder`.
pub async fn cancel_session_recorded(
    db: &DatabaseConnection,
    config: &Config,
    recorder: &MemoryRecorder,
    session_id: Id,
    by: Id,
) {
    crate::coaching_session::delete(
        db,
        config,
        recorder,
        &relationship_of(db, session_id).await,
        session_id,
        by,
    )
    .await
    .expect("the session is cancelled");
}

/// [`cancel_session_recorded`], keeping no record of the audit.
pub async fn cancel_session(db: &DatabaseConnection, config: &Config, session_id: Id, by: Id) {
    cancel_session_recorded(db, config, &MemoryRecorder::default(), session_id, by).await;
}

/// Gives the session a Google meeting link, which later sessions in its relationship reuse.
pub async fn set_google_meeting_url(db: &DatabaseConnection, session_id: Id, url: &str) {
    let session = coaching_sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .expect("the session reads")
        .expect("the session exists");
    let mut active: coaching_sessions::ActiveModel = session.into();
    active.meeting_url = Set(Some(url.to_string()));
    active.provider = Set(Some(Provider::Google));
    active.update(db).await.expect("the meeting link is set");
}

/// A Google connection for `user_id`, with tokens that never leave the database.
pub async fn seed_google_connection(db: &DatabaseConnection, user_id: Id, email: &str) {
    let now = Utc::now();
    oauth_connections::ActiveModel {
        id: Set(Id::new_v4()),
        user_id: Set(user_id),
        provider: Set(Provider::Google),
        external_account_id: Set(None),
        external_email: Set(Some(email.to_string())),
        access_token: Set("stored-access-token".to_string()),
        refresh_token: Set(None),
        token_expires_at: Set(None),
        token_type: Set("Bearer".to_string()),
        scopes: Set(String::new()),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the connection is seeded");
}

/// Argon2 is slow by design; one hash serves every person in every test.
pub async fn password_hash() -> String {
    static HASH: OnceCell<String> = OnceCell::const_new();
    HASH.get_or_init(|| async {
        generate_hash(PASSWORD.to_string())
            .await
            .expect("argon2 hashes the test password")
    })
    .await
    .clone()
}

/// `at` as a stored session start: on the minute.
pub fn on_the_minute(at: chrono::DateTime<Utc>) -> NaiveDateTime {
    SessionDate::new(at.naive_utc())
        .expect("on the minute")
        .into_inner()
}

async fn seed_person(db: &DatabaseConnection, caller: Caller) -> Id {
    seed_user_as(
        db,
        Id::new_v4(),
        caller.email(),
        (&format!("{caller:?}"), "Access"),
        Some(password_hash().await),
    )
    .await
}

/// A coaching relationship in `organization_id` between `coach_id` and `coachee_id`.
pub async fn seed_relationship(
    db: &DatabaseConnection,
    organization_id: Id,
    coach_id: Id,
    coachee_id: Id,
) -> Id {
    let now = Utc::now();
    let id = Id::new_v4();
    coaching_relationships::ActiveModel {
        id: Set(id),
        organization_id: Set(organization_id),
        coach_id: Set(coach_id),
        coachee_id: Set(coachee_id),
        kind: Set(crate::coaching_relationship_kind::Kind::Coaching),
        slug: Set(format!("relationship-{id}")),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the relationship is seeded")
    .id
}

/// A relationship in `organization_id` whose two people both hold a role there.
pub async fn member_relationship(
    db: &DatabaseConnection,
    organization_id: Id,
    coach_id: Id,
    coachee_id: Id,
) -> Id {
    for user_id in [coach_id, coachee_id] {
        seed_membership(db, user_id, organization_id).await;
    }
    seed_relationship(db, organization_id, coach_id, coachee_id).await
}

/// A titled session of `relationship_id` at `date`, in `series_id` when given.
pub async fn seed_session(
    db: &DatabaseConnection,
    relationship_id: Id,
    series_id: Option<Id>,
    date: NaiveDateTime,
) -> Id {
    let now = Utc::now();
    let id = Id::new_v4();
    coaching_sessions::ActiveModel {
        id: Set(id),
        coaching_relationship_id: Set(relationship_id),
        coaching_session_series_id: Set(series_id),
        ical_sequence: Set(0),
        ical_recurrence_id: Set(series_id.map(|_| date)),
        collab_document_name: Set(Some(format!(
            "access.relationship-{relationship_id}.{id}-v0"
        ))),
        date: Set(date),
        duration_minutes: Set(60),
        title: Set(Some(format!("Session {SEARCH_WORD}"))),
        meeting_url: Set(None),
        provider: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
        hydrated_at: Set(Some(now.into())),
        scheduled_by_user_id: Set(coach_of(db, relationship_id).await),
        meeting_url_created_by_user_id: Set(None),
    }
    .insert(db)
    .await
    .expect("the session is seeded")
    .id
}

/// A weekly series of two sessions, starting next week.
async fn seed_series(db: &DatabaseConnection, relationship_id: Id, creator: Id) -> (Id, [Id; 2]) {
    let start = on_the_minute(Utc::now() + TimeDelta::weeks(1));
    let now = Utc::now();
    let series_id = Id::new_v4();
    coaching_session_series::ActiveModel {
        id: Set(series_id),
        coaching_relationship_id: Set(relationship_id),
        rule: Set(serde_json::json!({
            "start_at": start,
            "recurrence": { "frequency": "weekly", "interval": 1, "count": 2 },
            "duration_minutes": 60,
            "timezone": "UTC",
        })),
        ical_sequence: Set(0),
        created_by_user_id: Set(creator),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the series is seeded");
    let first = seed_session(db, relationship_id, Some(series_id), start).await;
    let second = seed_session(
        db,
        relationship_id,
        Some(series_id),
        start + TimeDelta::weeks(1),
    )
    .await;
    (series_id, [first, second])
}

/// A goal created in `session_id` and linked to it. Beyond G1 and G2, seed it per test so
/// list rows never see it.
pub async fn seed_goal(
    db: &DatabaseConnection,
    relationship_id: Id,
    session_id: Id,
    author: Id,
) -> Id {
    let now = Utc::now();
    let id = goals::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_relationship_id: Set(relationship_id),
        created_in_session_id: Set(Some(session_id)),
        user_id: Set(author),
        title: Set(Some(searchable("Goal"))),
        body: Set(Some(searchable("Goal body"))),
        status: Set(Status::InProgress),
        status_changed_at: Set(None),
        completed_at: Set(None),
        target_date: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the goal is seeded")
    .id;
    coaching_sessions_goals::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session_id),
        goal_id: Set(id),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the goal link is seeded");
    id
}

/// An action in `session_id`, assigned to `assignee` when there is one.
pub async fn seed_assigned_action(
    db: &DatabaseConnection,
    session_id: Id,
    author: Id,
    assignee: Option<Id>,
) -> Id {
    let id = seed_action(db, session_id, author, &searchable("Action")).await;
    if let Some(user_id) = assignee {
        assign(db, id, user_id).await;
    }
    id
}

/// Assigns `action_id` to `user_id`.
pub async fn assign(db: &DatabaseConnection, action_id: Id, user_id: Id) {
    let now = Utc::now();
    actions_users::ActiveModel {
        id: Set(Id::new_v4()),
        action_id: Set(action_id),
        user_id: Set(user_id),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the assignment is seeded");
}

/// A note image row in `session_id`; the bytes are the caller's to store at the key.
async fn seed_image(db: &DatabaseConnection, session_id: Id, uploader: Id) -> (Id, String) {
    let now = Utc::now();
    let id = Id::new_v4();
    let storage_key = format!("coaching-sessions/{session_id}/images/{id}.png");
    coaching_session_images::ActiveModel {
        id: Set(id),
        coaching_session_id: Set(session_id),
        uploaded_by_id: Set(uploader),
        storage_key: Set(storage_key.clone()),
        mime_type: Set(IMG1_CONTENT_TYPE.to_string()),
        byte_size: Set(i64::try_from(IMG1_BYTES.len()).expect("a small image")),
        width: Set(Some(1)),
        height: Set(Some(1)),
        deleted_at: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the image is seeded");
    (id, storage_key)
}

/// A completed transcription and the completed action scan over it.
struct Transcript {
    transcription: Id,
    analysis: Id,
    /// The coachee's line, which every suggestion quotes.
    coachee_segment: Id,
}

/// A completed recording and transcription of `session_id`, one attributed line from each
/// participant, and a completed action scan.
async fn seed_transcript(
    db: &DatabaseConnection,
    session_id: Id,
    coach: Id,
    coachee: Id,
) -> Transcript {
    let (transcription, coachee_segment) =
        seed_completed_transcription(db, session_id, coach, coachee).await;
    let now = Utc::now();
    let analysis = transcript_analysis::ActiveModel {
        id: Set(Id::new_v4()),
        transcription_id: Set(transcription),
        target: Set(Target::Action),
        status: Set(AnalysisStatus::Completed),
        attempts: Set(1),
        claimed_at: Set(None),
        error_message: Set(None),
        model: Set(None),
        input_tokens: Set(None),
        output_tokens: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the analysis is seeded")
    .id;

    Transcript {
        transcription,
        analysis,
        coachee_segment,
    }
}

/// A completed recording and transcription of `session_id` with one attributed line from
/// each participant and no action scan. Returns the transcription and the coachee's line.
pub async fn seed_completed_transcription(
    db: &DatabaseConnection,
    session_id: Id,
    coach: Id,
    coachee: Id,
) -> (Id, Id) {
    let now = Utc::now();
    let recording = meeting_recording::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session_id),
        bot_id: Set(Some(format!("bot-{}", Id::new_v4()))),
        status: Set(MeetingRecordingStatus::Completed),
        video_url: Set(None),
        audio_url: Set(None),
        duration_seconds: Set(None),
        started_at: Set(None),
        ended_at: Set(None),
        error_message: Set(None),
        end_reason: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the recording is seeded");

    let transcription = transcription::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(session_id),
        meeting_recording_id: Set(recording.id),
        external_id: Set(format!("ext-{}", recording.id)),
        recall_recording_id: Set(None),
        status: Set(TranscriptionStatus::Completed),
        language_code: Set(None),
        speaker_count: Set(Some(2)),
        word_count: Set(None),
        duration_seconds: Set(None),
        confidence: Set(None),
        error_message: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the transcription is seeded")
    .id;

    let mut segments = Vec::new();
    for (index, (user_id, text)) in [
        (coach, format!("What will you do next, {SEARCH_WORD}?")),
        (coachee, format!("I will send the {SEARCH_WORD} plan.")),
    ]
    .into_iter()
    .enumerate()
    {
        let provider_id = format!("{}", 100 * (index + 1));
        let participant = transcript_participant::ActiveModel {
            id: Set(Id::new_v4()),
            transcription_id: Set(transcription),
            provider_participant_id: Set(provider_id.clone()),
            display_name: Set(None),
            is_host: Set(Some(false)),
            platform: Set(None),
            platform_account_id: Set(None),
            extra_data: Set(None),
            user_id: Set(Some(user_id)),
            match_source: Set(Some(MatchSource::Account)),
            created_at: Set(now.into()),
        }
        .insert(db)
        .await
        .expect("the participant is seeded");
        let start_ms = i32::try_from(index).expect("two lines") * 4000;
        let segment = transcript_segment::ActiveModel {
            id: Set(Id::new_v4()),
            transcription_id: Set(transcription),
            participant_id: Set(Some(participant.id)),
            speaker_label: Set(provider_id),
            text: Set(text),
            start_ms: Set(start_ms),
            end_ms: Set(start_ms + 3000),
            confidence: Set(None),
            sentiment: Set(None),
            created_at: Set(now.into()),
        }
        .insert(db)
        .await
        .expect("the segment is seeded");
        segments.push(segment.id);
    }

    (transcription, segments[1])
}

/// An action proposal for `session_id`, as a scan stores it.
pub fn proposal(
    session_id: Id,
    body: &str,
    assignee_ids: Vec<Id>,
    due_by: Option<DateTime<FixedOffset>>,
    due_phrase: Option<&str>,
) -> ActionProposal {
    let placeholder = DateTime::<Utc>::UNIX_EPOCH.fixed_offset();
    ActionProposal {
        action: ActionWithAssignees {
            action: actions::Model {
                id: Id::nil(),
                coaching_session_id: session_id,
                goal_id: None,
                user_id: Id::nil(),
                body: Some(body.to_string()),
                due_by,
                status: Status::NotStarted,
                status_changed_at: placeholder,
                created_at: placeholder,
                updated_at: placeholder,
            },
            assignee_ids,
        },
        due_phrase: due_phrase.map(str::to_string),
    }
}

/// A pending suggestion of `proposal` from analysis `analysis_id`, quoting `segment_id`, that
/// may repeat action `duplicate_of`.
pub async fn seed_suggestion(
    db: &DatabaseConnection,
    analysis_id: Id,
    segment_id: Id,
    proposal: ActionProposal,
    duplicate_of: Option<Id>,
) -> Id {
    let now = Utc::now();
    transcript_suggestion::ActiveModel {
        id: Set(Id::new_v4()),
        coaching_session_id: Set(proposal.action.action.coaching_session_id),
        transcript_analysis_id: Set(analysis_id),
        target: Set(Target::Action),
        proposal: Set(serde_json::to_value(proposal).expect("the proposal serializes")),
        segment_id: Set(segment_id),
        quote: Set(format!("send the {SEARCH_WORD} plan")),
        duplicate_of_id: Set(duplicate_of),
        status: Set(SuggestionStatus::Pending),
        resolved_by: Set(None),
        resolved_at: Set(None),
        created_entity_id: Set(None),
        created_entity_type: Set(None),
        created_at: Set(now.into()),
        updated_at: Set(now.into()),
    }
    .insert(db)
    .await
    .expect("the suggestion is seeded")
    .id
}
