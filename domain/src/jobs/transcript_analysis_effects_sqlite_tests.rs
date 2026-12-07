//! What the effects job runs, keeps and gives up on, against a real SQL engine.

use std::sync::{Arc, Mutex};

use chrono::{NaiveDateTime, TimeDelta, Utc};
use entity::coaching_session_suggested_actions_emails;
use entity::transcript_analysis_effects::{Column, Entity, Model, State};
use entity_api::coaching_session_suggested_actions_email;
use entity_api::transcript_analysis_effect::{insert_batch, New};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait,
    IntoActiveModel, QueryFilter, Set,
};

use super::*;
use crate::error::{DomainErrorKind, EntityErrorKind, InternalErrorKind};
use crate::test_utils::jobs::job_context;
use crate::test_utils::sqlite::{
    database, mirror_migration_defaults, seed_transcription, within_time_limit,
};
use crate::transcript_analysis::create_pending;
use crate::transcript_suggestion::effect::Completed;
use crate::transcript_suggestion::Target;

/// The name every test effect runs under.
const EFFECT: &str = "test_effect";

/// What the failing effect's error leaves on the row.
const FAILURE_KIND: &str = "domain error: internal/entity/service_unavailable";

/// What a test effect does when it runs.
#[derive(Clone, Copy)]
enum Behavior {
    /// Succeeds.
    Succeed,
    /// Claims the session in `txn`, then errors.
    WriteThenFail,
    /// Claims the session in `txn`, then lets another claim retake the row.
    WriteThenLoseClaim,
}

/// Records each row it runs and behaves as told.
struct TestEffect {
    behavior: Behavior,
    session_id: Id,
    runs: Arc<Mutex<Vec<Id>>>,
}

#[async_trait]
impl Effect for TestEffect {
    fn name(&self) -> &'static str {
        EFFECT
    }

    fn wants(&self, _completed: &Completed<'_>) -> bool {
        true
    }

    async fn run(&self, txn: &DatabaseTransaction, pending: &PendingEffect) -> Result<(), Error> {
        self.runs.lock().expect("the log locks").push(pending.id);
        if let Behavior::Succeed = self.behavior {
            return Ok(());
        }
        coaching_session_suggested_actions_email::claim(txn, self.session_id).await?;
        match self.behavior {
            Behavior::WriteThenFail => Err(Error {
                source: None,
                error_kind: DomainErrorKind::Internal(InternalErrorKind::Entity(
                    EntityErrorKind::ServiceUnavailable,
                )),
            }),
            _ => {
                Entity::update_many()
                    .col_expr(Column::ClaimId, Expr::value(Id::new_v4()))
                    .filter(Column::Id.eq(pending.id))
                    .exec(txn)
                    .await
                    .map_err(entity_api::error::Error::from)?;
                Ok(())
            }
        }
    }
}

struct Harness {
    ctx: Context,
    session_id: Id,
    runs: Arc<Mutex<Vec<Id>>>,
}

impl Harness {
    fn db(&self) -> &DatabaseConnection {
        &self.ctx.db
    }

    /// A job running the test effect with `behavior`.
    fn job(&self, behavior: Behavior) -> Sweep {
        Sweep::new(Arc::new(Effects::new(vec![Arc::new(TestEffect {
            behavior,
            session_id: self.session_id,
            runs: Arc::clone(&self.runs),
        })])))
    }

    fn runs(&self) -> Vec<Id> {
        self.runs.lock().expect("the log locks").clone()
    }

    /// A fresh analysis owing `effect`, written at `at`; returns the row.
    async fn owe(&self, effect: &str, at: NaiveDateTime) -> Model {
        let seeded = seed_transcription(self.db(), 0).await;
        let analysis = create_pending(self.db(), seeded.transcription_id, Target::Action)
            .await
            .expect("the analysis is created");
        insert_batch(
            self.db(),
            vec![New {
                transcript_analysis_id: analysis.id,
                effect: effect.to_string(),
            }],
            at,
        )
        .await
        .expect("the effect is written");
        Entity::find()
            .filter(Column::TranscriptAnalysisId.eq(analysis.id))
            .one(self.db())
            .await
            .expect("the effect reads")
            .expect("the effect exists")
    }

    async fn rows(&self) -> Vec<Model> {
        Entity::find().all(self.db()).await.expect("the rows read")
    }

    async fn session_claimed(&self) -> bool {
        coaching_session_suggested_actions_emails::Entity::find_by_id(self.session_id)
            .one(self.db())
            .await
            .expect("the claim reads")
            .is_some()
    }

    /// Makes a released row due again without waiting out its backoff.
    async fn due_now(&self, row: Model) {
        let mut row = row.into_active_model();
        row.not_before = Set(now());
        row.update(self.db()).await.expect("the row updates");
    }
}

async fn harness() -> Harness {
    let db = database().await;
    // Writing an effect upserts on a unique index only the migration declares.
    mirror_migration_defaults(&db).await;
    let session_id = seed_transcription(&db, 0).await.session_id;
    Harness {
        ctx: job_context(db),
        session_id,
        runs: Arc::new(Mutex::new(vec![])),
    }
}

fn now() -> NaiveDateTime {
    Utc::now().naive_utc()
}

/// Runs the job once; returns what it handled of what it found.
async fn run_once(job: &Sweep, ctx: &Context) -> (u64, u64) {
    let outcome = job.run(ctx).await.expect("the run succeeds");
    (outcome.processed, outcome.attempted)
}

#[tokio::test]
async fn a_due_row_runs_once_and_is_deleted() {
    within_time_limit(async {
        let h = harness().await;
        let row = h.owe(EFFECT, now()).await;
        let job = h.job(Behavior::Succeed);

        assert_eq!(run_once(&job, &h.ctx).await, (1, 1));
        assert_eq!(h.runs(), vec![row.id]);
        assert!(h.rows().await.is_empty(), "a row that ran is deleted");

        assert_eq!(
            run_once(&job, &h.ctx).await,
            (0, 0),
            "nothing is left to run"
        );
        assert_eq!(h.runs().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_failing_effect_rolls_back_its_writes_and_is_released_with_backoff() {
    within_time_limit(async {
        let h = harness().await;
        h.owe(EFFECT, now()).await;
        let before = now();

        assert_eq!(
            run_once(&h.job(Behavior::WriteThenFail), &h.ctx).await,
            (0, 1)
        );

        assert!(!h.session_claimed().await, "the effect's write rolled back");
        let [row] = h.rows().await.try_into().expect("one row is left");
        assert_eq!(row.state, State::Pending);
        assert_eq!(row.attempts, 1);
        assert!(row.not_before > before, "the retry waits out a backoff");
        assert_eq!(row.last_error.as_deref(), Some(FAILURE_KIND));
        assert_eq!((row.claim_id, row.lease_until), (None, None));
    })
    .await;
}

#[tokio::test]
async fn an_effect_that_fails_five_times_is_failed_for_good() {
    within_time_limit(async {
        let h = harness().await;
        h.owe(EFFECT, now()).await;
        let job = h.job(Behavior::WriteThenFail);

        for _ in 0..5 {
            run_once(&job, &h.ctx).await;
            let [row] = h.rows().await.try_into().expect("one row is left");
            h.due_now(row).await;
        }

        let [row] = h.rows().await.try_into().expect("one row is left");
        assert_eq!(row.state, State::Failed);
        assert_eq!(row.attempts, 5);
        assert!(row.finished_at.is_some());
        assert_eq!(row.last_error.as_deref(), Some(FAILURE_KIND));
        assert_eq!(
            run_once(&job, &h.ctx).await,
            (0, 0),
            "a failed row never runs"
        );
        assert_eq!(h.runs().len(), 5);
    })
    .await;
}

#[tokio::test]
async fn a_row_whose_claim_was_retaken_is_kept_and_its_writes_roll_back() {
    within_time_limit(async {
        let h = harness().await;
        let owed = h.owe(EFFECT, now()).await;

        assert_eq!(
            run_once(&h.job(Behavior::WriteThenLoseClaim), &h.ctx).await,
            (0, 1)
        );

        assert!(!h.session_claimed().await, "the effect's write rolled back");
        let [row] = h.rows().await.try_into().expect("the row is kept");
        assert_eq!(row.id, owed.id);
        assert_eq!(row.state, State::Pending);
    })
    .await;
}

/// Asserts `at` is `wait` after a moment between `before` and `after`.
fn assert_waits(
    at: NaiveDateTime,
    wait: TimeDelta,
    (before, after): (NaiveDateTime, NaiveDateTime),
) {
    assert!(
        (before + wait..=after + wait).contains(&at),
        "{at} is not {wait} after a moment in {before}..={after}"
    );
}

/// Runs the job once over a row naming an unknown effect, owed since `age` ago; returns the
/// row and the moments the run started and ended.
async fn run_unknown(age: TimeDelta) -> (Model, (NaiveDateTime, NaiveDateTime)) {
    let h = harness().await;
    h.owe("retired_effect", now() - age).await;
    let before = now();

    assert_eq!(run_once(&h.job(Behavior::Succeed), &h.ctx).await, (0, 1));

    let after = now();
    assert!(h.runs().is_empty());
    let [row] = h.rows().await.try_into().expect("the row is kept");
    (row, (before, after))
}

#[tokio::test]
async fn a_fresh_unknown_effect_is_released_for_the_base_wait_without_spending_an_attempt() {
    within_time_limit(async {
        let (row, run) = run_unknown(TimeDelta::zero()).await;

        assert_eq!(row.state, State::Pending, "released, not failed");
        assert_eq!(row.attempts, 0);
        assert_waits(row.not_before, TimeDelta::seconds(30), run);
        assert_eq!(row.last_error.as_deref(), Some(UNKNOWN_EFFECT));
        assert_eq!(row.claim_id, None);
    })
    .await;
}

#[tokio::test]
async fn an_unknown_effect_owed_for_hours_waits_the_longest_backoff() {
    within_time_limit(async {
        let (row, run) = run_unknown(TimeDelta::hours(2)).await;

        assert_eq!(row.state, State::Pending);
        assert_eq!(row.attempts, 0);
        assert_waits(row.not_before, TimeDelta::minutes(30), run);
    })
    .await;
}

#[tokio::test]
async fn an_unknown_effect_owed_for_over_a_day_is_failed() {
    within_time_limit(async {
        let (row, _) = run_unknown(TimeDelta::hours(25)).await;

        assert_eq!(row.state, State::Failed);
        assert!(row.finished_at.is_some());
        assert_eq!(row.last_error.as_deref(), Some(UNKNOWN_EFFECT));
        assert_eq!(row.claim_id, None);
    })
    .await;
}

#[tokio::test]
async fn a_backlog_longer_than_one_batch_drains_in_one_run() {
    within_time_limit(async {
        let h = harness().await;
        for _ in 0..25 {
            h.owe(EFFECT, now()).await;
        }

        assert_eq!(run_once(&h.job(Behavior::Succeed), &h.ctx).await, (25, 25));
        assert_eq!(h.runs().len(), 25);
        assert!(h.rows().await.is_empty());
    })
    .await;
}

#[tokio::test]
async fn a_row_whose_lease_lapsed_is_claimed_again() {
    within_time_limit(async {
        let h = harness().await;
        let then = now() - TimeDelta::minutes(20);
        let row = h.owe(EFFECT, then).await;
        // A claim taken ten minutes ago whose five-minute lease has lapsed.
        let taken = transcript_analysis_effect::claim(
            h.db(),
            now() - TimeDelta::minutes(10),
            TimeDelta::minutes(5),
            10,
            Id::new_v4(),
        )
        .await
        .expect("the claim runs");
        assert_eq!(taken.len(), 1);

        assert_eq!(run_once(&h.job(Behavior::Succeed), &h.ctx).await, (1, 1));
        assert_eq!(h.runs(), vec![row.id]);
        assert!(h.rows().await.is_empty());
    })
    .await;
}
