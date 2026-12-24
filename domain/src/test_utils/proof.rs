//! Permits built without a database, for tests of the functions that take one.

use entity::roles::Role;

use crate::coaching_relationships::{self, SchedulingPermit};
use crate::{user_roles, users};

/// The proof for `relationship`'s coach, a member of its organization.
pub(crate) fn coach_permit(relationship: coaching_relationships::Model) -> SchedulingPermit {
    let coach = member(&relationship, relationship.coach_id);
    SchedulingPermit::verify(relationship, &coach).expect("a member coach may schedule sessions")
}

/// The proof for `relationship`'s coachee, a member of its organization, to ask.
#[cfg(feature = "mock")]
pub(crate) fn coachee_permit(
    relationship: coaching_relationships::Model,
) -> coaching_relationships::AskPermit {
    let coachee = member(&relationship, relationship.coachee_id);
    coaching_relationships::AskPermit::verify(relationship, &coachee)
        .expect("a member coachee may ask")
}

/// Participant `user_id` of `relationship`, holding a role in its organization.
pub(crate) fn member(
    relationship: &coaching_relationships::Model,
    user_id: crate::Id,
) -> users::Model {
    let now = chrono::Utc::now().fixed_offset();
    users::Model {
        id: user_id,
        email: "coach@example.com".to_string(),
        first_name: "Test".to_string(),
        last_name: "Coach".to_string(),
        display_name: None,
        password: None,
        github_username: None,
        github_profile_url: None,
        timezone: "UTC".to_string(),
        default_coaching_session_duration_minutes: crate::duration::Duration::default_minutes(),
        reschedule_notice_hours: crate::users::DEFAULT_RESCHEDULE_NOTICE_HOURS,
        working_hours_start: crate::working_hours::default_start(),
        working_hours_end: crate::working_hours::default_end(),
        roles: vec![user_roles::Model {
            id: crate::Id::new_v4(),
            role: Role::User,
            organization_id: Some(relationship.organization_id),
            user_id,
            created_at: now,
            updated_at: now,
        }],
        invite_status: None,
        created_at: now,
        updated_at: now,
    }
}
