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
        (For::You, "For you · Due Fri, Mar 6"),
        (For::Other, "For Alex · Due Fri, Mar 6"),
        (For::Both, "For both of you · Due Fri, Mar 6"),
        (For::Nobody, "Not assigned yet · Due Fri, Mar 6"),
    ] {
        let (html, text) = bodies(&one(|item| item.owner = owner));

        assert!(text.contains(&format!("  {shown}\n")), "{owner:?}: {text}");
        assert!(html.contains(&format!(">{shown}<")), "{owner:?}: {html}");
    }
}

#[test]
fn another_with_the_recipients_first_name_is_named_in_full() {
    let mut email = one(|item| item.owner = For::Other);
    email.parties.other.first_name = email.parties.recipient.first_name.clone();

    let (html, text) = bodies(&email);

    assert!(text.contains("  For Alex Smith · Due"), "{text}");
    assert!(html.contains(">For Alex Smith · Due"), "{html}");
}

#[test]
fn only_a_flagged_duplicate_names_the_action_it_may_repeat() {
    for duplicate_of in [Some("Pick the first roles to hire".to_string()), None] {
        let (html, text) = bodies(&one(|item| item.duplicate_of = duplicate_of.clone()));

        assert_eq!(
            html.contains(">Possible duplicate of “Pick the first roles to hire”<"),
            duplicate_of.is_some(),
            "{html}"
        );
        assert_eq!(
            text.contains("Possible duplicate of \"Pick the first roles to hire\""),
            duplicate_of.is_some(),
            "{text}"
        );
    }
}
