pub(crate) mod action_controller;
pub(crate) mod busy_time_controller;
pub(crate) mod coaching_relationships_controller;
pub(crate) mod coaching_session_cancellation_controller;
pub(crate) mod coaching_session_controller;
pub(crate) mod coaching_session_request_controller;
pub(crate) mod goal_controller;
pub(crate) mod notification_settings_controller;
pub(crate) mod organization_controller;
pub(crate) mod password_controller;

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "coaching_session_controller_tests.rs"]
mod coaching_session_controller_tests;

#[cfg(test)]
#[cfg(feature = "mock")]
#[path = "own_lists_tests.rs"]
mod own_lists_tests;
