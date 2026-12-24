//! What every request for a session start shares: the locked start of an ask, the checks that
//! end one, and the once-only email to its coach.

use chrono::{NaiveDateTime, TimeDelta, Utc};
use entity_api::request::{self, Table};
use entity_api::{coaching_relationship, user};
use log::error;
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use service::config::Config;

use crate::busy_time::{may_view, Viewer};
use crate::coaching_relationship::participant_not_a_member;
use crate::coaching_relationship_kind::Seat;
use crate::coaching_relationships::{self, AskPermit};
use crate::emails::{RequestEmails, RequestNotice};
use crate::error::Error;
use crate::requests::{Pending, Request};
use crate::{users, Id};

/// An ask's relationship as locked, its requester, the coach who answers it, and the
/// requester's proof that they may see the coach's busy times.
pub(crate) struct Asking {
    pub relationship: coaching_relationships::Model,
    pub requester: users::Model,
    pub coach: users::Model,
    pub coach_viewer: Viewer,
}

/// Locks `permit`'s relationship on `txn` with the pair lock a kind switch holds, so a switch
/// in flight lands first, then checks the permit again and that the coach can still answer.
///
/// Refuses: a permit that no longer holds, or a requester who may not see the coach's busy
/// times (403); a coach no longer in the organization (409 `participant_not_a_member`).
pub(crate) async fn lock_ask(
    txn: &DatabaseTransaction,
    permit: &AskPermit,
) -> Result<Asking, Error> {
    let relationship = coaching_relationship::find_locked(txn, permit.relationship()).await?;
    let requester = user::find_by_id(txn, permit.user_id()).await?;
    AskPermit::verify(relationship.clone(), &requester).ok_or_else(Error::forbidden)?;
    let coach_id = relationship.participant(Seat::CoachId);
    if !coaching_relationship::notify_member_ids(txn, &relationship)
        .await?
        .contains(&coach_id)
    {
        return Err(participant_not_a_member(&relationship, Seat::CoachId));
    }
    let coach = user::find_by_id_without_roles(txn, coach_id).await?;
    let coach_viewer = may_view(txn, requester.id, coach_id)
        .await?
        .ok_or_else(Error::forbidden)?;
    Ok(Asking {
        relationship,
        requester,
        coach,
        coach_viewer,
    })
}

/// `request` as pending, or a 409 carrying `reason` and the status it ended with.
pub(crate) fn verify_pending<R: Request>(request: R, reason: &str) -> Result<Pending<R>, Error> {
    Pending::verify(request).map_err(|status| {
        Error::conflict_because(
            reason,
            "This request has already been answered, withdrawn or overtaken.",
            serde_json::json!({ "status": status }),
        )
    })
}

/// Refuses (403) anyone but who made `request`.
pub(crate) fn ensure_requester(request: &impl Request, caller: &users::Model) -> Result<(), Error> {
    (request.requester_id() == caller.id)
        .then_some(())
        .ok_or_else(Error::forbidden)
}

/// A request whose coach is emailed once, after it settles.
pub(crate) trait CoachNotice: RequestEmails + Sized {
    /// What the request is called in logs.
    const LABEL: &'static str;

    /// The table the request is stored in.
    type Table: Table<Model = Self>;

    /// Up to `limit` requests whose coach is owed an email at `now`, oldest first, made at
    /// least `settle` ago.
    async fn find_due_coach_notices(
        db: &impl ConnectionTrait,
        now: NaiveDateTime,
        settle: TimeDelta,
        limit: u64,
    ) -> Result<Vec<Id>, Error> {
        Ok(request::find_due_coach_notices::<Self::Table>(db, now, settle, limit).await?)
    }

    /// Whether request `id`'s coach is owed an email at `now`, by the table's
    /// [`Table::coach_notice_rule`].
    async fn is_coach_notice_owed(
        db: &impl ConnectionTrait,
        id: Id,
        now: NaiveDateTime,
    ) -> Result<bool, Error> {
        Ok(request::is_coach_notice_owed::<Self::Table>(db, id, now).await?)
    }

    /// Records request `id`'s coach handled now: emailed, or never to be.
    async fn mark_coach_notified(db: &impl ConnectionTrait, id: Id) -> Result<(), Error> {
        Ok(request::mark_coach_notified::<Self::Table>(db, id).await?)
    }

    /// Request `id` and its relationship, read before the transaction that emails its coach.
    async fn find_asked(
        db: &DatabaseConnection,
        id: Id,
    ) -> Result<(Self, coaching_relationships::Model), Error>;

    /// `asked` with its row locked on `txn`, after whatever this kind locks before it, and
    /// what its emails show beside it.
    async fn lock_asked(
        txn: &DatabaseTransaction,
        asked: &Self,
        relationship: &coaching_relationships::Model,
    ) -> Result<(Self, Self::On), Error>;
}

/// Emails the coach about pending request `request_id` and records that they were emailed, as
/// [`write_coach_notice`] does, so each request reaches its coach once.
///
/// A database failure is returned, so the request stays owed and is retried. Any other
/// failure, such as an email that does not render or a row it names that is missing, would
/// fail every retry alike, so the request is recorded handled unemailed, in a write of its
/// own, and the failure logged at ERROR; it then no longer holds back the requests behind it.
/// A request no longer pending or already recorded is left as it is.
pub(crate) async fn notify_coach<R: CoachNotice>(
    db: &DatabaseConnection,
    config: &Config,
    request_id: Id,
) -> Result<(), Error> {
    match write_coach_notice::<R>(db, config, request_id).await {
        Err(failure) if !failure.is_database_failure() => {
            unless_missing(R::mark_coach_notified(db, request_id).await)?;
            error!(
                "Giving up on emailing {} {request_id}'s coach: {}",
                R::LABEL,
                failure.error_kind.label()
            );
            Ok(())
        }
        written => written,
    }
}

/// Writes the email to request `request_id`'s coach and records them emailed, in one
/// transaction that locks the request through [`record_coach_notice`]. The email shows the
/// request as that transaction locked it. Writes nothing when the coach is no longer owed it
/// or a row it names has been deleted.
async fn write_coach_notice<R: CoachNotice>(
    db: &DatabaseConnection,
    config: &Config,
    request_id: Id,
) -> Result<(), Error> {
    // Loaded outside the transaction, which then only locks, checks, renders and writes.
    let Some((asked, relationship)) = unless_missing(R::find_asked(db, request_id).await)? else {
        return Ok(());
    };
    let notice = RequestNotice::load::<R>(db, config, &relationship).await?;

    let txn = db.begin().await.map_err(entity_api::error::Error::from)?;
    let locked = R::lock_asked(&txn, &asked, &relationship).await;
    let Some((request, on)) = unless_missing(locked)? else {
        return Ok(());
    };
    let Some(request) = record_coach_notice(&txn, request).await? else {
        return Ok(());
    };
    notice.enqueue(&txn, &*request, &on).await?;
    txn.commit().await.map_err(entity_api::error::Error::from)?;
    Ok(())
}

/// `request`, as the caller's transaction `txn` locked it, recorded as its coach emailed while
/// they are still owed the email; `None` once they are not. Write the email after it, so the
/// outbox's conversation lock is taken last.
async fn record_coach_notice<R: CoachNotice>(
    txn: &DatabaseTransaction,
    request: R,
) -> Result<Option<Pending<R>>, Error> {
    let Ok(request) = Pending::verify(request) else {
        return Ok(None);
    };
    if !R::is_coach_notice_owed(txn, request.id(), Utc::now().naive_utc()).await? {
        return Ok(None);
    }
    R::mark_coach_notified(txn, request.id()).await?;
    Ok(Some(request))
}

/// What `found` found, or `None` when the row it looked for is missing.
fn unless_missing<T>(found: Result<T, Error>) -> Result<Option<T>, Error> {
    match found {
        Err(e) if e.is_not_found() => Ok(None),
        found => found.map(Some),
    }
}
