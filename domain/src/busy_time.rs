//! When a user is busy: the times their sessions hold within a window, and nothing else.

use std::fmt;
use std::ops::Range;

use chrono::{NaiveDateTime, SubsecRound, TimeDelta};
use entity_api::{coaching_relationship, coaching_session, user};
use sea_orm::ConnectionTrait;
use serde::Serialize;
use utoipa::ToSchema;

use crate::coaching_sessions::Model as Session;
use crate::duration::MAX_DURATION_MINUTES;
use crate::error::Error;
use crate::search::visibility_for;
use crate::Id;

/// How far past now a window may reach.
pub const MAX_AHEAD: TimeDelta = TimeDelta::days(90);

/// The longest a window may span.
pub const MAX_SPAN: TimeDelta = TimeDelta::days(42);

/// Why a window was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowError {
    /// Nothing is left of the window once it is clamped to now and `MAX_AHEAD`.
    Empty,
    /// The clamped window spans more than `MAX_SPAN`.
    TooLong,
}

impl fmt::Display for WindowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WindowError::Empty => write!(
                f,
                "`to` must be later than both `from` and now, and `from` no more than {} days from now.",
                MAX_AHEAD.num_days()
            ),
            WindowError::TooLong => write!(
                f,
                "`from` to `to` must span no more than {} days.",
                MAX_SPAN.num_days()
            ),
        }
    }
}

impl std::error::Error for WindowError {}

/// A span of naive UTC time to find busy times in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    from: NaiveDateTime,
    to: NaiveDateTime,
}

impl Window {
    /// Clamps `from` up to `now`, to the whole second, and `to` down to `now + MAX_AHEAD`,
    /// then refuses an empty window or one longer than `MAX_SPAN`.
    pub fn new(
        from: NaiveDateTime,
        to: NaiveDateTime,
        now: NaiveDateTime,
    ) -> Result<Self, WindowError> {
        let now = now.trunc_subsecs(0);
        let window = Self {
            from: from.max(now),
            to: to.min(now + MAX_AHEAD),
        };
        match window.to - window.from {
            span if span <= TimeDelta::zero() => Err(WindowError::Empty),
            span if span > MAX_SPAN => Err(WindowError::TooLong),
            _ => Ok(window),
        }
    }

    /// Exactly `slot`, unclamped.
    fn over(slot: Range<NaiveDateTime>) -> Self {
        Self {
            from: slot.start,
            to: slot.end,
        }
    }

    pub fn from(&self) -> NaiveDateTime {
        self.from
    }

    pub fn to(&self) -> NaiveDateTime {
        self.to
    }

    /// The part of `start..end` inside the window, `None` when they don't overlap.
    pub fn trim(&self, start: NaiveDateTime, end: NaiveDateTime) -> Option<Block> {
        let block = Block {
            start: start.max(self.from),
            end: end.min(self.to),
        };
        (block.start < block.end).then_some(block)
    }

    /// Starts of every session that may overlap the window; the length cap it looks back by
    /// is enforced by the app, not the database.
    fn starts_that_may_overlap(&self) -> Range<NaiveDateTime> {
        self.from - TimeDelta::minutes(MAX_DURATION_MINUTES.into())..self.to
    }
}

/// One span of time the user is busy, naive UTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::busy_time::Block)]
pub struct Block {
    #[schema(example = "2026-12-23T15:00:00")]
    pub start: NaiveDateTime,
    #[schema(example = "2026-12-23T16:00:00")]
    pub end: NaiveDateTime,
}

/// A user's busy times within a window: the clamped window and its sorted, merged blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[schema(as = domain::busy_time::Report)]
pub struct Report {
    /// The window's start after clamping to now.
    #[schema(example = "2026-12-23T14:00:00")]
    pub from: NaiveDateTime,
    /// The window's end after clamping to `MAX_AHEAD` from now.
    #[schema(example = "2026-12-30T14:00:00")]
    pub to: NaiveDateTime,
    /// The busy spans inside the window, earliest first, none overlapping or touching.
    pub busy: Vec<Block>,
}

/// Proof that one user may see another's busy times; only [`may_view`] makes one.
#[derive(Debug, Clone)]
pub struct Viewer {
    caller_id: Id,
    user_id: Id,
}

/// A [`Viewer`] when `caller_id` and `user_id` are two people sharing a relationship while
/// both are still members of its organization, else `None`.
pub async fn may_view(
    db: &impl ConnectionTrait,
    caller_id: Id,
    user_id: Id,
) -> Result<Option<Viewer>, Error> {
    let shares = caller_id != user_id
        && coaching_relationship::exists_between_members(db, caller_id, user_id).await?;
    Ok(shares.then_some(Viewer { caller_id, user_id }))
}

/// The viewed user's busy times in `window`, leaving out `except_session_id` only when it is
/// a session the viewer shares with them.
pub async fn find(
    db: &impl ConnectionTrait,
    viewer: &Viewer,
    window: Window,
    except_session_id: Option<Id>,
) -> Result<Report, Error> {
    let (sessions, excluded) = viewed_sessions(db, viewer, window, except_session_id).await?;
    Ok(Report {
        from: window.from,
        to: window.to,
        busy: blocks(&sessions, &window, excluded),
    })
}

/// Whether the viewed user has a session overlapping `slot`, leaving out `except_session_id`
/// only when it is a session the viewer shares with them.
pub(crate) async fn is_busy(
    db: &impl ConnectionTrait,
    viewer: &Viewer,
    slot: Range<NaiveDateTime>,
    except_session_id: Option<Id>,
) -> Result<bool, Error> {
    let window = Window::over(slot);
    let (sessions, excluded) = viewed_sessions(db, viewer, window, except_session_id).await?;
    Ok(overlaps(&sessions, &window, excluded))
}

/// The viewed user's sessions that may overlap `window`, in every organization they may still
/// see, and `except_session_id` when it is a session the viewer shares with them.
async fn viewed_sessions(
    db: &impl ConnectionTrait,
    viewer: &Viewer,
    window: Window,
    except_session_id: Option<Id>,
) -> Result<(Vec<Session>, Option<Id>), Error> {
    let excluded = shared_session(db, viewer, except_session_id).await?;
    let user = user::find_by_id(db, viewer.user_id).await?;
    let sessions = coaching_session::find_by_user_starting_in(
        db,
        &visibility_for(&user),
        window.starts_that_may_overlap(),
    )
    .await?;
    Ok((sessions, excluded))
}

/// Whether any of `sessions` but `excluded` overlaps `window`; touching ends don't.
fn overlaps(sessions: &[Session], window: &Window, excluded: Option<Id>) -> bool {
    trimmed(sessions, window, excluded).next().is_some()
}

/// `session_id` when it is a session of a relationship the viewer and the viewed user share.
async fn shared_session(
    db: &impl ConnectionTrait,
    viewer: &Viewer,
    session_id: Option<Id>,
) -> Result<Option<Id>, Error> {
    let Some(id) = session_id else {
        return Ok(None);
    };
    let shared =
        coaching_session::is_between_members(db, id, viewer.caller_id, viewer.user_id).await?;
    Ok(shared.then_some(id))
}

/// `sessions` but `excluded`, trimmed to `window`, sorted, with overlapping or touching
/// blocks merged.
fn blocks(sessions: &[Session], window: &Window, excluded: Option<Id>) -> Vec<Block> {
    let mut trimmed: Vec<Block> = trimmed(sessions, window, excluded).collect();
    trimmed.sort_by_key(|block| block.start);
    trimmed.into_iter().fold(Vec::new(), |mut merged, block| {
        match merged.last_mut() {
            Some(last) if block.start <= last.end => last.end = last.end.max(block.end),
            _ => merged.push(block),
        }
        merged
    })
}

/// `sessions` but `excluded`, each trimmed to `window`, dropping those outside it.
fn trimmed<'a>(
    sessions: &'a [Session],
    window: &'a Window,
    excluded: Option<Id>,
) -> impl Iterator<Item = Block> + 'a {
    sessions
        .iter()
        .filter(move |session| Some(session.id) != excluded)
        .filter_map(|session| window.trim(session.date, session.ends_at()))
}

#[cfg(test)]
#[path = "busy_time_sqlite_tests.rs"]
mod sqlite_tests;

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::test_utils::model::session_in;

    /// 2027-01-04 09:00, now in every test.
    pub(super) fn now() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2027, 1, 4)
            .and_then(|day| day.and_hms_opt(9, 0, 0))
            .expect("a valid now")
    }

    /// `n` hours from [`now`].
    pub(super) fn hours(n: i64) -> NaiveDateTime {
        now() + TimeDelta::hours(n)
    }

    /// Hours 0 to 10 from now.
    fn window() -> Window {
        Window::new(hours(0), hours(10), now()).expect("a valid window")
    }

    fn session(start: NaiveDateTime, minutes: i16) -> Session {
        Session {
            date: start,
            duration_minutes: minutes,
            ..session_in(Id::new_v4(), Id::new_v4())
        }
    }

    fn block(start: NaiveDateTime, end: NaiveDateTime) -> Block {
        Block { start, end }
    }

    /// BUSY-12
    #[test]
    fn a_past_from_becomes_now() {
        let window = Window::new(hours(-5), hours(5), now()).expect("a valid window");
        assert_eq!((window.from(), window.to()), (now(), hours(5)));
    }

    /// BUSY-12
    #[test]
    fn a_from_clamped_to_now_drops_its_sub_seconds() {
        let now_with_nanos = now() + TimeDelta::nanoseconds(123_456_789);
        let window = Window::new(hours(-5), hours(5), now_with_nanos).expect("a valid window");
        assert_eq!(window.from(), now());
    }

    /// BUSY-13
    #[test]
    fn a_to_past_the_horizon_becomes_the_horizon() {
        let window = Window::new(
            now() + TimeDelta::days(80),
            now() + TimeDelta::days(100),
            now(),
        )
        .expect("a valid window");
        assert_eq!(window.to(), now() + MAX_AHEAD);
    }

    /// BUSY-16
    #[test]
    fn a_to_not_after_the_clamped_from_is_refused() {
        assert_eq!(
            Window::new(hours(-5), hours(-1), now()),
            Err(WindowError::Empty)
        );
    }

    /// BUSY-14
    #[test]
    fn a_window_of_exactly_the_longest_span_is_accepted() {
        assert!(Window::new(hours(0), now() + MAX_SPAN, now()).is_ok());
    }

    /// BUSY-14
    #[test]
    fn a_window_a_minute_longer_than_the_longest_span_is_refused() {
        assert_eq!(
            Window::new(hours(0), now() + MAX_SPAN + TimeDelta::minutes(1), now()),
            Err(WindowError::TooLong)
        );
    }

    /// BUSY-19
    #[test]
    fn a_session_that_started_before_the_window_is_trimmed_to_its_start() {
        let sessions = [session(hours(-1), 120)];
        assert_eq!(
            blocks(&sessions, &window(), None),
            [block(hours(0), hours(1))]
        );
    }

    /// BUSY-19
    #[test]
    fn a_session_running_past_the_window_is_trimmed_to_its_end() {
        let sessions = [session(hours(9), 120)];
        assert_eq!(
            blocks(&sessions, &window(), None),
            [block(hours(9), hours(10))]
        );
    }

    /// BUSY-19
    #[test]
    fn a_session_ending_as_the_window_starts_is_left_out() {
        let sessions = [session(hours(-1), 60)];
        assert_eq!(blocks(&sessions, &window(), None), []);
    }

    /// BUSY-18
    #[test]
    fn overlapping_sessions_merge() {
        let sessions = [session(hours(1), 120), session(hours(2), 120)];
        assert_eq!(
            blocks(&sessions, &window(), None),
            [block(hours(1), hours(4))]
        );
    }

    /// BUSY-18
    #[test]
    fn touching_sessions_merge() {
        let sessions = [session(hours(1), 60), session(hours(2), 60)];
        assert_eq!(
            blocks(&sessions, &window(), None),
            [block(hours(1), hours(3))]
        );
    }

    /// BUSY-18
    #[test]
    fn sessions_with_a_gap_stay_apart() {
        let sessions = [session(hours(1), 60), session(hours(3), 60)];
        assert_eq!(
            blocks(&sessions, &window(), None),
            [block(hours(1), hours(2)), block(hours(3), hours(4))]
        );
    }

    /// BUSY-20
    #[test]
    fn the_excluded_session_is_dropped_but_one_overlapping_it_stays() {
        let (excluded, overlapping) = (session(hours(1), 120), session(hours(2), 60));
        assert_eq!(
            blocks(
                &[excluded.clone(), overlapping],
                &window(),
                Some(excluded.id)
            ),
            [block(hours(2), hours(3))]
        );
    }

    /// REQ-31
    #[test]
    fn a_slot_overlapping_a_session_is_busy() {
        let sessions = [session(hours(2), 60)];
        assert!(overlaps(
            &sessions,
            &Window::over(hours(1)..hours(2) + TimeDelta::minutes(1)),
            None
        ));
        assert!(overlaps(
            &sessions,
            &Window::over(hours(3) - TimeDelta::minutes(1)..hours(4)),
            None
        ));
    }

    /// REQ-31
    #[test]
    fn a_slot_touching_a_session_is_free() {
        let sessions = [session(hours(2), 60)];
        assert!(!overlaps(
            &sessions,
            &Window::over(hours(1)..hours(2)),
            None
        ));
        assert!(!overlaps(
            &sessions,
            &Window::over(hours(3)..hours(4)),
            None
        ));
    }

    /// MOVE-26
    #[test]
    fn the_excluded_session_leaves_a_slot_free_but_one_overlapping_it_does_not() {
        let sessions = [session(hours(1), 120), session(hours(2), 60)];
        let excluded = Some(sessions[0].id);
        assert!(!overlaps(
            &sessions[..1],
            &Window::over(hours(1)..hours(3)),
            excluded
        ));
        assert!(overlaps(
            &sessions,
            &Window::over(hours(1)..hours(3)),
            excluded
        ));
    }

    /// BUSY-18
    #[test]
    fn blocks_are_sorted_though_sessions_are_not() {
        let sessions = [session(hours(5), 60), session(hours(1), 60)];
        assert_eq!(
            blocks(&sessions, &window(), None),
            [block(hours(1), hours(2)), block(hours(5), hours(6))]
        );
    }
}
