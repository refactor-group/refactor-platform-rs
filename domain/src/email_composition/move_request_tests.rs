//! What each move request email says, with a note and without one.

use super::*;
use crate::email_composition::Bodies;
use crate::test_utils::email_composition::{bodies, copy, move_declined, move_requested};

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

/// Whether `email`'s HTML and text each show a note from Alex.
fn shows_a_note(email: &impl Bodies) -> (bool, bool) {
    let (html, text) = bodies(email);
    (
        html.contains(">Note from Alex</p>"),
        text.contains("\nNote from Alex: "),
    )
}

#[test]
fn each_move_email_shows_the_note_only_when_there_is_one() {
    let without_note = MoveRequested {
        note: None,
        ..move_requested()
    };
    let without_answer_note = MoveDeclined {
        answer_note: None,
        ..move_declined()
    };

    assert_eq!(shows_a_note(&move_requested()), (true, true));
    assert_eq!(shows_a_note(&without_note), (false, false));
    assert_eq!(shows_a_note(&move_declined()), (true, true));
    assert_eq!(shows_a_note(&without_answer_note), (false, false));
}

#[test]
fn each_preheader_names_the_year_only_when_it_is_not_this_year() {
    let requested = copy(&MoveRequested {
        this_year: 2025,
        ..move_requested()
    });
    let declined = copy(&MoveDeclined {
        this_year: 2025,
        ..move_declined()
    });

    assert!(
        requested.contains("\nPreheader: Requested time: Thursday, March 5, 2026 at 2:00 PM."),
        "{requested}"
    );
    assert!(
        declined
            .contains("\nPreheader: Your coaching session stays on Wednesday, March 4, 2026 at"),
        "{declined}"
    );
}
