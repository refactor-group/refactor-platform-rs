//! What the tests of every request table share: fixtures, and the coach notice and decline
//! test bodies each table runs against its own [`Scene`].

use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeDelta, Utc};
use entity_api::request::{self, Table};
use sea_orm::{ConnectionTrait, DatabaseConnection, Iterable};
use service::config::Config;

use crate::coaching_relationship_kind::Seat;
use crate::email_composition::Email;
use crate::emails::RequestEmails;
use crate::error::Error;
use crate::request::{notify_coach, CoachNotice};
use crate::requests::{Pending, Request, Status};
use crate::test_utils::config::composing;
use crate::test_utils::email_outbox::{only_relationship_email, only_row, relationship_emails};
use crate::test_utils::jobs::pending_reschedule_tick;
use crate::test_utils::sqlite::fixture::{
    archive_organization, remove_requester_roles_on_decline, remove_roles, set_request_column,
    set_requested_start,
};
use crate::test_utils::sqlite::refusal_reason;
use crate::Id;

/// Every status a request can end in.
pub(crate) fn ended() -> Vec<Status> {
    Status::iter()
        .filter(|status| *status != Status::Pending)
        .collect()
}

/// How long a request waits before its coach is owed an email, in the coach notice tests.
pub(crate) const SETTLE: TimeDelta = TimeDelta::minutes(10);

/// Older than [`SETTLE`] and the sweep's default settle period, so a request made this long
/// ago is owed its email.
pub(crate) const PAST_THE_SETTLE: TimeDelta = TimeDelta::minutes(11);

/// `request`, which must be pending, as a [`Pending`].
pub(crate) fn pending<R: Request>(request: R) -> Pending<R> {
    Pending::verify(request).expect("the request is pending")
}

/// One relationship, both participants members of its organization, and a place in it for
/// requests of one table, as the shared bodies below arrange them.
pub(crate) trait Scene {
    /// The table's request row.
    type Request: CoachNotice;
    /// The reason a decline of an ended request is refused with.
    const NOT_PENDING: &'static str;

    fn db(&self) -> &DatabaseConnection;
    fn organization_id(&self) -> Id;
    fn relationship_id(&self) -> Id;
    fn coach(&self) -> Id;
    /// Who makes every request.
    fn coachee(&self) -> Id;

    /// Who sits in `seat`.
    fn participant(&self, seat: Seat) -> Id {
        match seat {
            Seat::CoachId => self.coach(),
            Seat::CoacheeId => self.coachee(),
        }
    }

    /// The coachee's request in `status`, seeded `ago` before now.
    async fn made(&self, status: Status, ago: TimeDelta) -> Id;
    /// The coachee's pending request, asked through the domain.
    async fn asked(&self) -> Id;
    /// The coach declines request `id` with `note`; returns the status it is left in.
    async fn decline(&self, id: Id, note: Option<String>) -> Result<Status, Error>;
    /// The coachee withdraws request `id`.
    async fn withdraw(&self, id: Id);
    /// When request `id`'s coach was recorded emailed.
    async fn coach_notified_at(&self, id: Id) -> Option<DateTime<FixedOffset>>;

    /// Records request `id`'s coach emailed at `at`.
    async fn set_coach_notified_at(&self, id: Id, at: DateTime<FixedOffset>) {
        set_request_column::<TableOf<Self>>(
            self.db(),
            id,
            TableOf::<Self>::coach_notified_at_column(),
            Some(at),
        )
        .await;
    }

    /// Moves request `id` to `status`, with no checks.
    async fn set_status(&self, id: Id, status: Status) {
        set_request_column::<TableOf<Self>>(
            self.db(),
            id,
            TableOf::<Self>::status_column(),
            status,
        )
        .await;
    }
}

/// The table `S`'s requests are stored in.
type TableOf<S> = <<S as Scene>::Request as CoachNotice>::Table;

/// The outbox kind of the email asking `R`'s coach.
pub(crate) fn requested_kind<R: RequestEmails>() -> &'static str {
    <R::Requested as Email>::KIND
}

/// The outbox kind of the email declining `R`.
fn declined_kind<R: RequestEmails>() -> &'static str {
    <R::Declined as Email>::KIND
}

/// The recipient and HTML of each email of `kind` in the scene's relationship.
async fn emails<S: Scene>(s: &S, kind: &str) -> Vec<(Id, String)> {
    relationship_emails(s.db(), s.relationship_id(), kind).await
}

/// The recipient and HTML of each email asking the coach of `R`s in relationship
/// `relationship_id`.
pub(crate) async fn requested_emails<R: RequestEmails>(
    db: &DatabaseConnection,
    relationship_id: Id,
) -> Vec<(Id, String)> {
    relationship_emails(db, relationship_id, requested_kind::<R>()).await
}

/// Up to `limit` `R`s whose coach is owed an email at `now`, oldest first.
pub(crate) async fn due_at<R: CoachNotice>(
    db: &DatabaseConnection,
    now: NaiveDateTime,
    limit: u64,
) -> Vec<Id> {
    request::find_due_coach_notices::<R::Table>(db, now, SETTLE, limit)
        .await
        .expect("the due notices read")
}

/// The `R`s whose coach is owed an email now.
pub(crate) async fn due<R: CoachNotice>(db: &DatabaseConnection) -> Vec<Id> {
    due_at::<R>(db, Utc::now().naive_utc(), 10).await
}

/// Whether `R` `id`'s coach is owed an email now.
async fn owed<R: CoachNotice>(db: &DatabaseConnection, id: Id) -> bool {
    request::is_coach_notice_owed::<R::Table>(db, id, Utc::now().naive_utc())
        .await
        .expect("the notice reads")
}

/// One tick of the pending reschedule sweep under `config`; how many it handled of those it
/// tried.
pub(crate) async fn sweep_with(db: &DatabaseConnection, config: Config) -> (u64, u64) {
    pending_reschedule_tick(db.clone(), config).await.1
}

/// One tick of the pending reschedule sweep on a stack that composes email.
pub(crate) async fn sweep(db: &DatabaseConnection) -> (u64, u64) {
    sweep_with(db, composing()).await
}

/// Emails `R` `id`'s coach as the sweep would, past its owed read.
pub(crate) async fn notify<R: CoachNotice>(db: &DatabaseConnection, id: Id) {
    notify_coach::<R>(db, &composing(), id)
        .await
        .expect("the coach notice is handled");
}

/// Asserts that request `id`'s coach was neither emailed nor recorded emailed.
pub(crate) async fn assert_not_emailed<S: Scene>(s: &S, id: Id) {
    assert_eq!(
        requested_emails::<S::Request>(s.db(), s.relationship_id()).await,
        Vec::new()
    );
    assert_eq!(s.coach_notified_at(id).await, None);
}

pub(crate) async fn an_ended_request_is_not_due<S: Scene>(s: &S) {
    for status in ended() {
        s.made(status, TimeDelta::hours(1)).await;
    }

    assert_eq!(due::<S::Request>(s.db()).await, Vec::<Id>::new());
}

pub(crate) async fn a_request_inside_the_settle_is_not_emailed_yet<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, TimeDelta::seconds(5)).await;

    assert_eq!(sweep(s.db()).await, (0, 0));
    assert_not_emailed(s, request).await;
}

/// Ended in `status` between the owed read and the write.
pub(crate) async fn a_request_that_ended_before_its_write_is_not_emailed<S: Scene>(
    s: &S,
    status: Status,
) {
    let request = s.made(Status::Pending, PAST_THE_SETTLE).await;
    assert_eq!(due::<S::Request>(s.db()).await, vec![request]);

    s.set_status(request, status).await;
    notify::<S::Request>(s.db(), request).await;

    assert_not_emailed(s, request).await;
}

pub(crate) async fn a_request_whose_requested_start_passed_is_not_emailed<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, PAST_THE_SETTLE).await;
    set_requested_start::<TableOf<S>>(
        s.db(),
        request,
        Utc::now().naive_utc() - TimeDelta::hours(1),
    )
    .await;

    assert_eq!(sweep(s.db()).await, (0, 0));
    notify::<S::Request>(s.db(), request).await;

    assert_not_emailed(s, request).await;
}

/// The participant in seat `left` left the organization.
pub(crate) async fn a_request_is_not_emailed_once_a_participant_left_the_organization<S: Scene>(
    s: &S,
    left: Seat,
) {
    let request = s.made(Status::Pending, PAST_THE_SETTLE).await;
    remove_roles(s.db(), s.participant(left), s.organization_id()).await;

    notify::<S::Request>(s.db(), request).await;

    assert_not_emailed(s, request).await;
}

/// The participant in seat `left` left the organization.
pub(crate) async fn a_request_is_not_due_once_a_participant_left_the_organization<S: Scene>(
    s: &S,
    left: Seat,
) {
    s.made(Status::Pending, TimeDelta::hours(1)).await;

    remove_roles(s.db(), s.participant(left), s.organization_id()).await;

    assert_eq!(due::<S::Request>(s.db()).await, Vec::<Id>::new());
}

pub(crate) async fn a_request_is_owed_until_its_coach_is_marked_emailed<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, TimeDelta::hours(1)).await;
    assert!(owed::<S::Request>(s.db(), request).await);

    request::mark_coach_notified::<TableOf<S>>(s.db(), request)
        .await
        .expect("the coach is marked emailed");

    assert!(!owed::<S::Request>(s.db(), request).await);
    assert_eq!(due::<S::Request>(s.db()).await, Vec::<Id>::new());
}

pub(crate) async fn a_request_in_an_archived_organization_is_not_emailed<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, PAST_THE_SETTLE).await;
    archive_organization(s.db(), s.organization_id(), s.coach()).await;

    notify::<S::Request>(s.db(), request).await;

    assert_not_emailed(s, request).await;
}

pub(crate) async fn a_request_is_not_due_once_its_organization_is_archived<S: Scene>(s: &S) {
    s.made(Status::Pending, TimeDelta::hours(1)).await;

    archive_organization(s.db(), s.organization_id(), s.coach()).await;

    assert_eq!(due::<S::Request>(s.db()).await, Vec::<Id>::new());
}

pub(crate) async fn marking_the_coach_emailed_stamps_once<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, TimeDelta::hours(1)).await;

    request::mark_coach_notified::<TableOf<S>>(s.db(), request)
        .await
        .expect("the coach is marked emailed");
    let first = s.coach_notified_at(request).await;
    let again = request::mark_coach_notified::<TableOf<S>>(s.db(), request)
        .await
        .map_err(Error::from)
        .expect_err("the coach is marked emailed only once");

    assert!(first.is_some());
    assert!(again.is_not_found(), "{again:?}");
    assert_eq!(s.coach_notified_at(request).await, first);
}

pub(crate) async fn marking_the_coach_emailed_refuses_a_request_that_ended<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, TimeDelta::hours(1)).await;

    s.withdraw(request).await;
    let refused = request::mark_coach_notified::<TableOf<S>>(s.db(), request)
        .await
        .map_err(Error::from)
        .expect_err("an ended request is not marked");

    assert!(refused.is_not_found(), "{refused:?}");
    assert_eq!(s.coach_notified_at(request).await, None);
}

pub(crate) async fn with_no_email_to_compose_no_coach_is_emailed_or_marked<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, PAST_THE_SETTLE).await;

    assert_eq!(sweep_with(s.db(), Config::default()).await, (0, 0));

    assert_not_emailed(s, request).await;
}

/// The migration marks every request that existed before it handled, so none is emailed.
pub(crate) async fn a_request_already_marked_handled_is_never_emailed<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, TimeDelta::days(1)).await;
    let handled_at = (Utc::now() - TimeDelta::hours(1)).fixed_offset();
    s.set_coach_notified_at(request, handled_at).await;

    assert_eq!(sweep(s.db()).await, (0, 0));
    notify::<S::Request>(s.db(), request).await;

    assert_eq!(
        requested_emails::<S::Request>(s.db(), s.relationship_id()).await,
        Vec::new()
    );
    assert_eq!(s.coach_notified_at(request).await, Some(handled_at));
}

pub(crate) async fn a_database_failure_leaves_the_request_owed<S: Scene>(s: &S) {
    let request = s.made(Status::Pending, PAST_THE_SETTLE).await;
    s.db()
        .execute_unprepared("DROP TABLE refactor_platform.email_outbox")
        .await
        .expect("the outbox is dropped");

    notify_coach::<S::Request>(s.db(), &composing(), request)
        .await
        .expect_err("the outbox write fails");

    assert_eq!(s.coach_notified_at(request).await, None);
    assert_eq!(due::<S::Request>(s.db()).await, vec![request]);
}

pub(crate) async fn declining_emails_the_requester_alone_the_note_escaped_with_no_deadline<
    S: Scene,
>(
    s: &S,
) {
    let request = s.asked().await;

    s.decline(request, Some("<b>That week</b> is full".into()))
        .await
        .expect("the coach declines");

    let (recipient, html) =
        only_relationship_email(s.db(), s.relationship_id(), declined_kind::<S::Request>()).await;
    assert_eq!(recipient, s.coachee());
    assert!(
        html.contains("&lt;b&gt;That week&lt;/b&gt; is full"),
        "{html}"
    );
    assert!(!html.contains("<b>That week"), "{html}");
    assert_eq!(only_row(s.db()).await.deadline, None);
}

pub(crate) async fn declining_with_a_blank_note_emails_no_note<S: Scene>(s: &S) {
    let request = s.asked().await;

    s.decline(request, Some("  ".into()))
        .await
        .expect("the coach declines");

    let (recipient, html) =
        only_relationship_email(s.db(), s.relationship_id(), declined_kind::<S::Request>()).await;
    assert_eq!(recipient, s.coachee());
    assert!(!html.contains("Note from"), "{html}");
}

pub(crate) async fn a_refused_decline_emails_nobody<S: Scene>(s: &S) {
    let request = s.asked().await;
    s.withdraw(request).await;

    let refused = s
        .decline(request, None)
        .await
        .expect_err("an ended request is not declined");

    assert_eq!(refusal_reason(refused), (409, S::NOT_PENDING.to_string()));
    assert_eq!(emails(s, declined_kind::<S::Request>()).await, Vec::new());
}

pub(crate) async fn declining_twice_emails_the_requester_once<S: Scene>(s: &S) {
    let request = s.asked().await;

    s.decline(request, None).await.expect("the coach declines");
    s.decline(request, None)
        .await
        .expect_err("a declined request is not declined again");

    let recipients: Vec<Id> = emails(s, declined_kind::<S::Request>())
        .await
        .into_iter()
        .map(|(recipient, _)| recipient)
        .collect();
    assert_eq!(recipients, [s.coachee()]);
}

pub(crate) async fn a_requester_who_left_the_organization_is_declined_without_an_email<S: Scene>(
    s: &S,
) {
    let request = s.asked().await;
    remove_roles(s.db(), s.coachee(), s.organization_id()).await;

    let status = s.decline(request, None).await.expect("the coach declines");

    assert_eq!(status, Status::Declined);
    assert_eq!(emails(s, declined_kind::<S::Request>()).await, Vec::new());
}

pub(crate) async fn declining_in_an_archived_organization_emails_nobody<S: Scene>(s: &S) {
    let request = s.asked().await;
    archive_organization(s.db(), s.organization_id(), s.coach()).await;

    let status = s.decline(request, None).await.expect("the coach declines");

    assert_eq!(status, Status::Declined);
    assert_eq!(emails(s, declined_kind::<S::Request>()).await, Vec::new());
}

/// The removal lands after the decline loaded what its email names.
pub(crate) async fn a_requester_removed_as_the_decline_writes_is_not_emailed<S: Scene>(s: &S) {
    let request = s.asked().await;
    remove_requester_roles_on_decline::<TableOf<S>>(s.db()).await;

    let status = s.decline(request, None).await.expect("the coach declines");

    assert_eq!(status, Status::Declined);
    assert_eq!(emails(s, declined_kind::<S::Request>()).await, Vec::new());
}
