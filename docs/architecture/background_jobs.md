# Background Jobs Architecture

Recurring background work runs in-process, inside the same Axum binary that serves the
API. `domain::jobs` defines the interface; `web::init_server` registers the jobs at
startup.

## The shape: sweeps, not a queue

Every job is a **periodic sweep**. It wakes on a fixed interval, asks the database what
is due *right now*, and acts on it. Nothing is enqueued ahead of time — Postgres is the
queue, and each job's `run` holds the predicate that defines "due".

This was a deliberate choice over a durable job queue (`apalis`, `sqlxmq`, and friends)
and over a cron-expression scheduler (`tokio-cron-scheduler`):

| Option | Why not |
|---|---|
| Durable job queue | A queue must be told at enqueue time what work exists. Every later edit — a session moved, a session cancelled, a relationship ended — then needs a matching dequeue or re-enqueue, and any missed one leaves a job that fires against a reality that no longer holds. A sweep re-derives the work list from current rows every tick, so it is correct after any edit with no compensating logic. |
| Cron scheduler crate | Replaces the ten lines of `tokio::time::interval` we already have and solves none of the hard part, which is idempotency and multi-replica safety. |

The cost of a sweep is latency bounded by the tick interval. For work measured in hours
(a reminder 24 hours out, a 30-day retention purge) that is free.

If a future job ever needs sub-second dispatch, per-item retry/backoff state, or a
dead-letter queue, that is the point to revisit a real broker.

Event emails are the one exception: they go through the email outbox, a table written in
the transaction the email announces and drained by its own sweep. An event email stays
true after later edits, so the staleness argument above does not apply to it, while work
derived from state stays a sweep. See [`email_outbox.md`](email_outbox.md).

The effects a completed transcript scan owes are the second enqueued kind, claimed under a
lease through the same `entity_api::lease`. See the Effects section of
[`transcript_suggestions.md`](transcript_suggestions.md#effects).

## Interface

```rust
#[async_trait]
pub trait Job: Send + Sync + 'static {
    fn name(&self) -> &'static str;          // log prefix, kebab-case
    fn interval(&self) -> Duration;          // time between ticks
    fn first_run(&self) -> FirstRun { ... }  // Immediately | AfterInterval
    fn wake_on(&self) -> Option<Arc<Notify>> { None }  // run between ticks on notify
    async fn run(&self, ctx: &Context) -> Result<Outcome, Error>;
}
```

`Context` carries an `Arc<DatabaseConnection>` and the `Config`, cloned once per job at
spawn time. `Outcome::processed` is a job-defined unit; `0` (`Outcome::IDLE`) means
"nothing was due" and is logged at DEBUG so quiet jobs stay quiet.

`Scheduler` spawns one tokio task per job. Ticking uses `MissedTickBehavior::Delay`, so a
tick that comes due while `run` is still working does not queue up a burst of catch-up
ticks. A tick returning `Err` is logged and the loop continues — **`run` must therefore
be safe to re-enter after a partial failure.**

A job that handles work another part of the app commits, and should act on it at once,
returns a `Notify` from `wake_on`; the committing code calls `notify_one` after its commit,
and the scheduler runs the job right away. Each `Notify` belongs to exactly one job, since
`notify_one` reaches a single waiter. Wakes sent during a run collapse into one more run, and
a tick that came due meanwhile still runs as well. A wake runs the job whatever its last run
returned, so a woken job must claim only work whose next attempt is due: a failed item then
waits out its backoff instead of retrying on every wake. The interval stays as the backstop
for retries, lapsed leases and work another replica committed. The wake is in-process
because Postgres `LISTEN/NOTIFY` does not pass through the PgBouncer transaction-mode pool.

```mermaid
flowchart LR
    subgraph web["web::init_server"]
        S["Scheduler::new(db, config)"]
    end
    subgraph jobs["domain::jobs"]
        PR["password_reset::Sweep\n(daily, AfterInterval)"]
        SR["session_reminder::Sweep\n(15 min, Immediately)"]
        ADR["action_due_reminder::Sweep\n(15 min, Immediately)"]
        PRS["coaching_session_pending_reschedule::Sweep\n(15 s, Immediately)"]
        TAE["transcript_analysis_effects::Sweep\n(60 s + wake, Immediately)"]
        TAP["transcript_analysis_effects::Purge\n(1 h, AfterInterval)"]
    end
    SCAN["transcript scan commit\n(Effects::wake)"]
    DB[("Postgres")]

    S -->|spawn| PR
    S -->|spawn| SR
    S -->|spawn| PRS
    S -->|spawn| ADR
    PR -->|"DELETE older than 30d"| DB
    SR -->|"claim due pairs\n(upsert ON CONFLICT)"| DB
    SR -->|"send via Resend"| R["Resend"]
    ADR -->|"page owed (action, assignee) pairs;\nrecord each and write its digest\nin one transaction (upsert ON CONFLICT)"| DB
    PRS -->|"claim due rows and owed invites\n(lease, SKIP LOCKED)"| DB
    PRS -->|"write reschedules, owed invites and\nmove and session request coach emails\nto the email outbox"| DB
    S -->|spawn| TAE
    S -->|spawn| TAP
    SCAN -.->|wakes| TAE
    TAE -->|"claim due effects\n(lease, SKIP LOCKED);\nrun each with its completion"| DB
    TAP -->|"DELETE failed after 90d"| DB
```

## Idempotency and multiple replicas

Durability comes from the queries, not from a broker. A job that must not double-act
claims its rows in the *same statement* that selects them, so two backend replicas
running the same sweep divide the work instead of duplicating it.

`entity_api::coaching_session::claim_due_reminders` is the canonical example:

```sql
WITH due AS (
    SELECT cs.id AS coaching_session_id, cr.coachee_id AS user_id, cs.date
    FROM refactor_platform.coaching_sessions cs
    JOIN refactor_platform.coaching_relationships cr ON cr.id = cs.coaching_relationship_id
    LEFT JOIN refactor_platform.coaching_session_reminders csr
      ON csr.coaching_session_id = cs.id AND csr.user_id = cr.coachee_id
    WHERE cs.date > $1 AND cs.date <= $2
      AND cs.date > (cs.created_at AT TIME ZONE 'UTC') + ($2::timestamp - $1::timestamp)
      AND csr.sent_for_start IS DISTINCT FROM cs.date
    ORDER BY cs.date LIMIT $3
)
INSERT INTO refactor_platform.coaching_session_reminders
    (coaching_session_id, user_id, sent_for_start)
SELECT coaching_session_id, user_id, date FROM due
ON CONFLICT (coaching_session_id, user_id) DO UPDATE
    SET sent_for_start = EXCLUDED.sent_for_start, updated_at = NOW()
    WHERE coaching_session_reminders.sent_for_start IS DISTINCT FROM EXCLUDED.sent_for_start
RETURNING coaching_session_id, user_id
```

Four details carry most of the weight:

- **A session booked on shorter notice than the lead is never reminded.** The
  scheduled-session email already gave that heads-up. Writing the test as
  `$2 - $1` rather than a separate parameter keeps it from drifting out of step with the
  window it mirrors.


- **The unique index arbitrates, not a row lock.** Concurrent replicas race on
  `ON CONFLICT`; exactly one wins, and `RETURNING` yields only the pairs that caller
  actually claimed. Locking the *session* row instead would make two recipients of the
  same session contend, and `SKIP LOCKED` would silently drop one of them.
- **The `WHERE` on the `DO UPDATE` is load-bearing.** Without it an already-current row
  is rewritten and returned as freshly claimed, and the reminder goes out every tick.
- **The stored value is the session's start, not a "sent at" timestamp.**
  `IS DISTINCT FROM cs.date` means a rescheduled session stops matching its own claim and
  falls back into scope automatically. No reschedule-path code has to clear a flag.

The claim is keyed by `(session, recipient)` rather than by session alone, so each
reminded participant has their own claim. The example shows the coachee's seat; the real
statement has one such `SELECT` per seat the relationship's kind reminds
(`Rules::is_reminded`), joined with `UNION`, so a colleague session reminds both people.

The email is written *after* the claim commits, each claim in its own transaction that
locks the session as an edit does, checks the claim still holds (`lock_reminder_claim`)
and writes the reminder to the email outbox, so the claim is kept exactly when its email
is written. A failure before the commit rolls that transaction back and deletes the claim
(`release_reminder_claim`), costing one tick instead of the whole reminder. A failed commit
keeps the claim, since the reminder may have been written, and a process that dies between
the claim and its transaction loses that one reminder, as a crash between a claim and a
send always did: each costs one reminder rather than risking two.

The claim stores what was *claimed*, taken from the CTE snapshot, while the email is built
from the session as the transaction locked it. A reschedule landing between the two makes
them disagree, and the new start may not have been announced yet (its pending reschedule
committed after the snapshot). The transaction therefore writes nothing for that pair and
releases the claim, so the next tick decides afresh against the current schedule.

### Lease-based claims

The pending reschedule sweep claims differently. Each tick stamps a fresh `claim_id` and
`claimed_at` onto the due rows of `coaching_session_pending_reschedules`
(`coaching_session_pending_reschedule::claim_due`), selecting them `FOR UPDATE SKIP
LOCKED` so concurrent replicas split the batch. A claim is a lease, not a permanent
marker: a row whose `claimed_at` is older than
`coaching_session_pending_reschedule::LEASE` is claimable again, so a crashed replica's
rows come back on their own. `complete` settles the row (or keeps a newer change pending,
its cap restarted from the claim) in the same transaction that writes its emails to the
outbox, and a claim another sweep has since taken rolls that transaction back, so a
reschedule is written once. `release` hands a row back after a failed load or write,
giving up after `MAX_ATTEMPTS`; a failure counts only against the revision that was
claimed. Both act only while the caller still holds the claim.

An owed invite, a session's or a series', is written to the outbox in the transaction that
completes its row, so it is written once. A series' invite also settles, in that
transaction, each upcoming session's pending reschedule that its one participant was
everyone owed, so the sweep does not announce the same move again. The reminder's upsert-plus-unique-index
claim does not fit here because the row is the work item itself and must be reclaimable,
not a record of what was sent.

A request's coach email, for a move request or a session request, takes no claim. The sweep
reads the requests of each kind owed one, then each is written in a transaction that takes
the lock its kind's writes take first (the session for a move request, the relationship's
pair for a session request) and then locks the request, rechecks the same rule, stamps
`coach_notified_at` only while it is unset and writes the email, so two sweeps write it once.
Neither kind is owed an email once a participant has left the organization or the
organization is archived. A failed read of one kind is logged and leaves the other kind's
requests to be emailed. A database failure leaves the request owed for the next tick. Any other
failure (an email that does not render, a row it names that is missing) would recur on every
tick and keep the oldest requests in the batch, so the request is stamped in a write of its
own, unemailed, and logged at ERROR with its id and the error's kind.

`LIMIT` bounds one tick's batch, so a backlog (the first run after an outage, say)
drains over several ticks instead of in one burst of work.

## Registered jobs

| Job | Interval | First run | What it does |
|---|---|---|---|
| `password-reset-sweep` | 24h | After interval | Deletes `password_reset_attempts` rows older than 30 days. Retention outlives the 24-hour daily-cap window; the rest is forensics. |
| `session-reminder` | `SESSION_REMINDER_POLL_MINUTES` (default 15) | Immediately | Writes the composed reminder of an upcoming session to the email outbox for each participant the relationship's kind reminds (a coaching relationship's coachee, both colleagues), keeping its claim in the same transaction. Not scheduled, with one startup warning, when `FRONTEND_BASE_URL` is unset or `SESSION_REMINDER_LEAD_HOURS` is out of range. |
| `action-due-reminder` | 15m | Immediately | Writes each assignee's email listing their open actions due tomorrow to the email outbox, one per organization, earliest-opened window first, for up to 5 minutes a tick (the rest wait for the next), from the start of their working hours the day before, in their zone. Records each (action, assignee) in `action_due_reminders` with the local due day it was sent for, in the transaction that writes the email, so moving the due date to another day re-arms it. The email carries the due day's start as its outbox deadline. Not scheduled, with one startup warning, when `FRONTEND_BASE_URL` is unset. See [Actions Due Reminders](email_notifications.md#actions-due-reminders). |
| `email-outbox` | 1s | Immediately | Delivers due `email_outbox` rows, rendered emails, through the configured provider (Resend) under each row's idempotency key, retrying with backoff and failing rows past 20 hours. Always scheduled. In production the server refuses to start without a provider; elsewhere the sweep fails due rows unsent. See [`email_outbox.md`](email_outbox.md). |
| `email-outbox-purge` | 1h | After interval | Deletes sent `email_outbox` rows after 7 days and failed rows after 90. |
| `transcript-analysis-effects` | 60s, and on each wake | Immediately | Runs the effects completed transcript scans owe, in batches of 10 until a batch comes back short; see [Effects](transcript_suggestions.md#effects). Always scheduled, so effects owed while `ASSEMBLY_AI_API_KEY` was set still run. |
| `transcript-analysis-effects-purge` | 1h | After interval | Deletes failed `transcript_analysis_effects` rows 90 days after they failed. |
| `coaching-session-pending-reschedule` | 15s | Immediately | Emails a single session's net reschedule once it settles (`SESSION_RESCHEDULE_SETTLE_SECONDS`, default 60, capped by `SESSION_RESCHEDULE_SETTLE_MAX_SECONDS`, default 300). Writes the composed email to the email outbox, restamps each member's notice and settles the row in one transaction. Always scheduled: without `FRONTEND_BASE_URL` it drops due rows unsent, since a pending row suppresses the session's reminder. Also settles invites owed after a kind switch, a session's or a series', writing each to the email outbox with its `SEQUENCE` bump. Last, when `FRONTEND_BASE_URL` is set, emails the coach of each move request and each session request pending for the settle period, at most 20 of each kind a tick, recording `coach_notified_at` and writing the email in one transaction; see [Move Requests](email_notifications.md#move-requests) and [Session Requests](email_notifications.md#session-requests). |
| `meeting-recording-stall` | 15m | Immediately | Claims up to 25 recordings with a bot that have not ended and have not changed for `MEETING_RECORDING_STALL_TIMEOUT_MINUTES` (default 60), stamping each changed so one left unsettled waits a full timeout before its next check. Asks Recall.ai about each, then completes and transcribes one whose bot recorded, fails one whose bot left without recording with the reason, and leaves the rest. A recording older than Recall.ai's 7-day retention is failed as `recording_expired` rather than transcribed late, and a bot Recall.ai no longer knows fails its recording only past that retention. End times come from when Recall.ai says the bot left the call. Every write is conditional on the recording not having ended. Not scheduled when Recall.ai is not configured. |
| `active-users` | 5m | After interval | Logs `[active-users] active=N inactive=N sse_connections=N` for the observability dashboard: distinct signed-in users (unexpired sessions) with and without an open SSE connection. Lives in `web`, not `domain/src/jobs/`, because it reads the SSE registry. Waits one interval so tabs reconnect after a restart before the first count. The line's format is shared with `refactor-platform-observability`. |

The session-store expiry task in `web::init_server` stays hand-rolled: it is
`tower_sessions`' own `continuously_delete_expired` helper, not one of our jobs.

## Adding a job

1. Implement `Job` in a new submodule of `domain/src/jobs/`.
2. Register it in `web::init_server` via `Scheduler::spawn`.
3. If the job acts on rows and must not double-act, claim them the way
   `claim_due_reminders` does — do not select-then-update in two statements.
4. Return `Outcome::IDLE` on a quiet tick.

## Key files

| File | Role |
|---|---|
| `domain/src/jobs/mod.rs` | `Job` trait, `Context`, `Outcome`, `Scheduler` |
| `domain/src/jobs/session_reminder.rs` | Upcoming-session reminder sweep |
| `domain/src/jobs/action_due_reminder.rs` | Actions-due reminder sweep |
| `domain/src/jobs/password_reset.rs` | Password-reset attempt retention sweep |
| `domain/src/jobs/coaching_session_pending_reschedule.rs` | Settled-reschedule email sweep |
| `domain/src/jobs/email_outbox.rs` | Email outbox delivery sweep and purge |
| `domain/src/jobs/transcript_analysis_effects.rs` | Transcript analysis effects sweep and purge |
| `entity_api/src/coaching_session_pending_reschedule.rs` | `claim_due` / `complete` / `release` (lease-based claim) |
| `entity_api/src/coaching_session.rs` | `claim_due_reminders` / `lock_reminder_claim` / `release_reminder_claim` |
| `web/src/active_users.rs` | Signed-in active/inactive user count for the dashboard |
| `web/src/lib.rs` | Registers the jobs at server start |
