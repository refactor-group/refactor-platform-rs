//! What the suggested actions email says, in every branch that changes its copy.

use super::*;
use crate::test_utils::email_composition::{bodies, copy, parties, suggested_actions, when};

/// The sample's first item alone.
fn one_item() -> SuggestedActions {
    let sample = suggested_actions();
    SuggestedActions {
        items: sample.items[..1].to_vec(),
        ..sample
    }
}

#[test]
fn suggested_actions_copy() {
    insta::assert_snapshot!("suggested_actions_untitled", copy(&suggested_actions()));
    insta::assert_snapshot!(
        "suggested_actions_titled",
        copy(&SuggestedActions {
            title: Some("Quarterly planning".into()),
            ..suggested_actions()
        })
    );
    insta::assert_snapshot!(
        "suggested_actions_later",
        copy(&SuggestedActions {
            just_finished: false,
            ..suggested_actions()
        })
    );
    insta::assert_snapshot!(
        "suggested_actions_colleague",
        copy(&SuggestedActions {
            parties: Parties {
                session_label: "session",
                session_label_plural: "sessions",
                ..parties()
            },
            ..suggested_actions()
        })
    );
    insta::assert_snapshot!(
        "suggested_actions_one_for_nobody",
        copy(&SuggestedActions {
            items: vec![Item {
                owner: For::Nobody,
                ..one_item().items[0].clone()
            }],
            ..one_item()
        })
    );
}

#[test]
fn the_subject_counts_the_items() {
    assert_eq!(
        one_item().subject(),
        "1 suggested action from your session with Alex Smith"
    );
    assert_eq!(
        suggested_actions().subject(),
        "3 suggested actions from your session with Alex Smith"
    );
}

#[test]
fn each_owner_reads_as_the_recipient_sees_it() {
    for (owner, shown) in [
        (For::You, "For: You"),
        (For::Other, "For: Alex Smith"),
        (For::Both, "For: Both of you"),
        (For::Nobody, "For: No one yet"),
    ] {
        let email = SuggestedActions {
            items: vec![Item {
                owner,
                ..one_item().items[0].clone()
            }],
            ..one_item()
        };
        let (html, text) = bodies(&email);

        assert!(text.contains(shown), "{owner:?}: {text}");
        let value = shown.trim_start_matches("For: ");
        assert!(html.contains(&format!(">{value}<")), "{owner:?}: {html}");
    }
}

#[test]
fn each_due_reads_as_a_date_a_quoted_phrase_or_none() {
    for (due, shown) in [
        (
            Due::Date(when("Friday, March 6, 2026", "Fri, Mar 6", "12:00 PM")),
            "Due: Friday, March 6, 2026",
        ),
        (
            Due::Phrase("by next Friday".into()),
            "Due: \"by next Friday\"",
        ),
        (Due::None, "Due: No due date"),
    ] {
        let email = SuggestedActions {
            items: vec![Item {
                due: due.clone(),
                ..one_item().items[0].clone()
            }],
            ..one_item()
        };
        let (_, text) = bodies(&email);

        assert!(text.contains(shown), "{due:?}: {text}");
    }
}

#[test]
fn only_a_flagged_duplicate_names_the_action_it_may_repeat() {
    for duplicate_of in [Some("Pick the first roles to hire".to_string()), None] {
        let (html, text) = bodies(&SuggestedActions {
            items: vec![Item {
                duplicate_of: duplicate_of.clone(),
                ..one_item().items[0].clone()
            }],
            ..one_item()
        });

        assert_eq!(
            html.contains(">Possible duplicate of other action<"),
            duplicate_of.is_some(),
            "{html}"
        );
        assert_eq!(
            text.contains("Possible duplicate of other action: Pick the first roles to hire"),
            duplicate_of.is_some(),
            "{text}"
        );
    }
}
