use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use sea_orm::prelude::DateTimeWithTimeZone;
use sea_orm::ConnectionTrait;

use entity_api::user_activity::find_by_member;
pub use entity_api::user_activity::{
    find_by_organization, merge_into, record, Activity, MemberActivity, ParticipantActivity,
};

use crate::coaching_relationships;
use crate::error::Error;
use crate::Id;

/// Activity seen since the last flush, one entry per user, kept in memory.
#[derive(Debug, Default)]
pub struct Recorder {
    pending: Mutex<HashMap<Id, Activity>>,
}

impl Recorder {
    /// Notes that the user made a request at `at`.
    pub fn saw(&self, user_id: Id, at: DateTimeWithTimeZone) {
        self.note(Activity::seen(user_id, at));
    }

    /// Notes that the user logged in at `at`; also counts as activity.
    pub fn logged_in(&self, user_id: Id, at: DateTimeWithTimeZone) {
        self.note(Activity::logged_in(user_id, at));
    }

    /// Removes and returns everything noted so far.
    pub fn take(&self) -> Vec<Activity> {
        std::mem::take(&mut *self.pending()).into_values().collect()
    }

    /// Puts back activities a failed flush could not write, merged with anything noted since.
    pub fn restore(&self, activities: Vec<Activity>) {
        let mut pending = self.pending();
        activities
            .into_iter()
            .for_each(|activity| merge_into(&mut pending, activity));
    }

    fn note(&self, activity: Activity) {
        merge_into(&mut self.pending(), activity);
    }

    /// The pending map; a panic elsewhere while it was held leaves it usable.
    fn pending(&self) -> MutexGuard<'_, HashMap<Id, Activity>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The last activity of `caller_id`'s other participant in `relationship`, hidden once they
/// leave its organization. The caller must already be authorized for `relationship`, as
/// `CoachingRelationshipAccess` does.
///
/// # Errors
///
/// `Forbidden` only when `caller_id` holds neither seat; otherwise as `find_by_member`.
pub async fn of_other_participant(
    db: &impl ConnectionTrait,
    relationship: &coaching_relationships::Model,
    caller_id: Id,
) -> Result<ParticipantActivity, Error> {
    let other = relationship
        .other_participant(caller_id)
        .ok_or_else(Error::forbidden)?;
    Ok(find_by_member(db, other, relationship.organization_id).await?)
}

#[cfg(test)]
#[path = "user_activity_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "user_activity_sqlite_tests.rs"]
mod sqlite_tests;
