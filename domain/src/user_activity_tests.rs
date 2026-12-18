//! What the recorder keeps per user between flushes.

use chrono::{TimeZone, Utc};
use sea_orm::prelude::DateTimeWithTimeZone;

use super::*;

/// A fixed instant `hour` hours into 2026-12-01, UTC.
fn at(hour: u32) -> DateTimeWithTimeZone {
    Utc.with_ymd_and_hms(2026, 12, 1, hour, 0, 0)
        .single()
        .expect("the instant is valid")
        .into()
}

/// The one pending entry, taken from `recorder`.
fn only_entry(recorder: &Recorder) -> Activity {
    let taken = recorder.take();
    assert_eq!(taken.len(), 1, "one entry per user: {taken:?}");
    taken[0]
}

#[test]
fn a_later_request_moves_activity_forward() {
    let (recorder, user_id) = (Recorder::default(), Id::new_v4());

    recorder.saw(user_id, at(1));
    recorder.saw(user_id, at(2));

    let entry = only_entry(&recorder);
    assert_eq!(entry.active_at, at(2));
    assert_eq!(entry.logged_in_at, None);
}

#[test]
fn an_earlier_request_noted_later_keeps_the_later_activity() {
    let (recorder, user_id) = (Recorder::default(), Id::new_v4());

    recorder.saw(user_id, at(2));
    recorder.saw(user_id, at(1));

    assert_eq!(only_entry(&recorder).active_at, at(2));
}

#[test]
fn a_request_after_a_login_keeps_the_login() {
    let (recorder, user_id) = (Recorder::default(), Id::new_v4());

    recorder.logged_in(user_id, at(1));
    recorder.saw(user_id, at(2));

    let entry = only_entry(&recorder);
    assert_eq!(entry.active_at, at(2));
    assert_eq!(entry.logged_in_at, Some(at(1)));
}

#[test]
fn take_empties_the_recorder() {
    let recorder = Recorder::default();
    recorder.saw(Id::new_v4(), at(1));

    recorder.take();

    assert!(recorder.take().is_empty());
}

#[test]
fn a_restore_merges_with_what_was_noted_since() {
    let (recorder, user_id) = (Recorder::default(), Id::new_v4());
    recorder.saw(user_id, at(2));

    recorder.restore(vec![Activity {
        user_id,
        active_at: at(1),
        logged_in_at: Some(at(1)),
    }]);

    let entry = only_entry(&recorder);
    assert_eq!(entry.active_at, at(2));
    assert_eq!(entry.logged_in_at, Some(at(1)));
}
