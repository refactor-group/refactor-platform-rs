//! A recording bot provider that answers lookups with what each test tells it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use meeting_ai::traits::recording_bot;
use meeting_ai::types::recording::{
    Config, Filters, Info, Output, OutputStatus, Status, StatusChange,
};

/// What the provider answers when asked about one bot.
#[derive(Clone)]
pub(crate) enum Report {
    /// The bot is in this state, with these recordings.
    Bot(Box<Info>),
    /// The provider does not know the bot.
    Gone,
    /// The provider cannot be reached.
    Unreachable,
}

/// A bot in `status` with `outputs`, which left for `end_reason`.
pub(crate) fn report(
    status: Status,
    outputs: &[(&str, OutputStatus)],
    end_reason: Option<&str>,
) -> Report {
    Report::Bot(Box::new(Info {
        id: String::new(),
        meeting_url: String::new(),
        meeting_id: None,
        status,
        artifacts: None,
        error_message: None,
        end_reason: end_reason.map(str::to_owned),
        outputs: outputs
            .iter()
            .map(|(id, status)| Output {
                id: id.to_string(),
                status: *status,
            })
            .collect(),
        status_history: vec![],
    }))
}

impl Report {
    /// The same bot, which left the call at `at`.
    pub(crate) fn left_call_at(self, at: DateTime<Utc>) -> Self {
        match self {
            Report::Bot(mut info) => {
                info.status_history.push(StatusChange {
                    status: Status::Processing,
                    timestamp: at,
                    message: None,
                });
                Report::Bot(info)
            }
            other => other,
        }
    }
}

/// Answers `get_bot_status` from a report per bot id and counts the lookups.
#[derive(Default)]
pub(crate) struct ReportingBot {
    reports: Mutex<HashMap<String, Report>>,
    lookups: AtomicUsize,
}

impl ReportingBot {
    /// Answers lookups of `bot_id` with `report`.
    pub(crate) fn reports(self, bot_id: &str, report: Report) -> Self {
        self.reports
            .lock()
            .expect("the lock is free")
            .insert(bot_id.to_string(), report);
        self
    }

    pub(crate) fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl recording_bot::Provider for ReportingBot {
    async fn create_bot(&self, _: Config) -> Result<Info, meeting_ai::Error> {
        Err(meeting_ai::Error::Provider("unused".into()))
    }

    async fn get_bot_status(&self, bot_id: &str) -> Result<Info, meeting_ai::Error> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let report = self
            .reports
            .lock()
            .expect("the lock is free")
            .get(bot_id)
            .cloned()
            .unwrap_or(Report::Gone);
        match report {
            Report::Bot(info) => Ok(*info),
            Report::Gone => Err(meeting_ai::Error::NotFound(bot_id.to_string())),
            Report::Unreachable => Err(meeting_ai::Error::Network("unreachable".into())),
        }
    }

    async fn stop_bot(&self, _: &str) -> Result<(), meeting_ai::Error> {
        Ok(())
    }

    async fn list_bots(&self, _: Option<Filters>) -> Result<Vec<Info>, meeting_ai::Error> {
        Ok(vec![])
    }

    fn provider_id(&self) -> &str {
        "reporting_bot"
    }
}
