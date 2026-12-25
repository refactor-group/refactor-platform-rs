pub use sea_orm_migration::prelude::*;

mod m20240210_153056_create_schema_and_base_db_setup;
mod m20240211_174355_base_migration;
mod m20250509_164646_add_initial_user;
mod m20250610_104530_add_role_to_users;
mod m20250611_115337_promote_admin_user_to_admin_role;
mod m20250705_200000_add_timezone_to_users;
mod m20250730_000000_add_coaching_sessions_sorting_indexes;
mod m20250801_000000_add_sorting_indexes;
mod m20251007_093603_add_user_roles_table_and_super_admin;
mod m20251008_000000_migrate_admin_users_to_super_admin_role;
mod m20251009_000000_migrate_regular_users_to_user_roles;
mod m20251024_000000_remove_organizations_users_table;
mod m20251220_000001_add_oauth_connections;
mod m20251220_000002_add_meeting_fields_to_sessions;
mod m20251228_000001_add_actions_users_table;
mod m20260228_000000_rename_overarching_goals_to_goals;
mod m20260309_000000_goal_relationship_scoping;
mod m20260309_000001_backfill_coaching_sessions_goals;
mod m20260311_064303_add_zoom_to_provider_enum;
mod m20260312_000000_add_goal_id_to_actions;
mod m20260316_000000_fix_goals_session_fk_on_delete;
mod m20260317_000000_add_on_hold_to_status_enum;
mod m20260330_000000_add_magic_link_tokens;
mod m20260407_000001_add_meeting_recordings;
mod m20260407_000002_add_transcriptions;
mod m20260407_000003_add_transcript_segments;
mod m20260511_000000_add_hydrated_at_to_coaching_sessions;
mod m20260513_000000_add_purpose_to_magic_link_tokens;
mod m20260514_000000_add_password_reset_attempts;
mod m20260515_000000_add_duration_minutes_to_coaching_sessions;
mod m20260515_000001_add_default_coaching_session_duration_minutes_to_users;
mod m20260529_000000_rename_provider_to_meeting_provider;
mod m20260529_000001_add_cost_tables;
mod m20260604_000000_create_collab_documents;
mod m20260607_000000_add_title_to_coaching_sessions;
mod m20260607_000001_create_coaching_session_topics;
mod m20260607_000002_add_topic_priority_status;
mod m20260610_000000_add_topic_undo_snapshot;
mod m20260610_000000_create_coaching_session_views;
mod m20260611_000000_add_coaching_session_series;
mod m20260611_000000_add_topic_deleted_at;
mod m20260624_000000_add_archive_to_organizations;
mod m20260624_000001_add_organizations_name_slug_unique;
mod m20260701_000000_user_roles_org_fk_restrict;
mod m20260806_000000_user_roles_one_role_per_org;
mod m20260807_000000_users_lower_email_index;
mod m20260812_000000_add_ical_sequence;
mod m20260815_000000_drop_users_role_column;
mod m20260816_000000_add_user_role_changes;
mod m20260818_000000_add_user_lookup_attempts;
mod m20260818_000000_create_coaching_session_reminders;
mod m20260820_000000_add_notice_given_at_to_coaching_sessions;
mod m20260922_000000_add_search_fts_indexes;
mod m20260922_000000_create_coaching_session_images;
mod m20261005_000000_add_transcript_participants;
mod m20261009_000000_index_transcript_participant_links;
mod m20261010_000000_add_transcript_suggestions;
mod m20261021_000000_add_timezone_to_series_rules;
mod m20261101_000000_add_transcript_suggestion_search_index;
mod m20261105_000000_add_working_hours_to_users;
mod m20261106_000000_create_coaching_session_pending_reschedules;
mod m20261112_000000_drop_topic_priority;
mod m20261114_000000_add_scheduled_by_to_coaching_sessions;
mod m20261114_000001_add_meeting_url_created_by_to_coaching_sessions;
mod m20261114_000002_create_coaching_session_notices;
mod m20261114_000003_drop_notes;
mod m20261114_000004_require_scheduled_by_on_coaching_sessions;
mod m20261114_000005_drop_notice_given_at_from_coaching_sessions;
mod m20261115_000000_add_kind_to_coaching_relationships;
mod m20261117_000000_create_audit_events;
mod m20261117_000001_create_coaching_session_pending_invites;
mod m20261118_000001_meeting_recordings_bot_id_nullable;
mod m20261119_000000_set_role_search_path;
mod m20261120_000000_create_email_outbox;
mod m20261128_000000_add_deadline_to_email_outbox;
mod m20261129_000000_add_transcript_segment_search_column;
mod m20261201_000000_create_cancelled_coaching_sessions;
mod m20261201_000001_add_deleted_at_to_collab_documents;
mod m20261202_000000_add_created_entity_type_to_transcript_suggestions;
mod m20261204_000000_create_user_notification_settings;
mod m20261204_000001_create_transcript_analysis_effects;
mod m20261209_000000_create_action_reviews;
mod m20261216_000000_add_end_reason_to_meeting_recordings;
mod m20261218_000000_create_user_activity;
mod m20261219_000000_create_action_due_reminders;
mod m20261221_000000_store_session_starts_on_the_minute;
mod m20261222_000000_create_coaching_session_move_requests;
mod m20261223_000000_add_coach_notified_at_to_coaching_session_move_requests;
mod m20261224_000000_create_coaching_session_requests;
mod m20261225_000000_add_coach_notified_at_to_coaching_session_requests;
mod m20261226_000000_create_coaching_session_cancellations;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20240210_153056_create_schema_and_base_db_setup::Migration),
            Box::new(m20240211_174355_base_migration::Migration),
            Box::new(m20250509_164646_add_initial_user::Migration),
            Box::new(m20250610_104530_add_role_to_users::Migration),
            Box::new(m20250611_115337_promote_admin_user_to_admin_role::Migration),
            Box::new(m20250705_200000_add_timezone_to_users::Migration),
            Box::new(m20250730_000000_add_coaching_sessions_sorting_indexes::Migration),
            Box::new(m20250801_000000_add_sorting_indexes::Migration),
            Box::new(m20251007_093603_add_user_roles_table_and_super_admin::Migration),
            Box::new(m20251008_000000_migrate_admin_users_to_super_admin_role::Migration),
            Box::new(m20251009_000000_migrate_regular_users_to_user_roles::Migration),
            Box::new(m20251024_000000_remove_organizations_users_table::Migration),
            Box::new(m20251220_000001_add_oauth_connections::Migration),
            Box::new(m20251220_000002_add_meeting_fields_to_sessions::Migration),
            Box::new(m20251228_000001_add_actions_users_table::Migration),
            Box::new(m20260228_000000_rename_overarching_goals_to_goals::Migration),
            Box::new(m20260311_064303_add_zoom_to_provider_enum::Migration),
            Box::new(m20260309_000000_goal_relationship_scoping::Migration),
            Box::new(m20260309_000001_backfill_coaching_sessions_goals::Migration),
            Box::new(m20260312_000000_add_goal_id_to_actions::Migration),
            Box::new(m20260316_000000_fix_goals_session_fk_on_delete::Migration),
            Box::new(m20260317_000000_add_on_hold_to_status_enum::Migration),
            Box::new(m20260330_000000_add_magic_link_tokens::Migration),
            Box::new(m20260407_000001_add_meeting_recordings::Migration),
            Box::new(m20260407_000002_add_transcriptions::Migration),
            Box::new(m20260407_000003_add_transcript_segments::Migration),
            Box::new(m20260511_000000_add_hydrated_at_to_coaching_sessions::Migration),
            Box::new(m20260513_000000_add_purpose_to_magic_link_tokens::Migration),
            Box::new(m20260514_000000_add_password_reset_attempts::Migration),
            Box::new(m20260515_000000_add_duration_minutes_to_coaching_sessions::Migration),
            Box::new(
                m20260515_000001_add_default_coaching_session_duration_minutes_to_users::Migration,
            ),
            Box::new(m20260529_000000_rename_provider_to_meeting_provider::Migration),
            Box::new(m20260529_000001_add_cost_tables::Migration),
            Box::new(m20260604_000000_create_collab_documents::Migration),
            Box::new(m20260607_000000_add_title_to_coaching_sessions::Migration),
            Box::new(m20260607_000001_create_coaching_session_topics::Migration),
            Box::new(m20260607_000002_add_topic_priority_status::Migration),
            Box::new(m20260610_000000_add_topic_undo_snapshot::Migration),
            Box::new(m20260611_000000_add_topic_deleted_at::Migration),
            Box::new(m20260610_000000_create_coaching_session_views::Migration),
            Box::new(m20260611_000000_add_coaching_session_series::Migration),
            Box::new(m20260624_000000_add_archive_to_organizations::Migration),
            Box::new(m20260624_000001_add_organizations_name_slug_unique::Migration),
            Box::new(m20260701_000000_user_roles_org_fk_restrict::Migration),
            Box::new(m20260806_000000_user_roles_one_role_per_org::Migration),
            Box::new(m20260807_000000_users_lower_email_index::Migration),
            Box::new(m20260812_000000_add_ical_sequence::Migration),
            Box::new(m20260815_000000_drop_users_role_column::Migration),
            Box::new(m20260816_000000_add_user_role_changes::Migration),
            Box::new(m20260818_000000_add_user_lookup_attempts::Migration),
            Box::new(m20260818_000000_create_coaching_session_reminders::Migration),
            Box::new(m20260820_000000_add_notice_given_at_to_coaching_sessions::Migration),
            Box::new(m20260922_000000_create_coaching_session_images::Migration),
            Box::new(m20260922_000000_add_search_fts_indexes::Migration),
            Box::new(m20261005_000000_add_transcript_participants::Migration),
            Box::new(m20261009_000000_index_transcript_participant_links::Migration),
            Box::new(m20261010_000000_add_transcript_suggestions::Migration),
            Box::new(m20261021_000000_add_timezone_to_series_rules::Migration),
            Box::new(m20261101_000000_add_transcript_suggestion_search_index::Migration),
            Box::new(m20261105_000000_add_working_hours_to_users::Migration),
            Box::new(m20261106_000000_create_coaching_session_pending_reschedules::Migration),
            Box::new(m20261112_000000_drop_topic_priority::Migration),
            Box::new(m20261114_000000_add_scheduled_by_to_coaching_sessions::Migration),
            Box::new(m20261114_000001_add_meeting_url_created_by_to_coaching_sessions::Migration),
            Box::new(m20261114_000002_create_coaching_session_notices::Migration),
            Box::new(m20261114_000003_drop_notes::Migration),
            Box::new(m20261114_000004_require_scheduled_by_on_coaching_sessions::Migration),
            Box::new(m20261114_000005_drop_notice_given_at_from_coaching_sessions::Migration),
            Box::new(m20261115_000000_add_kind_to_coaching_relationships::Migration),
            Box::new(m20261117_000000_create_audit_events::Migration),
            Box::new(m20261117_000001_create_coaching_session_pending_invites::Migration),
            Box::new(m20261118_000001_meeting_recordings_bot_id_nullable::Migration),
            Box::new(m20261119_000000_set_role_search_path::Migration),
            Box::new(m20261120_000000_create_email_outbox::Migration),
            Box::new(m20261128_000000_add_deadline_to_email_outbox::Migration),
            Box::new(m20261129_000000_add_transcript_segment_search_column::Migration),
            Box::new(m20261201_000000_create_cancelled_coaching_sessions::Migration),
            Box::new(m20261201_000001_add_deleted_at_to_collab_documents::Migration),
            Box::new(m20261202_000000_add_created_entity_type_to_transcript_suggestions::Migration),
            Box::new(m20261204_000000_create_user_notification_settings::Migration),
            Box::new(m20261204_000001_create_transcript_analysis_effects::Migration),
            Box::new(m20261209_000000_create_action_reviews::Migration),
            Box::new(m20261216_000000_add_end_reason_to_meeting_recordings::Migration),
            Box::new(m20261218_000000_create_user_activity::Migration),
            Box::new(m20261219_000000_create_action_due_reminders::Migration),
            Box::new(m20261221_000000_store_session_starts_on_the_minute::Migration),
            Box::new(m20261222_000000_create_coaching_session_move_requests::Migration),
            Box::new(
                m20261223_000000_add_coach_notified_at_to_coaching_session_move_requests::Migration,
            ),
            Box::new(m20261224_000000_create_coaching_session_requests::Migration),
            Box::new(
                m20261225_000000_add_coach_notified_at_to_coaching_session_requests::Migration,
            ),
            Box::new(m20261226_000000_create_coaching_session_cancellations::Migration),
        ]
    }
}
