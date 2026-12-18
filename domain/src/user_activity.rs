use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use sea_orm::prelude::DateTimeWithTimeZone;

pub use entity_api::user_activity::{find_by_organization, record, Activity, MemberActivity};

use crate::Id;

/// Activity seen since the last flush, one entry per user, kept in memory.
#[derive(Debug, Default)]
pub struct Recorder {
    pending: Mutex<HashMap<Id, Activity>>,
}

impl Recorder {
    /// Notes that the user made a request at `at`.
    pub fn saw(&self, user_id: Id, at: DateTimeWithTimeZone) {
        self.note(Activity {
            user_id,
            active_at: at,
            logged_in_at: None,
        });
    }

    /// Notes that the user logged in at `at`; also counts as activity.
    pub fn logged_in(&self, user_id: Id, at: DateTimeWithTimeZone) {
        self.note(Activity {
            user_id,
            active_at: at,
            logged_in_at: Some(at),
        });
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

/// Adds `activity` to its user's entry, merging with what is already there.
fn merge_into(pending: &mut HashMap<Id, Activity>, activity: Activity) {
    pending
        .entry(activity.user_id)
        .and_modify(|kept| *kept = kept.merge(activity))
        .or_insert(activity);
}

#[cfg(test)]
#[path = "user_activity_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "user_activity_sqlite_tests.rs"]
mod sqlite_tests;
