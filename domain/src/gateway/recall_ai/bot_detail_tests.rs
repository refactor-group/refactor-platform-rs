//! Recall bot detail parsing, pinned to the shape the production API returns.

use super::*;

/// Captured from production on 2026-10-08 (ids changed).
const BOT_DETAIL: &str = r#"{
    "id": "b68c3681-0000-0000-0000-000000000000",
    "meeting_url": { "meeting_id": "rdm-nffa-jeu", "platform": "google_meet" },
    "metadata": { "coaching_session_id": "742a8efb-0000-0000-0000-000000000000" },
    "status_changes": [
        { "code": "joining_call", "message": null, "created_at": "2026-10-06T18:00:58Z" },
        { "code": "done", "message": null, "created_at": "2026-10-06T18:38:47Z" }
    ]
}"#;

#[test]
fn a_meeting_url_object_yields_the_meeting_id() {
    let detail: BotDetailResponse =
        serde_json::from_str(BOT_DETAIL).expect("the production shape parses");

    let info = bot_detail_to_info(detail);

    assert_eq!(info.id, "b68c3681-0000-0000-0000-000000000000");
    assert_eq!(info.meeting_id.as_deref(), Some("rdm-nffa-jeu"));
}

#[test]
fn a_missing_meeting_url_yields_no_meeting_id() {
    let detail: BotDetailResponse =
        serde_json::from_str(r#"{ "id": "bot-1", "meeting_url": null, "status_changes": [] }"#)
            .expect("parses");

    assert_eq!(bot_detail_to_info(detail).meeting_id, None);
}

#[test]
fn a_bot_list_with_object_meeting_urls_parses() {
    let list: BotListResponse =
        serde_json::from_str(&format!(r#"{{ "results": [{BOT_DETAIL}] }}"#))
            .expect("the list shape parses");

    assert_eq!(list.results.len(), 1);
}

/// Captured from production on 2026-12-08 (ids changed): nobody admitted the bot.
const NEVER_ADMITTED: &str = r#"{
    "id": "9e9d8985-0000-0000-0000-000000000000",
    "meeting_url": { "meeting_id": "ndh-ngwz-uyh", "platform": "google_meet" },
    "recordings": [],
    "status_changes": [
        { "code": "joining_call", "message": null, "created_at": "2026-12-08T15:00:13Z", "sub_code": null },
        { "code": "in_waiting_room", "message": null, "created_at": "2026-12-08T15:00:14Z", "sub_code": null },
        { "code": "call_ended", "message": null, "created_at": "2026-12-08T15:20:15Z", "sub_code": "timeout_exceeded_waiting_room" },
        { "code": "done", "message": null, "created_at": "2026-12-08T15:20:15Z", "sub_code": null }
    ]
}"#;

/// Captured from production on 2026-12-08 (ids changed): the bot recorded the call.
const RECORDED: &str = r#"{
    "id": "66ec0780-0000-0000-0000-000000000000",
    "meeting_url": { "meeting_id": "abc-defg-hij", "platform": "google_meet" },
    "recordings": [
        {
            "id": "b09f8eee-0000-0000-0000-000000000000",
            "status": { "code": "done", "sub_code": null, "updated_at": "2026-12-08T17:30:16Z" },
            "started_at": "2026-12-08T17:09:57Z",
            "completed_at": "2026-12-08T17:30:16Z"
        }
    ],
    "status_changes": [
        { "code": "joining_call", "message": null, "created_at": "2026-12-08T17:09:13Z", "sub_code": null },
        { "code": "in_waiting_room", "message": null, "created_at": "2026-12-08T17:09:15Z", "sub_code": null },
        { "code": "in_call_not_recording", "message": null, "created_at": "2026-12-08T17:09:50Z", "sub_code": null },
        { "code": "in_call_recording", "message": null, "created_at": "2026-12-08T17:09:57Z", "sub_code": null },
        { "code": "call_ended", "message": null, "created_at": "2026-12-08T17:30:15Z", "sub_code": "timeout_exceeded_everyone_left" },
        { "code": "recording_done", "message": null, "created_at": "2026-12-08T17:30:16Z", "sub_code": null },
        { "code": "done", "message": null, "created_at": "2026-12-08T17:30:17Z", "sub_code": null }
    ]
}"#;

fn info_from(json: &str) -> recording_types::Info {
    bot_detail_to_info(serde_json::from_str(json).expect("the production shape parses"))
}

#[test]
fn a_bot_nobody_admitted_is_done_with_no_outputs_and_says_why() {
    let info = info_from(NEVER_ADMITTED);

    assert_eq!(info.status, recording_types::Status::Completed);
    assert!(info.outputs.is_empty());
    assert_eq!(
        info.end_reason.as_deref(),
        Some("timeout_exceeded_waiting_room")
    );
}

#[test]
fn the_waiting_room_code_maps_to_waiting_room() {
    let info = info_from(NEVER_ADMITTED);

    assert_eq!(
        info.status_history[1].status,
        recording_types::Status::WaitingRoom
    );
}

#[test]
fn a_bot_that_recorded_reports_its_finished_output() {
    let info = info_from(RECORDED);

    assert_eq!(info.outputs.len(), 1);
    assert_eq!(info.outputs[0].id, "b09f8eee-0000-0000-0000-000000000000");
    assert_eq!(info.outputs[0].status, recording_types::OutputStatus::Done);
}

#[test]
fn a_status_code_outside_the_lifecycle_does_not_hide_that_the_bot_is_done() {
    let info = info_from(
        r#"{ "id": "bot-1", "status_changes": [
            { "code": "done", "message": null, "created_at": "2026-12-08T15:20:15Z" },
            { "code": "analysis_done", "message": null, "created_at": "2026-12-08T15:21:00Z" }
        ] }"#,
    );

    assert_eq!(info.status, recording_types::Status::Completed);
}

#[test]
fn a_fatal_bot_is_failed_with_its_sub_code_as_the_error() {
    let info = info_from(
        r#"{ "id": "bot-1", "status_changes": [
            { "code": "joining_call", "message": null, "created_at": "2026-12-08T15:00:13Z" },
            { "code": "fatal", "message": null, "created_at": "2026-12-08T15:00:20Z", "sub_code": "meeting_not_found" }
        ] }"#,
    );

    assert_eq!(info.status, recording_types::Status::Failed);
    assert_eq!(info.error_message.as_deref(), Some("meeting_not_found"));
}

#[test]
fn recording_status_codes_map_to_what_became_of_the_recording() {
    let cases = [
        (Some("done"), recording_types::OutputStatus::Done),
        (Some("failed"), recording_types::OutputStatus::Failed),
        (Some("deleted"), recording_types::OutputStatus::Failed),
        (
            Some("processing"),
            recording_types::OutputStatus::InProgress,
        ),
        (None, recording_types::OutputStatus::InProgress),
    ];
    for (code, expected) in cases {
        assert_eq!(recall_output_status(code), expected, "code={code:?}");
    }
}

#[tokio::test]
async fn an_unknown_bot_is_not_found() {
    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("GET", "/bot/gone/")
        .with_status(404)
        .with_body(r#"{"detail":"Not found."}"#)
        .create_async()
        .await;
    let provider = Provider {
        client: tls::http_client_builder().build().expect("client builds"),
        download_client: tls::http_client_builder().build().expect("client builds"),
        base_url: server.url(),
    };

    let result = recording_bot::Provider::get_bot_status(&provider, "gone").await;

    assert!(matches!(result, Err(meeting_ai::Error::NotFound(_))));
}
