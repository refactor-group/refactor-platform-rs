//! `SeaORM` Entity for the transcript_analysis_effects table.
//! One row per effect owed after a completed scan, run by the effects job and deleted once done.

use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

use crate::Id;

/// Where a row is in its life: waiting to run, or failed for good. A row that ran is deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, EnumIter, DeriveActiveEnum, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[sea_orm(rs_type = "String", db_type = "Text")]
pub enum State {
    #[sea_orm(string_value = "pending")]
    Pending,
    #[sea_orm(string_value = "failed")]
    Failed,
}

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, DeriveEntityModel, Eq, Serialize, Deserialize)]
#[sea_orm(
    schema_name = "refactor_platform",
    table_name = "transcript_analysis_effects"
)]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: Id,
    pub transcript_analysis_id: Id,
    /// The effect's stable name.
    pub effect: String,
    pub state: State,
    /// Claims so far.
    pub attempts: i16,
    /// Earliest next run, naive UTC.
    pub not_before: DateTime,
    /// The job's lease: which claim holds the row.
    pub claim_id: Option<Id>,
    /// The job's lease: when it lapses, naive UTC.
    pub lease_until: Option<DateTime>,
    /// The kind of the last failure; never its message.
    pub last_error: Option<String>,
    pub created_at: DateTimeWithTimeZone,
    pub updated_at: DateTimeWithTimeZone,
    /// When the row failed for good.
    pub finished_at: Option<DateTimeWithTimeZone>,
    #[serde(skip)]
    #[sea_orm(
        belongs_to,
        relation_enum = "TranscriptAnalyses",
        from = "transcript_analysis_id",
        to = "id",
        on_update = "NoAction",
        on_delete = "Cascade"
    )]
    pub transcript_analysis: BelongsTo<super::transcript_analysis::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
