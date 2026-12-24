//! What each session request email says, with a note and without one.

use super::*;
use crate::test_utils::email_composition::{
    bodies, copy, session_request_declined, session_requested, shows_a_note,
};

#[test]
fn session_requested_copy() {
    insta::assert_snapshot!("session_requested_with_note", copy(&session_requested()));
    insta::assert_snapshot!(
        "session_requested_without_note",
        copy(&SessionRequested {
            note: None,
            ..session_requested()
        })
    );
}

#[test]
fn session_request_declined_copy() {
    insta::assert_snapshot!(
        "session_request_declined_with_note",
        copy(&session_request_declined())
    );
    insta::assert_snapshot!(
        "session_request_declined_without_note",
        copy(&SessionRequestDeclined {
            answer_note: None,
            ..session_request_declined()
        })
    );
}

#[test]
fn each_session_request_email_shows_the_note_only_when_there_is_one() {
    let without_note = SessionRequested {
        note: None,
        ..session_requested()
    };
    let without_answer_note = SessionRequestDeclined {
        answer_note: None,
        ..session_request_declined()
    };

    assert_eq!(shows_a_note(&session_requested()), (true, true));
    assert_eq!(shows_a_note(&without_note), (false, false));
    assert_eq!(shows_a_note(&session_request_declined()), (true, true));
    assert_eq!(shows_a_note(&without_answer_note), (false, false));
}

#[test]
fn each_preheader_names_the_year_only_when_it_is_not_this_year() {
    let preheaders = |this_year| {
        (
            copy(&SessionRequested {
                this_year,
                ..session_requested()
            }),
            copy(&SessionRequestDeclined {
                this_year,
                ..session_request_declined()
            }),
        )
    };
    let (requested, declined) = preheaders(2026);
    let (requested_last_year, declined_last_year) = preheaders(2025);

    assert!(
        requested.contains("\nPreheader: Alex asked for Thursday, March 5 at 2:00 PM (1 hour)."),
        "{requested}"
    );
    assert!(
        declined.contains("\nPreheader: Alex can't make Thursday, March 5 at 2:00 PM."),
        "{declined}"
    );
    assert!(
        requested_last_year
            .contains("\nPreheader: Alex asked for Thursday, March 5, 2026 at 2:00 PM (1 hour)."),
        "{requested_last_year}"
    );
    assert!(
        declined_last_year.contains("\nPreheader: Alex can't make Thursday, March 5, 2026 at"),
        "{declined_last_year}"
    );
}

/// The requested start reads as a bold value and the note as plain text beneath it.
#[test]
fn each_html_shows_the_requested_start_bold_and_the_note_plain() {
    for (html, _) in [
        bodies(&session_requested()),
        bodies(&session_request_declined()),
    ] {
        assert!(
            html.contains(r#"<p class="value">Thursday, March 5, 2026 at 2:00 PM</p>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"<p class="value note">I have a "#),
            "{html}"
        );
    }
}
