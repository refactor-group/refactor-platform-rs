//! What the suggested actions email says, in every branch that changes its copy.

use super::*;
use crate::test_utils::email_composition::{bodies, copy, parties, suggested_actions};

/// The sample's first item alone, changed by `change`.
fn one(change: impl FnOnce(&mut Item)) -> SuggestedActions {
    let sample = suggested_actions();
    let mut item = sample.items[0].clone();
    change(&mut item);
    SuggestedActions {
        items: vec![item],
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
        copy(&one(|item| item.owner = For::Nobody))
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
        let (html, text) = bodies(&one(|item| item.owner = owner));

        assert!(text.contains(shown), "{owner:?}: {text}");
        let value = shown.trim_start_matches("For: ");
        assert!(html.contains(&format!(">{value}<")), "{owner:?}: {html}");
    }
}

#[test]
fn only_a_flagged_duplicate_names_the_action_it_may_repeat() {
    for duplicate_of in [Some("Pick the first roles to hire".to_string()), None] {
        let (html, text) = bodies(&one(|item| item.duplicate_of = duplicate_of.clone()));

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
