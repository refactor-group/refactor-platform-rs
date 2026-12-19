//! What the action-assigned and actions-due emails say, in every branch that changes their copy.

use super::*;
use crate::test_utils::email_composition::{
    action_assigned, actions_due, actions_due_with_earlier, bodies, colleague_group, copy,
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
    insta::assert_snapshot!("actions_due_before_next_session", copy(&actions_due()));
    insta::assert_snapshot!(
        "actions_due_with_no_session_scheduled",
        copy(&ActionsDue {
            groups: vec![colleague_group()],
            ..actions_due()
        })
    );
    let mut two_people = actions_due();
    two_people.groups.push(colleague_group());
    insta::assert_snapshot!("actions_due_from_two_people", copy(&two_people));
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

/// Asserts both of `email`'s bodies contain `phrase` exactly when `said`.
fn assert_both_say(email: &ActionsDue, phrase: &str, said: bool) {
    let (html, text) = bodies(email);
    assert_eq!(html.contains(phrase), said, "{html}");
    assert_eq!(text.contains(phrase), said, "{text}");
}

#[test]
fn the_earlier_section_shows_only_when_there_are_earlier_actions() {
    for email in [actions_due(), actions_due_with_earlier()] {
        let shown = !email.earlier.is_empty();

        assert_both_say(&email, "Still open from before your last session", shown);
    }
}

#[test]
fn more_earlier_actions_than_listed_are_counted() {
    for more in [0, 3] {
        let email = ActionsDue {
            earlier_more: more,
            ..actions_due_with_earlier()
        };

        assert_both_say(&email, "And 3 more in your actions.", more > 0);
    }
}

#[test]
fn a_due_actions_goal_is_named_only_when_it_serves_one() {
    for goal in [Some("Grow the team".to_string()), None] {
        let mut email = actions_due();
        email.groups[0].items.truncate(1);
        email.groups[0].items[0].goal = goal.clone();

        assert_both_say(&email, "Goal: Grow the team", goal.is_some());
    }
}

/// [`actions_due`] with one group per name in `names`, the first holding `first_count` actions
/// and the rest one each.
fn due_from(names: &[&str], first_count: usize) -> ActionsDue {
    let sample = actions_due();
    let item = sample.groups[0].items[0].clone();
    let groups = names
        .iter()
        .enumerate()
        .map(|(index, name)| DueGroup {
            with: name.to_string(),
            items: vec![item.clone(); if index == 0 { first_count } else { 1 }],
            ..sample.groups[0].clone()
        })
        .collect();
    ActionsDue { groups, ..sample }
}

#[test]
fn the_subject_names_whose_sessions_the_actions_come_from() {
    for (names, first_count, subject) in [
        (
            &["Jim Hodapp"][..],
            1,
            "1 action due tomorrow from your session with Jim Hodapp",
        ),
        (
            &["Jim Hodapp"],
            2,
            "2 actions due tomorrow from your session with Jim Hodapp",
        ),
        (
            &["Jim Hodapp", "Caleb Bourg"],
            2,
            "3 actions due tomorrow from your sessions with Jim Hodapp and Caleb Bourg",
        ),
        (
            &["Jim Hodapp", "Caleb Bourg", "Alex Smith"],
            3,
            "5 actions due tomorrow from your sessions with Jim Hodapp, Caleb Bourg and 1 other",
        ),
        (
            &["Jim Hodapp", "Caleb Bourg", "Alex Smith", "Sam Lee"],
            1,
            "4 actions due tomorrow from your sessions with Jim Hodapp, Caleb Bourg and 2 others",
        ),
    ] {
        assert_eq!(due_from(names, first_count).subject(), subject);
    }
}
