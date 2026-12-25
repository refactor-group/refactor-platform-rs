# Email Notifications Architecture

Transactional emails are sent via [Resend](https://resend.com/). Every email is composed in the backend from in-repo templates (see [Email composition](email_composition.md)) and none uses a Resend-hosted template: the session-scheduled email is written to the [email outbox](email_outbox.md) in the transaction that creates the session, the cancellation in the one that deletes it, the series-scheduled email in the one that creates the series, the series-rescheduled email in the one that reschedules it, the series cancellation in the one that deletes the series, the action-assigned email in the one that creates the action or adds its assignees, the added-to-organization email in the one that grants the membership, the welcome email with its setup link in the one that creates the member or resends their invite, the password reset email with its reset link in the reset request's background task, the session-rescheduled email by the pending reschedule sweep in the transaction that settles the change, the session reminder by the reminder sweep in the transaction that keeps its claim, the actions-due reminder by its sweep in the transaction that records it, the suggested actions email by the transcript analysis effects job in the transaction that claims the session's one email, the move-requested and session-requested emails by the pending reschedule sweep in the transaction that records the coach emailed, the move-declined and session-request-declined emails in the transaction that declines the request, and a resent session or series invite in the transaction that bumps its `SEQUENCE`. The backend handles all email logic; the frontend has no involvement.

## Notification Types

| Notification | Trigger | Recipients |
|---|---|---|
| Welcome | An admin creates a member, or resends their invite | The new member |
| Password Reset | Someone requests a reset for the member's address | The member, when the address is theirs |
| Session Scheduled | Coaching session created | Coach + coachee |
| Session Reminder | Periodic sweep, 24h before the session starts | Coachee; both colleagues |
| Session Rescheduled | Periodic sweep, once a single session's edited schedule settles | Coach + coachee |
| Action Assigned | Action created, suggestion accepted, or assignees added | Each new assignee |
| Actions Due | Periodic sweep, from the start of the assignee's working hours the day before their open actions are due | Each assignee, one email per organization listing every action due that day, with `action_due_reminder_email_enabled` on (the default) |
| Added to Organization | An admin grants an existing user a role in an organization | The attached user, unless they added themselves |
| Suggested Actions | A session's first transcript scan that suggests at least one action, once per session ever | Coach + coachee, each with `suggested_actions_email_enabled` on (the default) |
| Move Requested | Periodic sweep, once a coachee's request to move a session has stayed pending for the settle period | The coach |
| Move Declined | The coach declines a request to move a session | The requester |
| Session Requested | Periodic sweep, once a coachee's request for a new session has stayed pending for the settle period | The coach |
| Session Request Declined | The coach declines a request for a new session | The requester |

Every email about a coaching relationship (sessions, series, reminders, reschedules, action assignments, actions due, suggested actions, move and session requests) goes only to participants who are still members of the relationship's organization; resending an invite to a participant who is no longer a member is refused with a 409 (`details.reason` = `participant_not_a_member`). Cancellations go to both participants regardless of membership, so a removed member's calendar is cleaned up.

## How Emails Are Written

Every email is composed in the repo (`domain/src/email_composition/`) and written to the outbox in the transaction that makes the change it announces, by a helper in `domain/src/emails.rs` that the domain write calls. Controllers never send email. See `docs/architecture/email_outbox.md`.

## Error Handling

A failed read or render costs only the email; a failed outbox write fails the change it announces, as below.

- **Session scheduled**: Its reads run before the create's transaction; a failed read or render is logged and costs only the email. Only the outbox write can fail the create.
- **Series scheduled**: Its reads run before the create's transaction. Inside it, after the inserts and notice stamps, each member's email is written with the series invite; the subject names the other participant and the first session's day, and the copy tells the scheduler "You scheduled...". A failed read or render costs only the email; only the outbox write can fail the create.
- **Series rescheduled**: Its reads run before the reschedule's transaction. Inside it, after the session locks, the series row and the moved or new sessions, each member's email is written with the series invite at its bumped `SEQUENCE` and a `CANCEL` for each legacy member's standalone event it replaced, plus a superseded session-cancelled email per such event for a participant without a series email, in one write; the subject tells the rescheduler "You rescheduled..." for the whole series and "You changed part of..." when earlier upcoming sessions keep their schedule. A "this and following" reschedule also restamps the notice of each participant written to and settles each move that told everyone it owed, in the same transaction. A failed read or render costs only the email; only the outbox write can fail the reschedule.
- **Series cancelled**: Its reads run before the delete's transaction. Inside it, after the session locks and the series row, both participants' emails are written with the series `CANCEL` and a `CANCEL` for each legacy member's standalone event; the subject tells the canceller "You cancelled...". A series with nothing upcoming writes nothing. A failed read or render costs only the email; only the outbox write can fail the delete.
- **Action assigned**: Its reads (both participants, the organization, who is still a member and the goal's title) run before the transaction that creates the action, adds its assignees, or accepts the suggestion. Inside it, after the action and its assignees are written, each new assignee still in the organization gets an email naming who assigned it, the action, its due date in their zone (or that it has none), and its goal. A failed read or render costs only the email; only the outbox write can fail the change.
- **Suggested actions**: Written by the `transcript-analysis-effects` job in the transaction that claims the session's one email ever (see [Transcript suggestions](transcript_suggestions.md#effects)). The setting is `suggested_actions_email_enabled` (`GET`/`PUT /users/{user_id}/notification_settings`, on when never set). A failed read or write rolls back and is retried with backoff; a failed render costs only that copy.
- **Move requested**: Written by the `coaching-session-pending-reschedule` sweep; see [Move Requests](#move-requests). A database failure rolls back, leaving the request owed for the next tick until the session starts or the requested start passes. Any other failure, such as a copy that does not render or a row it names that is missing, would fail every tick alike, so the request is recorded handled unemailed and logged at ERROR, and it never holds back newer requests.
- **Session requested**: Written by the same sweep step as the move-requested email, with the same failure rules; see [Session Requests](#session-requests). A database failure leaves the request owed until its requested start passes.
- **Session request declined**: As the move-declined email: its reads run before the decline's transaction, and inside it, after the decline's write, the requester still in the organization gets an email naming the coach, the start they asked for and the coach's note, if any. A failed read or render costs only the email; only the outbox write can fail the decline.
- **Move declined**: Its reads run before the decline's transaction. Inside it, after the decline's write, the requester gets an email naming the coach, the session's start, the start they asked for and the coach's note, if any, while they are still in the organization. A failed read or render costs only the email, so the decline still commits; only the outbox write can fail the decline.
- **Actions due**: Written by the `action-due-reminder` sweep; see [Actions Due Reminders](#actions-due-reminders). The setting is `action_due_reminder_email_enabled` (`GET`/`PUT /users/{user_id}/notification_settings`, on when never set). A failed read, render or write rolls back, leaving its actions unrecorded for the next tick.
- **Added to organization**: Everything it names is read inside the transaction that grants the role (the organization, the locked user, and how many active organizations they now belong to) or passed in (the admin and the role). After the membership, relationship and audit writes, the attached user gets an email in their own conversation naming the admin, the organization and the role, linking to `/dashboard`, and telling a user who now belongs to several organizations to pick this one from the switcher. A user who added themselves gets none. A stack that cannot compose or a failed render costs only the email; only the organizations read and the outbox write, both on the grant's transaction, can fail the grant.
- **Welcome**: Written in the transaction that creates the member, after the user, relationship and audit writes, together with their setup link: the email is written with `email_outbox::replace` in the user's `setup` token conversation with the token's expiry as its deadline, so it is never sent after the link expires, then the link's token is stored (ending any older setup link). The email is rendered before the audit writes, so the audit lock is never held while it renders. Everything it names (the admin, the organization, the new user and their relationship's kind) is passed in. It names the admin and the organization, lists three first steps, and calls sessions by the invitee's relationship kind (`coaching session`, else `session` when they have none or both kinds). A stack that cannot compose, a link lifetime out of range, or a failed render skips both the link and the email and the member is still created; only the token and outbox writes can fail the create. Resending the invite issues a new link and writes a new email in one transaction, which fails any older welcome email not yet sent; there any failure fails the request, including a stack with no email provider, which is refused before anything is written.
- **Password reset**: Written by the reset request's background task, after the response has gone out (see [Password reset](password_reset.md)), so nothing about it reaches the caller. The email is composed around a new reset link, then written with `email_outbox::replace` in the user's `password_reset` token conversation with the token's expiry as its deadline, and the token is stored, in one transaction; an older reset email not yet sent fails as superseded and the older link ends. An unknown address writes nothing. A stack that cannot compose, a link lifetime out of range, a failed render or a failed write is logged at WARN and writes neither the email nor the token; a provider failure shows on the outbox row.

The composed session and series cancellations carry no link: the record is deleted by the
time a recipient could click through.

## Calendar Invites (`.ics`)

Session and series lifecycle emails carry an `invite.ics` attachment, base64-inlined via Resend with content type `text/calendar; method=REQUEST|CANCEL; charset=UTF-8`. One builder (`domain/src/gateway/ical.rs`) serves every flow and is pure: `dtstamp` is injected rather than read from the clock, so output is deterministic and unit-testable.

`UID` is stable per session (`<session_id>@myrefactor.com`) or per series (`<series_id>@myrefactor.com`), and `SEQUENCE` increments on every change. That pair is what lets a calendar client update or remove an existing event in place instead of accumulating duplicates. The `ical_sequence` columns on `coaching_sessions` and `coaching_session_series` persist the counter; cancellations bump it in memory only, since the row is being deleted in the same operation.

The anchor timezone is the schedule owner's `users.timezone` (the coach for a coaching relationship; for colleagues, whoever scheduled the session or series), with a real IANA `VTIMEZONE` block spliced in so strict clients render local time rather than floating time. When the zone is UTC or unrecognized, times are emitted as UTC with no `TZID`.

A series keeps the zone it was published in (`rule.timezone`). A save that keeps the stored start, recurrence and duration, for the whole series or for "this and following", changes nothing and keeps that zone, whoever saves it; this holds for coaching too, so a coach who has since changed timezone does not republish an unchanged series in the new zone. Any other change republishes in the schedule owner's zone as it is now.

A series is a single recurring event with one `UID`, so rescheduling or cancelling one replaces or removes the whole event, including occurrences already in the past. Those sessions remain in the database; only the calendar view of them is lost.

## Session Reminders

Unlike every other notification here, the reminder has no triggering request. It is written
by a periodic sweep (`domain::jobs::session_reminder`) that each tick claims the sessions
whose start has entered the lead window, then writes each claimed reminder to the
[email outbox](email_outbox.md). See [Background Jobs](background_jobs.md) for the scheduler
and the claim mechanism.

Three properties fall out of deriving "due" from the sessions table rather than from a
queue of pre-scheduled sends:

- A **rescheduled** session becomes due again on its own, because the claim stamp records
  the start it was written for and no longer matches.
- A **cancelled** session simply stops being due: there is no orphaned job to cancel.
- A session **booked on shorter notice than the lead** is not reminded, since the
  scheduled email just told the recipient the same thing.

The reminder goes to each participant the relationship's rules remind (`Rules::is_reminded`):
the coachee only for coaching, since the coach already holds the invite from the scheduled send;
both colleagues for a colleague relationship, each by their own notice and claim. It carries no `.ics`:
the calendar event was delivered when the session was scheduled, and re-sending the same
`UID`/`SEQUENCE` pair either does nothing or duplicates the event.

Each claimed reminder is settled in its own transaction. What it names (both participants
and the organization) loads first, on the pool. The transaction then locks the session as
an edit does, checks the claim still holds, reads whether the recipient is still a member
whose relationship reminds them, and writes the composed reminder (`SessionReminder`, in
the recipient's own conversation so it never waits behind the relationship's other
emails) while keeping the claim. A session that moved after its claim has the claim released instead, so
a later tick decides afresh; a claim another sweep took over writes nothing. A recipient no
longer in the organization has their claim released, so re-adding them restores the
reminder; one their relationship does not remind keeps it. A reminder that fails to render
or write releases its claim to retry next tick; a failed commit keeps it, since the reminder
may have been written. The outbox owns delivery and its retries.

The sweep is scheduled only when emails can be composed (`FRONTEND_BASE_URL` is set) and
the lead time is valid; otherwise it logs one warning at startup naming the setting and is
not scheduled.

## Actions Due Reminders

Written by a periodic sweep (`domain::jobs::action_due_reminder`, every 15 minutes, first run
at startup). An open action (`not_started` or `in_progress`) due on day D, read in its
assignee's zone, is reminded from the start of the assignee's working hours on D-1 until D
begins. Local times resolve as series recurrence does (`coaching_session::recurrence::to_utc`):
a start that a clock change repeats is its first occurrence, and one it skips is read in the
offset before the gap. Each assignee of a shared action is reminded in their own zone.
Nothing is reminded once its due day has begun, nor an action created after its reminder
time, nor one with no assignee.

Each tick pages through the open actions due in the next 50 hours, ordered by due date,
action and assignee with a keyset cursor, for assignees still in the action's organization
who have not turned the email off, and keeps the pairs owed now. A due date is owed at most
two local days ahead (from 00:00 on D-1 at the earliest to the end of D), 49 hours across a
fall-back; the last hour is margin. Reading the whole window means candidates not owed never
crowd out ones that are (`actions_due_by` serves the range).
`action_due_reminders` holds, per (action, assignee), the local due day last reminded
(`sent_for_day`) and the action's due date when the row was last written (`due_by`). The read
leaves out, in SQL, every pair whose row holds the action's current `due_by` (an anti-join on
the row's unique `(action_id, user_id)` index), so a tick reads only pairs never reminded or
whose due date has moved since, not every action due soon. Moving an action to another day
re-arms its reminder; moving only its time within the reminded day owes nothing, and the
sweep then stores the new `due_by` on the row so the pair is not read again.

The owed pairs are grouped into one email per assignee and organization (`ActionsDue`), each
with all of its actions. A tick writes them the earliest-opened window first (then by
assignee), so a backlog drains fairly before the windows close, and starts no new email after
5 minutes (`TICK_BUDGET`, a third of the interval); the rest wait for the next tick, logged
once at INFO with their count, and are not counted as failures.
The subject names the other people in their relationship kind's session label, as the
session emails' subjects do: "2 actions due tomorrow from your coaching session with A" (a
colleague's reads "session with A"), "from your coaching sessions with A and B", or "with A, B
and N others"; with several people whose labels differ, plain "sessions". Headed "Actions due", the
body groups the actions by the other person, once each even when they share two
relationships. Each group opens with the earliest next session after now across that
person's relationships, in its relationship kind's session label (with none, the label of the
group's first action) and the recipient's zone ("Your next
coaching session with A is Thursday, March 5 at 10:00 AM. Before then, 2 actions are due
tomorrow, Wednesday, March 4."), or, with none scheduled, "2 actions are due tomorrow,
Wednesday, March 4, from your coaching sessions with A."; a next session that starts
strictly before the group's last action falls due reads as none (one starting exactly then,
as an accepted suggestion's due date is, still counts), since the actions are not due "before
then". Both dates leave out the year
unless it differs from the current one in the recipient's zone (`When::date_near`). Groups come soonest next session first, those with
none last, then by name. Each action shows its goal and a link to its session's actions tab,
and a button leads to `/actions`. The next sessions load in one grouped query
(`coaching_session::find_next_dates`) with the rest of the notice. Below them, when there are any, comes "Still open
from before your last session": the assignee's own actions in the same relationships that
are not started, in progress or on hold and were due before each relationship's most recent
past session, in one section per status that has any ("In progress", "Not started", "On
hold", in that order), each oldest due first with its short due day (with its year when not the current one,
`When::day_near`) and the other participant, at
most 5 a section with "And N more in your actions." counting that section's rest. They are
read in one query for the relationships' last sessions and one for their actions, which ranks
and counts them per status in a window (`action_due_reminder::find_earlier_open`). A
relationship with no past session adds none. That section never sends an email by itself.

Each email is written in its own transaction. What it names, the earlier section included,
loads first on the pool. The transaction then rereads the actions, records in
`action_due_reminders` those still open, assigned and due on the same day, for an assignee
still in the organization with the email on (the same conditions the read used; an upsert whose
`DO UPDATE` skips a pair already recorded for that day, so a second sweep writing the same
pair waits on the unique index and then records nothing), and writes the email for the ones
it recorded. A failure or a crash rolls back and leaves nothing recorded, so the next tick
tries again. The email's envelope carries the start of the due day as its outbox deadline,
so a late delivery is failed rather than saying "due tomorrow" on the due day. Not
scheduled, with one startup warning, when `FRONTEND_BASE_URL` is unset.

## Move Requests

A coachee's request to move a session (`POST /coaching_sessions/{id}/move_requests`) does
not email the coach right away. The `coaching-session-pending-reschedule` sweep emails the
coach once the request has stayed pending for `SESSION_RESCHEDULE_SETTLE_SECONDS` (default
60), so a request replaced quickly by a newer one sends one email, about the newer one.

- **Who is owed it.** A request is owed its email while it is pending, its coach has not
  been emailed, its requested start and its session's start are both still ahead, the
  session has no reschedule participants haven't been told, both participants are still in
  the relationship's organization, and that organization is not archived. A request on a session with an untold reschedule waits
  until that email is written.
- **One transaction.** What the email names loads first. The transaction then locks the
  session and then the request, rechecks that the coach is still owed it, records
  `coach_notified_at` and writes the email in the relationship's conversation, with the
  earlier of the session's start and the requested start as its outbox deadline. A request
  or session deleted since counts as handled.
- **Once.** `coach_notified_at` is set once: when the coach is emailed, when the column's
  migration found the request already existing, or when its email could never be built. A
  request that is withdrawn, accepted, declined or lapsed before the settle period ends is
  never emailed. One no longer owed for another reason (its session started, its requested
  start passed, a participant left, the organization was archived) stays unset, so a participant who returns in time is
  still emailed.
- **Failures.** A database failure leaves the request owed for the next tick. Any other
  failure would recur on every tick, so the request is recorded handled unemailed and logged
  at ERROR with its id and the error's kind, never its note.
- **No email composed.** Without `FRONTEND_BASE_URL` the step does nothing and no request is
  marked emailed.
- **Batches.** A tick emails at most 20 coaches.

Declining a request writes the move-declined email to the requester in the decline's
transaction. Accepting needs no email of its own: the session moves, and the settled
reschedule tells both participants.

## Session Requests

A coachee's request for a new session (`POST /coaching_session_requests`) is emailed to the
coach by the same sweep step, after the same settle period, under the same rules as a move
request, except:

- **Who is owed it.** A request is owed its email while it is pending, its coach has not been
  emailed, its requested start is still ahead, both participants are still in the
  relationship's organization, and that organization is not archived. There is no session to
  have started or to hold an untold reschedule.
- **One transaction.** The transaction takes the relationship's pair lock, as every write to
  a session request does, then locks the request. The email's outbox deadline is the
  requested start. Its button opens `/dashboard?session_request={id}`.
- **Batches.** A tick emails at most 20 coaches about move requests and 20 about session
  requests. A failed read of one kind is logged and leaves the other kind's requests to be
  emailed.

Declining writes the session-request-declined email to the requester in the decline's
transaction; its button opens `/dashboard`. Withdrawing, accepting (which schedules the session
and sends its usual session-scheduled email) and a lapse send no request email.

Both kinds share one requested template and one declined template
(`domain/templates/email/requested.*`, `declined.*`), branching on what the request asks for;
see [Email composition](email_composition.md).

## Calendar invite descriptions

The `.ics` DESCRIPTION has no template. One invite goes to both participants, so it names
the pair rather than "the other person": `Coach: {name}` for coaching, and
`Colleagues: {name} and {name}` when both seats hold the same role
(`Participants::description_line` in `domain/src/emails.rs`).

## Settled Reschedules

Editing a single session's date or duration (`PUT /coaching_sessions/{id}`) does not email
right away. It records a pending reschedule holding the schedule participants were last
told, and the `coaching-session-pending-reschedule` sweep (`domain::jobs::coaching_session_pending_reschedule`) writes the
composed session-rescheduled email to the outbox once the schedule has been quiet for
`SESSION_RESCHEDULE_SETTLE_SECONDS` (default 60), once
`SESSION_RESCHEDULE_SETTLE_MAX_SECONDS` (default 300) have passed since the first
unannounced change, or as soon as the session starts within that cap.

- **Net change.** Several quick edits produce one email, moved from the last announced
  start to the current one; a change to the length alone names no earlier start. The
  `.ics` carries the session's current `ical_sequence`, which the edit already bumped.
- **One transaction.** The sweep loads what the email names first, then locks the session
  row as an edit does, writes each member's email of the session as locked, restamps their
  notice and settles the row together. A change that lands after the claim is in the email
  and stays pending from it; a row another sweep has since claimed writes nothing. The
  outbox owns delivery, so a written email counts as told.
- **Undo sends nothing.** Moving the session back to its announced schedule before the
  email goes out drops the pending row, and nobody is emailed.
- **Retries.** A failed load or write is retried up to three times, then given up; the
  regular reminder is the fallback. A new change restores the full count, and a failure is
  not charged to a change made during the attempt.
- **Members only.** Membership is checked when the email is written, as the reminder does:
  a participant removed from the organization during the wait is not emailed, and a change
  no member is owed settles unsent.
- **No email composed.** Without `FRONTEND_BASE_URL` the sweep still runs and drops due
  rows unsent, since a pending row suppresses the session's reminder.

Every other session email stays immediate: creation, this-and-following edits, series
edits, cancellations, and resends. Creation, series edits and cancellation write theirs to
the outbox in the same transaction. A "this and following" edit settles each move whose
email was written to everyone it owed in that transaction, under the rows it locked; a move
it did not tell everyone stays pending for the sweep's own email. A resend writes its
invite under the row lock its `SEQUENCE` bump takes, so it describes the session as it stands
and drops the pending reschedule in the same transaction. An owed series invite settles each upcoming
session's pending reschedule in its transaction when its one participant was everyone the
change owed.

### Invites re-sent after a relationship changes kind

A confirmed kind switch (or reversal) owes both participants a fresh invite for every upcoming
session and series of the relationship, so calendar text such as the `.ics` participant line
follows the new kind. The switch's transaction writes one `coaching_session_pending_invites`
row per invite (a series member's is its series', any other session's its own) and
participant; a second switch before the sweep owes nothing more (one row per target and
user). A switch landing while the sweep is sending a row releases that row's claim, so the
earlier send's completion leaves it owed and the newer text goes out too. The pending
reschedule sweep owes each row to that participant alone, under the same `UID` and a higher
`SEQUENCE`. A session's invite is the composed session-scheduled email, written to the
outbox in one transaction that bumps the session's `SEQUENCE` (taking its row lock first),
writes the email and deletes the row; a row another sweep has since claimed writes nothing.
A series' invite is the composed series-scheduled email, a snapshot of the series as it
stands, written the same way in one transaction that bumps the series' `SEQUENCE` (taking its
row lock first), raises its members to it, writes the email and deletes the row. The sweep
claims at most 10 rows a tick, so a large switch drains over several ticks. A participant who
has left the organization, a session that has passed, and a series with nothing left to attend
or that predates resendable invites are owed nothing; a failed read or write is retried, not
taken for any of those, up to three times. Without `FRONTEND_BASE_URL` a row is dropped
unsent.

### Resending a session's invite

`POST /coaching_sessions/{id}/resend_invite` writes the composed session-scheduled email to
the outbox for both participants still in the organization, in one transaction that bumps
the session's `SEQUENCE` (taking its row lock first) and drops its pending reschedule. The
204 means the invite is queued behind any earlier email about the session; a provider
rejection shows on the outbox row, not in the response. Without a provider the resend is a
500 and nothing is bumped.

`POST /coaching_session_series/{id}/resend_invite` does the same for a series: it bumps the
series' `SEQUENCE`, raises its members to it, writes the composed series-scheduled email
carrying a snapshot of the series as it stands, and drops each upcoming session's pending
reschedule. The email names whoever scheduled the first upcoming session.

## Timezone Handling

Session dates are stored as UTC. `session_when()` converts them to each recipient's timezone (from `users.timezone`, an IANA string) using `chrono-tz`, falling back to UTC if invalid.

## Environment Variables

| Variable | Description |
|---|---|
| `RESEND_API_KEY` | API authentication |
| `MAGIC_LINK_EMAIL_URL_PATH` | Path of the welcome email's setup link, with `{token}` (default: `/setup/{token}`) |
| `MAGIC_LINK_EXPIRY_SECONDS` | How long a setup link lasts, and so the welcome email's deadline (default: `259200`, 3 days) |
| `PASSWORD_RESET_EMAIL_URL_PATH` | Path of the password reset email's link, with `{token}` (default: `/reset-password/{token}`) |
| `PASSWORD_RESET_TOKEN_EXPIRY_SECONDS` | How long a reset link lasts, and so the reset email's deadline (default: `1800`, 30 minutes) |
| `SESSION_REMINDER_LEAD_HOURS` | How far ahead of a session its reminder is sent (default: `24`) |
| `SESSION_REMINDER_POLL_MINUTES` | How often the reminder sweep runs (default: `15`) |
| `SESSION_RESCHEDULE_SETTLE_SECONDS` | How long a single session's schedule must be quiet before its reschedule is emailed (default: `60`, minimum `1`) |
| `SESSION_RESCHEDULE_SETTLE_MAX_SECONDS` | Longest a reschedule waits for its email after the first unannounced change (default: `300`, never below the settle period) |
| `FRONTEND_BASE_URL` | Base URL for email links (e.g. `https://app.myrefactor.com`), and for the composed emails' logo and privacy link. Unset disables the reminder sweep, the suggested actions email and the move-requested and session-requested emails |

## Key Files

| File | Role |
|---|---|
| `domain/src/emails.rs` | Helpers that compose and enqueue each email; `MagicLinkEmail` for the welcome and password reset emails, which carry a link |
| `domain/src/email_composition/` | Composed emails: the `Email` trait, `compose`, the shared view pieces |
| `domain/src/gateway/resend.rs` | HTTP client delivering outbox email under an idempotency key |
| `domain/src/jobs/session_reminder.rs` | The reminder sweep |
| `domain/src/jobs/coaching_session_pending_reschedule.rs` | The settled-reschedule sweep, which also emails coaches about move and session requests |
| `domain/src/request.rs` | The coach email the sweep writes for either kind of request (`notify_coach`) |
| `domain/src/coaching_session_move_request.rs` | Move requests: the decline that writes its email, and how the coach email finds and locks one |
| `domain/src/coaching_session_request.rs` | Session requests: the decline that writes its email, and how the coach email finds and locks one |
| `domain/src/transcript_suggestion/suggested_actions.rs` | The effect that writes the suggested actions email |
| `service/src/config.rs` | Link path and lifetime config |
