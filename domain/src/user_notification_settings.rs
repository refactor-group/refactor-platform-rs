pub use entity_api::user_notification_settings::{
    find_by_user_id, find_by_user_ids, upsert, Changes, Model,
};

#[cfg(test)]
#[path = "user_notification_settings_sqlite_tests.rs"]
mod sqlite_tests;
