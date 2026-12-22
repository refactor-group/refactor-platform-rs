//! Who can see, start and stop a session's meeting recording.
//!
//! Each test signs in as one kind of person, calls one of this module's routes against a
//! real database, and checks that the right people get through and everyone else is refused
//! with nothing changed.
//! `web/src/test_utils/README.md` describes the people and the database.

use axum::http::{Method, StatusCode};
use domain::meeting_recording::{self, EndReason, MeetingRecordingStatus};
use domain::organization;
use domain::test_utils::sqlite::fixture::{
    archive_organization, make_colleagues, seed_active_recording, set_google_meeting_url,
};
use domain::test_utils::sqlite::read_back::{recording_state, session_recordings};
use domain::test_utils::sqlite::{within_time_limit, Caller};
use domain::Id;
use serde_json::json;

use crate::test_utils::sqlite::{created_id, BotRequest, TestApp, NON_PARTICIPANTS};

const MEETING_URL: &str = "https://meet.google.com/abc-defg-hij";

/// The fixture app, with S1's meeting link stored as `MEETING_URL`.
async fn app_with_link() -> TestApp {
    let app = TestApp::new().await;
    set_google_meeting_url(app.db(), app.fixture.s1, MEETING_URL).await;
    app
}

/// Asserts each caller is refused every recording route on `session`, with no recording
/// written. The POST is refused before any bot is sent.
async fn assert_recording_refused(callers: &[Caller], session: impl Fn(&TestApp) -> Id) {
    let mut app = TestApp::new().await;
    let session = session(&app);
    let path = format!("/coaching_sessions/{session}/meeting_recording");
    let before = session_recordings(app.db(), session).await;

    for &caller in callers {
        for (method, body) in [
            (Method::GET, None),
            (
                Method::POST,
                Some(json!({ "meeting_url": "https://meet.google.com/abc-defg-hij" })),
            ),
            (Method::DELETE, None),
        ] {
            let (status, _) = app.expect(caller, method.clone(), &path, body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{caller:?} {method}");
        }
    }
    assert_eq!(session_recordings(app.db(), session).await, before);
}

/// TRN-18
#[tokio::test]
async fn participants_read_the_latest_recording() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let s1 = app.fixture.s1;
        let path = format!("/coaching_sessions/{s1}/meeting_recording");
        let expected = session_recordings(app.db(), s1).await;
        assert_eq!(expected.len(), 1);

        for caller in [Caller::Coach, Caller::Coachee] {
            assert_eq!(
                app.expect(caller, Method::GET, &path, None).await,
                (StatusCode::OK, expected.clone()),
                "{caller:?}"
            );
        }
    })
    .await;
}

#[tokio::test]
async fn the_recording_says_why_its_call_ended() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let s1 = app.fixture.s1;
        let path = format!("/coaching_sessions/{s1}/meeting_recording");
        let recording = session_recordings(app.db(), s1)
            .await
            .into_iter()
            .next()
            .expect("the fixture session has a recording");

        let unknown = app.send(Caller::Coach, Method::GET, &path, None).await;
        assert_eq!(
            unknown.body["data"]["end_reason"],
            json!(null),
            "{}",
            unknown.body
        );

        meeting_recording::record_call_end(app.db(), recording, None, EndReason::HostEnded)
            .await
            .expect("the call end is recorded");
        let known = app.send(Caller::Coach, Method::GET, &path, None).await;
        assert_eq!(
            known.body["data"]["end_reason"],
            json!("host_ended"),
            "{}",
            known.body
        );
    })
    .await;
}

/// MEET-08
#[tokio::test]
async fn a_recording_bot_goes_only_to_the_sessions_stored_https_link() {
    within_time_limit(async {
        let mut app = TestApp::new().await;
        let s1 = app.fixture.s1;
        let path = format!("/coaching_sessions/{s1}/meeting_recording");
        let before = session_recordings(app.db(), s1).await;
        let start = Some(json!({ "meeting_url": MEETING_URL }));

        let reply = app
            .send(Caller::Coach, Method::POST, &path, start.clone())
            .await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "no link");
        assert_eq!(
            reply.body["details"]["reason"], "no_meeting_link",
            "{}",
            reply.body
        );

        set_google_meeting_url(app.db(), s1, "http://meet.google.com/abc-defg-hij").await;
        let reply = app.send(Caller::Coach, Method::POST, &path, start).await;
        assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY, "http link");
        assert_eq!(reply.body["error"], "validation_error", "{}", reply.body);

        assert_eq!(app.take_bot_requests(), vec![]);
        assert_eq!(session_recordings(app.db(), s1).await, before);
    })
    .await;
}

/// TRN-19 and MEET-04
#[tokio::test]
async fn either_participant_starts_a_recording_bot() {
    within_time_limit(async {
        for caller in [Caller::Coach, Caller::Coachee] {
            // A fresh app each: a second start on the same session answers 409.
            let mut app = app_with_link().await;
            let s1 = app.fixture.s1;
            let path = format!("/coaching_sessions/{s1}/meeting_recording");
            let before = session_recordings(app.db(), s1).await;

            let reply = app
                .send(
                    caller,
                    Method::POST,
                    &path,
                    Some(json!({ "meeting_url": "https://elsewhere.example/j/1" })),
                )
                .await;

            assert_eq!(reply.status, StatusCode::OK, "{caller:?}");
            assert_eq!(reply.body["status_code"], 201, "{caller:?}");
            let recording = created_id(&reply);
            assert!(!before.contains(&recording), "{caller:?}");
            let requests = app.take_bot_requests();
            let [BotRequest::Create {
                bot_id,
                meeting_url,
                coaching_session_id,
            }] = requests.as_slice()
            else {
                panic!("{caller:?}: one bot sent, got {requests:?}");
            };
            assert_eq!(meeting_url, MEETING_URL, "{caller:?}");
            assert_eq!(coaching_session_id, &Some(s1.to_string()), "{caller:?}");
            assert_eq!(
                recording_state(app.db(), recording).await,
                Some((Some(bot_id.clone()), MeetingRecordingStatus::Pending)),
                "{caller:?}"
            );
            assert_eq!(
                session_recordings(app.db(), s1).await.len(),
                before.len() + 1,
                "{caller:?}"
            );
        }
    })
    .await;
}

/// TRN-19: in a colleague relationship, a start while the other colleague's bot is active is
/// refused before any bot is sent.
#[tokio::test]
async fn a_colleagues_start_is_refused_while_the_others_bot_is_active() {
    within_time_limit(async {
        let mut app = app_with_link().await;
        let (r1, s1) = (app.fixture.r1, app.fixture.s1);
        make_colleagues(app.db(), r1).await;
        seed_active_recording(app.db(), s1).await;
        let path = format!("/coaching_sessions/{s1}/meeting_recording");
        let before = session_recordings(app.db(), s1).await;

        let reply = app
            .send(
                Caller::Coachee,
                Method::POST,
                &path,
                Some(json!({ "meeting_url": MEETING_URL })),
            )
            .await;

        assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
        assert_eq!(
            reply.body["details"]["reason"], "recording_already_active",
            "{}",
            reply.body
        );
        assert_eq!(app.take_bot_requests(), vec![]);
        assert_eq!(session_recordings(app.db(), s1).await, before);
    })
    .await;
}

/// TRN-34: while one start's bot is being sent, the session reads its claim and a second
/// start is refused; exactly one bot goes out.
#[tokio::test]
async fn a_start_during_dispatch_sees_the_claim_and_sends_no_second_bot() {
    within_time_limit(async {
        let mut app = app_with_link().await;
        let (r1, s1) = (app.fixture.r1, app.fixture.s1);
        make_colleagues(app.db(), r1).await;
        let path = format!("/coaching_sessions/{s1}/meeting_recording");
        let start = Some(json!({ "meeting_url": MEETING_URL }));
        app.sign_in(Caller::Coach).await;
        app.sign_in(Caller::Coachee).await;
        let (reached, release) = app.hold_next_bot();

        let (first, (during, second)) = tokio::join!(
            app.send_signed_in(Caller::Coach, Method::POST, &path, start.clone()),
            async {
                reached
                    .await
                    .expect("the first start reaches the bot provider");
                let during = app
                    .send_signed_in(Caller::Coachee, Method::GET, &path, None)
                    .await;
                let second = app
                    .send_signed_in(Caller::Coachee, Method::POST, &path, start.clone())
                    .await;
                release.send(()).expect("the first start is waiting");
                (during, second)
            }
        );

        assert_eq!(first.status, StatusCode::OK, "{}", first.body);
        let claim = created_id(&first);
        assert_eq!(during.status, StatusCode::OK, "{}", during.body);
        assert_eq!(during.body["data"]["id"], claim.to_string());
        assert_eq!(during.body["data"]["status"], "pending");
        assert!(during.body["data"]["bot_id"].is_null(), "{}", during.body);
        assert_eq!(second.status, StatusCode::CONFLICT, "{}", second.body);
        assert_eq!(second.body["details"]["reason"], "recording_already_active");
        let requests = app.take_bot_requests();
        assert!(
            matches!(requests.as_slice(), [BotRequest::Create { .. }]),
            "one bot sent, got {requests:?}"
        );
        assert_eq!(session_recordings(app.db(), s1).await.len(), 2);
    })
    .await;
}

/// A start in an archived organization is refused before any recording is written or bot sent.
#[tokio::test]
async fn a_start_in_an_archived_organization_is_refused() {
    within_time_limit(async {
        let mut app = app_with_link().await;
        let (o1, s1) = (app.fixture.o1, app.fixture.s1);
        archive_organization(app.db(), o1, app.fixture.user(Caller::Admin)).await;
        let path = format!("/coaching_sessions/{s1}/meeting_recording");
        let before = session_recordings(app.db(), s1).await;

        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                &path,
                Some(json!({ "meeting_url": MEETING_URL })),
            )
            .await;

        assert_eq!(reply.status, StatusCode::CONFLICT, "{}", reply.body);
        assert_eq!(
            reply.body["error"], "organization_archived",
            "{}",
            reply.body
        );
        assert_eq!(app.take_bot_requests(), vec![]);
        assert_eq!(session_recordings(app.db(), s1).await, before);
    })
    .await;
}

/// Once its organization is unarchived, the same session starts a recording again.
#[tokio::test]
async fn a_start_succeeds_once_the_organization_is_unarchived() {
    within_time_limit(async {
        let mut app = app_with_link().await;
        let (o1, s1) = (app.fixture.o1, app.fixture.s1);
        archive_organization(app.db(), o1, app.fixture.user(Caller::Admin)).await;
        organization::unarchive(app.db(), o1)
            .await
            .expect("the organization is unarchived");
        let path = format!("/coaching_sessions/{s1}/meeting_recording");

        let reply = app
            .send(
                Caller::Coach,
                Method::POST,
                &path,
                Some(json!({ "meeting_url": MEETING_URL })),
            )
            .await;

        assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
        assert_eq!(reply.body["status_code"], 201, "{}", reply.body);
        let requests = app.take_bot_requests();
        assert!(
            matches!(requests.as_slice(), [BotRequest::Create { .. }]),
            "one bot sent, got {requests:?}"
        );
    })
    .await;
}

/// TRN-20
#[tokio::test]
async fn either_participant_stops_the_recording_bot() {
    within_time_limit(async {
        for caller in [Caller::Coach, Caller::Coachee] {
            let mut app = TestApp::new().await;
            let s1 = app.fixture.s1;
            let path = format!("/coaching_sessions/{s1}/meeting_recording");
            let bot_id = seed_active_recording(app.db(), s1).await;
            let before = session_recordings(app.db(), s1).await;

            let reply = app.send(caller, Method::DELETE, &path, None).await;

            assert_eq!(reply.status, StatusCode::OK, "{caller:?}");
            assert_eq!(
                app.take_bot_requests(),
                vec![BotRequest::Stop {
                    bot_id: bot_id.clone()
                }],
                "{caller:?}"
            );
            assert_eq!(
                recording_state(app.db(), created_id(&reply)).await,
                Some((Some(bot_id), MeetingRecordingStatus::Cancelled)),
                "{caller:?}"
            );
            assert_eq!(session_recordings(app.db(), s1).await, before, "{caller:?}");
        }
    })
    .await;
}

/// TRN-21
#[tokio::test]
async fn non_participants_cannot_reach_the_sessions_recording() {
    within_time_limit(assert_recording_refused(&NON_PARTICIPANTS, |b| {
        b.fixture.s1
    }))
    .await;
}

/// TRN-22
#[tokio::test]
async fn a_removed_coachee_cannot_reach_their_sessions_recording() {
    within_time_limit(assert_recording_refused(&[Caller::Removed], |b| {
        b.fixture.s3
    }))
    .await;
}
