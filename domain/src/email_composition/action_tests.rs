//! What the action-assigned email says, in every branch that changes its copy.

use super::*;
use crate::test_utils::email_composition::{action_assigned, bodies, copy};

#[test]
fn action_assigned_copy() {
    insta::assert_snapshot!("action_assigned_by_other", copy(&action_assigned()));
    insta::assert_snapshot!(
        "action_assigned_by_you",
        copy(&ActionAssigned {
            by: Actor::You,
            ..action_assigned()
        })
    );
    insta::assert_snapshot!(
        "action_assigned_undated_without_goal",
        copy(&ActionAssigned {
            due: None,
            goal: None,
            ..action_assigned()
        })
    );
}

#[test]
fn a_goal_is_named_only_when_the_action_serves_one() {
    for goal in [Some("Grow the team".to_string()), None] {
        let (html, text) = bodies(&ActionAssigned {
            goal: goal.clone(),
            ..action_assigned()
        });

        assert_eq!(html.contains(">Goal<"), goal.is_some(), "{html}");
        assert_eq!(
            text.contains("Goal: Grow the team"),
            goal.is_some(),
            "{text}"
        );
    }
}

#[test]
fn an_undated_action_says_it_has_no_due_date() {
    let (html, text) = bodies(&ActionAssigned {
        due: None,
        ..action_assigned()
    });

    assert!(html.contains("No due date"), "{html}");
    assert!(text.contains("Due: No due date"), "{text}");
    assert!(!text.contains("March 4"), "{text}");
}
