//! What the action-assigned and actions-due emails say, in every branch that changes their copy.

use super::*;
use crate::test_utils::email_composition::{
    action_assigned, actions_due, actions_due_with_earlier, bodies, copy,
};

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

#[test]
fn actions_due_copy() {
    insta::assert_snapshot!("actions_due_two", copy(&actions_due()));
    let mut one = actions_due();
    one.items.truncate(1);
    insta::assert_snapshot!("actions_due_one", copy(&one));
    insta::assert_snapshot!(
        "actions_due_with_earlier",
        copy(&actions_due_with_earlier())
    );
    insta::assert_snapshot!(
        "actions_due_with_earlier_and_more",
        copy(&ActionsDue {
            earlier_more: 3,
            ..actions_due_with_earlier()
        })
    );
}

#[test]
fn the_earlier_section_shows_only_when_there_are_earlier_actions() {
    for email in [actions_due(), actions_due_with_earlier()] {
        let (html, text) = bodies(&email);
        let shown = !email.earlier.is_empty();

        assert_eq!(
            html.contains("Still open from before your last session"),
            shown,
            "{html}"
        );
        assert_eq!(
            text.contains("Still open from before your last session"),
            shown,
            "{text}"
        );
    }
}

#[test]
fn more_earlier_actions_than_listed_are_counted() {
    for more in [0, 3] {
        let (html, text) = bodies(&ActionsDue {
            earlier_more: more,
            ..actions_due_with_earlier()
        });

        assert_eq!(
            html.contains("And 3 more in your actions."),
            more > 0,
            "{html}"
        );
        assert_eq!(
            text.contains("And 3 more in your actions."),
            more > 0,
            "{text}"
        );
    }
}

#[test]
fn a_due_actions_goal_is_named_only_when_it_serves_one() {
    for goal in [Some("Grow the team".to_string()), None] {
        let mut email = actions_due();
        email.items.truncate(1);
        email.items[0].goal = goal.clone();

        let (html, text) = bodies(&email);

        assert_eq!(
            html.contains("Goal: Grow the team"),
            goal.is_some(),
            "{html}"
        );
        assert_eq!(
            text.contains("Goal: Grow the team"),
            goal.is_some(),
            "{text}"
        );
    }
}
