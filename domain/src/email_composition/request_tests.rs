//! What each request email says, for both kinds of request, with a note and without one.

use super::*;
use crate::test_utils::email_composition::{
    bodies, copy, move_declined, move_requested, session_request_declined, session_requested,
    shows_a_note,
};

#[test]
fn move_requested_copy() {
    insta::assert_snapshot!("move_requested_with_note", copy(&move_requested()));
    insta::assert_snapshot!(
        "move_requested_without_note",
        copy(&MoveRequested {
            note: None,
            ..move_requested()
        })
    );
}

#[test]
fn move_declined_copy() {
    insta::assert_snapshot!("move_declined_with_note", copy(&move_declined()));
    insta::assert_snapshot!(
        "move_declined_without_note",
        copy(&MoveDeclined {
            answer_note: None,
            ..move_declined()
        })
    );
}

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
fn each_request_email_shows_the_note_only_when_there_is_one() {
    let with_and_without = [
        (
            shows_a_note(&move_requested()),
            shows_a_note(&MoveRequested {
                note: None,
                ..move_requested()
            }),
        ),
        (
            shows_a_note(&move_declined()),
            shows_a_note(&MoveDeclined {
                answer_note: None,
                ..move_declined()
            }),
        ),
        (
            shows_a_note(&session_requested()),
            shows_a_note(&SessionRequested {
                note: None,
                ..session_requested()
            }),
        ),
        (
            shows_a_note(&session_request_declined()),
            shows_a_note(&SessionRequestDeclined {
                answer_note: None,
                ..session_request_declined()
            }),
        ),
    ];

    for (with_note, without_note) in with_and_without {
        assert_eq!(with_note, (true, true));
        assert_eq!(without_note, (false, false));
    }
}

#[test]
fn each_preheader_names_the_year_only_when_it_is_not_this_year() {
    let preheaders = |this_year| {
        [
            copy(&MoveRequested {
                this_year,
                ..move_requested()
            }),
            copy(&MoveDeclined {
                this_year,
                ..move_declined()
            }),
            copy(&SessionRequested {
                this_year,
                ..session_requested()
            }),
            copy(&SessionRequestDeclined {
                this_year,
                ..session_request_declined()
            }),
        ]
    };
    let expected = |year: &str| {
        [
            format!("\nPreheader: Requested time: Thursday, March 5{year} at 2:00 PM."),
            format!("\nPreheader: Your coaching session stays on Wednesday, March 4{year} at"),
            format!("\nPreheader: Alex asked for Thursday, March 5{year} at 2:00 PM (1 hour)."),
            format!("\nPreheader: Alex can't make Thursday, March 5{year} at 2:00 PM."),
        ]
    };

    for (this_year, year) in [(2026, ""), (2025, ", 2026")] {
        for (copy, preheader) in preheaders(this_year).iter().zip(expected(year)) {
            assert!(copy.contains(&preheader), "{copy}");
        }
    }
}

/// The requested start reads as a bold value and the note as plain text beneath it.
#[test]
fn each_html_shows_the_requested_start_bold_and_the_note_plain() {
    for (html, _) in [
        bodies(&move_requested()),
        bodies(&move_declined()),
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
