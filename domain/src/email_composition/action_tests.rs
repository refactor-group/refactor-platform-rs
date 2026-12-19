//! What the action-assigned and actions-due emails say, in every branch that changes their copy.

use super::*;
use crate::test_utils::email_composition::{
    action_assigned, actions_due, actions_due_with_earlier, bodies, colleague_group, copy, when,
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
        copy(&not_started_with_more(3))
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

/// [`actions_due_with_earlier`], with `more` not started actions beyond those listed.
fn not_started_with_more(more: u64) -> ActionsDue {
    let mut email = actions_due_with_earlier();
    email.earlier[1].more = more;
    email
}

#[test]
fn more_earlier_actions_than_listed_are_counted_in_their_own_section() {
    for more in [0, 3] {
        let email = not_started_with_more(more);
        assert_both_say(&email, "And 3 more in your actions.", more > 0);

        let (_, text) = bodies(&email);
        let more_at = text.find("And 3 more").unwrap_or(usize::MAX);
        let between =
            |a: &str, b: &str| text.find(a) < Some(more_at) && Some(more_at) < text.find(b);
        assert_eq!(between("Not started:", "On hold:"), more > 0, "{text}");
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
            "1 action due tomorrow from your coaching session with Jim Hodapp",
        ),
        (
            &["Jim Hodapp"],
            2,
            "2 actions due tomorrow from your coaching session with Jim Hodapp",
        ),
        (
            &["Jim Hodapp", "Caleb Bourg"],
            2,
            "3 actions due tomorrow from your coaching sessions with Jim Hodapp and Caleb Bourg",
        ),
        (
            &["Jim Hodapp", "Caleb Bourg", "Alex Smith"],
            3,
            "5 actions due tomorrow from your coaching sessions with Jim Hodapp, Caleb Bourg and 1 other",
        ),
        (
            &["Jim Hodapp", "Caleb Bourg", "Alex Smith", "Sam Lee"],
            1,
            "4 actions due tomorrow from your coaching sessions with Jim Hodapp, Caleb Bourg and 2 others",
        ),
    ] {
        assert_eq!(due_from(names, first_count).subject(), subject);
    }
}

#[test]
fn the_subject_uses_each_kinds_session_label_and_plain_sessions_when_they_differ() {
    let colleague = ActionsDue {
        groups: vec![colleague_group()],
        ..actions_due()
    };
    assert_eq!(
        colleague.subject(),
        "1 action due tomorrow from your session with Sam Lee"
    );

    let mut mixed = actions_due();
    mixed.groups.push(colleague_group());
    assert_eq!(
        mixed.subject(),
        "3 actions due tomorrow from your sessions with Alex Smith and Sam Lee"
    );
}

/// [`actions_due`] due on `due`, with its next session on `next`, both like
/// `Friday, January 1, 2027`, at a time when it is `this_year`.
fn due_on(due: &str, next: &str, this_year: i32) -> ActionsDue {
    let mut email = ActionsDue {
        due: when(due, "", ""),
        this_year,
        ..actions_due()
    };
    email.groups[0].next = Some(when(next, "", "10:00 AM"));
    email
}

#[test]
fn dates_in_the_current_year_leave_the_year_out() {
    let (_, text) = bodies(&due_on(
        "Sunday, December 20, 2026",
        "Tuesday, December 22, 2026",
        2026,
    ));

    assert!(
        text.contains("is Tuesday, December 22 at 10:00 AM. Before then, 2 actions are due tomorrow, Sunday, December 20."),
        "{text}"
    );
}

#[test]
fn a_next_session_in_the_new_year_shows_its_year_and_only_its_own() {
    let (_, text) = bodies(&due_on(
        "Thursday, December 31, 2026",
        "Saturday, January 2, 2027",
        2026,
    ));

    assert!(
        text.contains("is Saturday, January 2, 2027 at 10:00 AM. Before then, 2 actions are due tomorrow, Thursday, December 31."),
        "{text}"
    );
}

#[test]
fn a_due_date_on_new_years_day_shows_its_year() {
    let (_, text) = bodies(&due_on(
        "Friday, January 1, 2027",
        "Saturday, January 2, 2027",
        2026,
    ));

    assert!(
        text.contains("2 actions are due tomorrow, Friday, January 1, 2027."),
        "{text}"
    );
}

#[test]
fn the_html_intro_bolds_how_many_are_due_in_both_forms() {
    let mut email = actions_due();
    email.groups.push(colleague_group());

    let (html, _) = bodies(&email);

    assert!(
        html.contains("Before then, <strong>2 actions are due</strong> tomorrow, <strong>Wednesday, March 4</strong>."),
        "{html}"
    );
    assert!(
        html.contains("<strong>1 action is due</strong> tomorrow, <strong>Wednesday, March 4</strong>, from your sessions with <strong>Sam Lee</strong>."),
        "{html}"
    );
}

#[test]
fn an_older_action_from_another_year_shows_its_year() {
    let mut email = actions_due_with_earlier();
    email.earlier[0].items[0].due = when("Monday, December 22, 2025", "Mon, Dec 22", "5:00 PM");

    let (html, text) = bodies(&email);

    for body in [&html, &text] {
        assert!(body.contains("Due Mon, Dec 22, 2025 ·"), "{body}");
        assert!(body.contains("Due Tue, Feb 24 ·"), "{body}");
    }
}
