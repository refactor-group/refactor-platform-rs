//! What the provider's report on a bot means for its recording.

use meeting_ai::types::recording::{Info, Output, OutputStatus, Status, StatusChange};

use super::*;

fn bot(status: Status, outputs: &[(&str, OutputStatus)]) -> Info {
    Info {
        id: "bot-1".to_string(),
        meeting_url: String::new(),
        meeting_id: None,
        status,
        artifacts: None,
        error_message: None,
        end_reason: None,
        outputs: outputs
            .iter()
            .map(|(id, status)| Output {
                id: id.to_string(),
                status: *status,
            })
            .collect(),
        status_history: vec![],
    }
}

#[test]
fn a_bot_still_in_the_call_is_running_whatever_it_has_recorded() {
    for status in [
        Status::Joining,
        Status::WaitingRoom,
        Status::InMeeting,
        Status::Recording,
        Status::Processing,
    ] {
        assert_eq!(
            Verdict::of(&bot(status, &[("rec-1", OutputStatus::Done)])),
            Verdict::Running,
            "{status:?}"
        );
    }
}

#[test]
fn a_done_bot_with_a_finished_recording_recorded_it() {
    let info = bot(Status::Completed, &[("rec-1", OutputStatus::Done)]);

    assert_eq!(Verdict::of(&info), Verdict::Recorded("rec-1".to_string()));
}

#[test]
fn a_done_bot_whose_recording_is_still_processing_is_running() {
    let info = bot(Status::Completed, &[("rec-1", OutputStatus::InProgress)]);

    assert_eq!(Verdict::of(&info), Verdict::Running);
}

#[test]
fn a_done_bot_with_no_recording_recorded_nothing_for_its_end_reason() {
    let mut info = bot(Status::Completed, &[]);
    info.end_reason = Some("timeout_exceeded_waiting_room".to_string());

    assert_eq!(
        Verdict::of(&info),
        Verdict::NothingRecorded("timeout_exceeded_waiting_room".to_string())
    );
}

#[test]
fn a_done_bot_whose_recordings_all_failed_says_so_not_why_it_left() {
    let mut info = bot(Status::Completed, &[("rec-1", OutputStatus::Failed)]);
    info.end_reason = Some("timeout_exceeded_everyone_left".to_string());

    assert_eq!(
        Verdict::of(&info),
        Verdict::NothingRecorded(RECORDING_FAILED.to_string())
    );
}

#[test]
fn a_done_bot_that_recorded_but_has_no_recording_left_expired_not_why_it_left() {
    let mut info = bot(Status::Completed, &[]);
    info.end_reason = Some("timeout_exceeded_everyone_left".to_string());
    info.status_history = vec![StatusChange {
        status: Status::Recording,
        timestamp: chrono::Utc::now(),
        message: None,
    }];

    assert_eq!(
        Verdict::of(&info),
        Verdict::NothingRecorded(RECORDING_EXPIRED.to_string())
    );
}

#[test]
fn a_failed_bot_with_no_recording_recorded_nothing_for_its_error() {
    let mut info = bot(Status::Failed, &[]);
    info.error_message = Some("meeting_not_found".to_string());

    assert_eq!(
        Verdict::of(&info),
        Verdict::NothingRecorded("meeting_not_found".to_string())
    );
}
