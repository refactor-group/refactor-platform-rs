//! Writes the activity requests noted in memory to the database, once a minute.
//!
//! Requests never write activity themselves; they note it in a [`Recorder`], and this job
//! drains it into one batched write. A crash or deploy loses at most one interval.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use crate::error::Error;
use crate::jobs::{Context, FirstRun, Job, Outcome};
use crate::user_activity::{record, Recorder};

const INTERVAL: Duration = Duration::from_secs(60);

/// The job that flushes the recorder's pending activity.
pub struct Flush {
    recorder: Arc<Recorder>,
}

impl Flush {
    pub fn new(recorder: Arc<Recorder>) -> Self {
        Self { recorder }
    }
}

#[async_trait]
impl Job for Flush {
    fn name(&self) -> &'static str {
        "user-activity"
    }

    fn interval(&self) -> Duration {
        INTERVAL
    }

    fn first_run(&self) -> FirstRun {
        FirstRun::AfterInterval
    }

    /// Writes everything pending; a failed write puts it back for the next tick.
    async fn run(&self, ctx: &Context) -> Result<Outcome, Error> {
        let batch = self.recorder.take();
        if batch.is_empty() {
            return Ok(Outcome::processed(0));
        }
        match record(ctx.db.as_ref(), &batch).await {
            Ok(written) => Ok(Outcome::processed(written)),
            Err(error) => {
                self.recorder.restore(batch);
                Err(error.into())
            }
        }
    }
}

#[cfg(test)]
#[path = "user_activity_sqlite_tests.rs"]
mod sqlite_tests;
