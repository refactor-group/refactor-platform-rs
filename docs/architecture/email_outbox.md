# Email outbox

Every email the backend sends is written as a row in `refactor_platform.email_outbox`, in
the same database transaction as the change it announces. A row holds a fully rendered,
provider-neutral email (`OutgoingEmail`: from, to, reply-to, subject, HTML, plain text,
attachments), never a provider's template request. One background sweep is the only code
that hands outbox email to a provider. This document describes that system and the
guarantees it makes. Every sender has moved onto it, and no email is sent through a
Resend-hosted template.

## Guarantees

| Guarantee | How |
|---|---|
| **Never lost.** A committed change always owes its email; a rolled-back change owes none. | The row is inserted on the caller's transaction. |
| **Never sent twice.** | Each row's id is its Resend `Idempotency-Key` (`email-outbox/{id}`). Every attempt sends the same stored body under the same key, so Resend delivers it once. |
| **Survives crashes and deploys.** | Rows are durable. A claim is a lease; a row whose sender died is claimable again when the lease lapses. The key makes the repeat safe. |
| **Safe with many replicas.** | Rows are claimed with `FOR UPDATE SKIP LOCKED` and every state change is conditional on the caller still holding the claim. |
| **Ordered per conversation.** | A row is not claimed while an older pending row exists for the same subject and recipient. Writers to one conversation are serialized by a transaction-scoped advisory lock taken before the rows are stamped, so rows are ordered by commit, assuming replica clocks are NTP-synced. |
| **Never outlives the key window.** | Resend remembers a key for 24 hours. A row older than 20 hours is failed without an attempt, so a late retry can never become a duplicate. |
| **Never sends a dead link or a stale date.** | A row written with a deadline is failed unsent once the deadline passes, and a newer email in its token conversation fails the older unsent one and ends the deadline of one in flight. |
| **A render error never undoes the user's action.** | Senders render before enqueueing and log and skip a render or configuration failure. Only the insert itself can fail the caller's transaction. |
| **Requests never wait on Resend.** | Requests only insert rows. |

Delivery is attempted at least once and delivered at most once within the key window.
One edge: a row Resend accepted whose "sent" write then failed is retried; if that retry
falls after the 20-hour cutoff it is recorded as failed although it was delivered.

## Why an outbox, given "sweeps, not a queue"

[`background_jobs.md`](background_jobs.md) rejects a durable queue because a queued job is
told at enqueue time what work exists and goes stale when state changes. That applies to
work derived from state, such as a reminder ("the session starts in 24 hours"). It does
not apply to an email that records an event ("this session was scheduled for 15:00"):
the event stays true after later edits, and a later edit writes its own email. So:

- Derived work stays a sweep over current rows (reminders, reschedule settling, owed
  invites, purges). Such a sweep decides an email is owed and writes an outbox row.
- The outbox carries only event emails, rendered when written and sent verbatim.

## Why not a crate

Evaluated: apalis, graphile_worker, pgmq, underway, sqlxmq, fang, obix, outbox-postgres.

- SeaORM 2's `DatabaseTransaction` exposes no sqlx transaction, so no crate's typed
  enqueue API can join our transaction; every one would need raw SQL against its schema.
- Most still depend on sqlx 0.8, which would need a second sqlx and a second pool.
- The rest bring a fixed schema of their own, migrations run at worker startup outside
  `migrationctl`, session advisory locks, `LISTEN`, or an extension DigitalOcean does not
  offer, each of which conflicts with the PgBouncer transaction-mode pool or with our
  migration rules.

What an email outbox needs is small: an insert, a `SKIP LOCKED` claim with a lease,
backoff, a terminal failed state and an idempotency key. It follows patterns this
codebase already uses (`coaching_session_pending_reschedule`).

## Data model

`refactor_platform.email_outbox`:

| Column | Meaning |
|---|---|
| `id` uuid | Row id; the Resend idempotency key is derived from it. |
| `kind` text | Stable notification name, for logs and audit. |
| `subject_key` text | Ordering scope: `coaching_relationship/{id}` for every session and series email except the reminder, and for the requested and declined emails of both kinds of request, `user/{id}/{purpose}` for an email carrying an expiring link (`setup`, `password_reset`), `user/{id}` otherwise (the reminder, action assigned, suggested actions, added to organization). |
| `recipient_user_id` uuid | Addressee; cascades on user delete. |
| `position` smallint | Order within the batch that wrote it. |
| `request` jsonb null | The rendered `OutgoingEmail`, sent as stored on every attempt. Present exactly while the row is pending (CHECK `email_outbox_request_only_while_pending`). |
| `state` text | `pending`, `sent` or `failed` (CHECK constraint, not a Postgres enum). |
| `attempts` smallint | Attempts so far. |
| `not_before` timestamp | Earliest next attempt. |
| `deadline` timestamp null | When sending stops being worth it: when the email's link expires, when an actions-due reminder's due day begins, for a move-requested email, when its session starts or its requested start passes, whichever is first, or, for a session-requested email, when its requested start passes. Unset for every other email. |
| `claim_id` uuid null, `lease_until` timestamp null | The current claim and when it lapses. |
| `last_error` text null | Last failure as Resend described it. Never the body. |
| `created_at`, `updated_at`, `finished_at` | `finished_at` is set when the row becomes `sent` or `failed`. |

Timestamps the sweep compares (`not_before`, `lease_until`, `deadline`) are naive UTC
`TIMESTAMP`s written from the app clock. Pending rows are ordered by `(created_at, position, id)`. Partial indexes on pending rows
serve the claim and the ordering check; a partial index on finished rows' `finished_at`
serves the purge.

### Privacy

Bodies hold addresses, names, meeting links, session details and, for welcome and
password-reset emails, the raw sign-in link, which is stored nowhere else
(`magic_link_tokens` holds only its hash). A body is kept only while its row is pending:
it is cleared the moment the row finishes (sent, rejected, superseded by a newer email, or
failed by the sweep once past its deadline, which is the token's expiry), which the CHECK
enforces. Sent rows are deleted after 7 days and failed rows after 90, and bodies are never
logged. So a stored
link is always one whose email has not been sent yet, and it stops working once its token
expires or a newer link for the same user and purpose ends it, even while a replaced row
still in flight holds it.

## Lifecycle

```
pending ──claim──▶ claimed ──Accepted──▶ sent
   ▲                  │  ├──Rejected, or a Retry due at or past the deadline──▶ failed
   └──Retry(backoff)──┘  └──older than 20h or past its deadline──▶ failed (no attempt)
pending (unclaimed) ──replaced by a newer email in its conversation──▶ failed
```

- **Claim**, one statement: pending rows whose `not_before` has passed, whose lease is free
  or lapsed, and with no older pending row for the same subject and recipient; oldest
  first, at most a batch, `FOR UPDATE SKIP LOCKED`. Sets the claim and the lease and
  counts the attempt.
- **Accepted**: Resend's 2xx, or its 409 `invalid_idempotent_request`, which means it
  already sent an email under this key.
- **Retry**: timeouts, connection errors, 429, 5xx, and the 409
  `concurrent_idempotent_requests`. The next attempt waits for the backoff or Resend's
  `Retry-After`, whichever is longer.
- **Rejected**: any other 4xx. Logged at ERROR. A failed row no longer blocks later rows.
- **Lapsed**: a claimed row past the earlier of its 20-hour cutoff and its deadline is failed
  without an attempt, with "expired before it could be sent" or "deadline passed before it
  could be sent", logged at ERROR as "expired after" or "cannot meet its deadline after". So
  a deadline already past at enqueue fails at the first claim. A retry whose next attempt
  would come at or past the deadline is failed at once with "would miss its deadline: "
  and the provider's error, logged at ERROR as "cannot meet its deadline after" too.

### Deadlines and token conversations

An email carrying a link whose token expires is written with `email_outbox::replace`, not
`enqueue`, with the token's expiry as its deadline, in the user's token conversation for
that purpose (`Subject::Token`). That conversation never waits behind the user's other
emails, so a stuck reminder cannot hold up a password reset. `replace` takes the
conversation lock, fails every pending row in it that no live lease holds ("superseded by
a newer email", body cleared), then sets the deadline of every row still pending to now
(one claimed between the two statements included), then writes the new row, so a second reset leaves only the newest link deliverable. A row already in flight
keeps its claim and body, so a delivery under way still records as sent; if it is released
for a retry instead, it fails unsent at its next claim. A pending row past its deadline
never holds back the rows behind it, so the new one is sent at once.

Any `Envelope` may carry a deadline, for an email whose words go wrong at a known instant
with no newer email to replace it; `enqueue` writes it as given, in the usual conversation,
superseding nothing. The actions-due reminder sets the start of the due day, so a delivery
delayed past midnight is failed rather than saying "due tomorrow" on the day itself. The
move-requested email sets the earlier of its session's start and its requested start, so the
coach is never asked to move a session that has begun, or to a time that has passed. The
session-requested email sets its requested start, so the coach is never asked for a time
that has passed. Such a failure logs at ERROR like any other missed deadline. A deadline is not a priority or a send
time: every other email leaves it unset and is bounded by the 20-hour cutoff alone.

Constants, not configuration: tick 1s, batch 10, concurrency 5, lease 5 minutes, backoff
30s doubling to a 30-minute cap, cutoff 20 hours, retention 7 days for sent rows and 90 for failed ones. The sweep polls
every second instead of waking on commit: one indexed query on an empty partial index is
cheaper than threading a wake handle through every sender, and `LISTEN`/`NOTIFY` does not
work through the transaction-mode connection pool. A row whose stored email no longer
parses is failed with "stored email could not be read", never sent.

## Providers

The provider sits behind the `Mailer` trait, which takes an `OutgoingEmail` and returns a
provider-neutral `Receipt`. `domain::gateway::mailer::from_config` is the one place that
chooses the provider; today that is Resend, whose `Mailer` maps the email onto its send
fields. In production the server refuses to start when no provider is configured or it
fails to build. Elsewhere the sweep warns once at startup and fails each due row with
"email is not configured", so pending bodies never pile up.

## Alerts

A request that writes an email answers before it is sent, so an email that can never be sent
reaches nobody unless the sweep's log is watched. The sweep logs each such row once, at
ERROR, as `[email-outbox] <kind> email <id> <outcome>`, where the outcome is `was rejected`,
`expired after`, `cannot meet its deadline` or `stored email could not be read`. Retries log
at WARN and need no alert; rows replaced by a newer email, and rows drained on a stack with
no provider, are failed without an ERROR line. One exception: a row replaced while a failed
send of it is being retried logs `cannot meet its deadline` at its next claim, so the alert
can fire for an email the user already asked for again. The failed row keeps its kind, recipient,
subject and the provider's reason in `last_error` for 90 days, so an alert can be traced to
the user it missed.

The status dashboard counts these lines by kind and outcome, and an alert fires on any:

```logql
sum by (kind, outcome) (count_over_time({service="rust-app"} |= "[email-outbox]"
  | regexp `\[email-outbox\] (?P<kind>\S+) email \S+ (?P<outcome>was rejected|expired after|cannot meet its deadline|stored email could not be read)`
  | outcome != "" [5m]))
```

## Code layout

| Layer | What |
|---|---|
| `entity::email_outbox` | The row. |
| `entity_api::lease` | The claim and held-claim filter the outbox shares with pending reschedules, pending invites and transcript analysis effects. |
| `entity_api::email_outbox` | `insert`, `claim`, `mark_sent`, `release`, `fail`, `purge`: one statement each, every transition filtered by the held claim. `supersede`: two statements over one conversation, failing its unleased pending rows, then setting every row still pending's deadline to now. |
| `domain::email_outbox` | `OutgoingEmail`, `Envelope` (the email with its subject, recipient and optional deadline), `enqueue`, `TokenEnvelope` (an email carrying a user's expiring link, with its purpose and deadline), `replace` (writes a `TokenEnvelope` in its token conversation, superseding the older rows there), the `Mailer` trait and its `Receipt`, `RetryPolicy` with `lapsed`, and the pure `settle`, which maps a receipt to the row's next state. |
| `domain::gateway::mailer` | `from_config`: the configured `Mailer`, if any; `ensure_configured`: a config error when no provider is configured, for a write that must not queue email that cannot leave. |
| `domain::gateway::resend` | `Mailer` for Resend: maps an `OutgoingEmail` onto its send fields and classifies responses into `Receipt`. |
| `domain::jobs::email_outbox` | The sweep and the purge, composed from a `Mailer` and a `RetryPolicy`. |

## Phases

1. This infrastructure, with no sender moved. No behavior change.
2. Senders move one at a time as their templates are rendered in-repo on the shared
   layout (issue #525, [Email composition](email_composition.md)). Each sender's move
   ports its template, renders and enqueues in the transaction it announces, and retires
   its `*_TEMPLATE_ID`. Sweeps that decide an email is owed (reminders, pending
   reschedules, owed invites) claim, render and enqueue in one transaction. The
   single-session cancellation, session scheduled and session rescheduled emails, the
   session and series invites the pending reschedule sweep owes, every series email
   (scheduled, rescheduled and cancelled), the action-assigned email, the session
   reminder, the added-to-organization email, the welcome email and the password-reset
   email have moved. A session, series or welcome email resent on request goes through the
   outbox too, so its 2xx means the email is queued: a provider rejection shows on the
   outbox row, not in the response, and the resend fails first when no provider is
   configured. The welcome and password-reset
   emails are written with `replace`, each as a `TokenEnvelope` whose deadline is its
   link's expiry. The password-reset email is written by the reset request's background
   task, after the response, so a failure to write it is logged rather than returned.
3. Every sender has moved: `gateway::resend::Client::send_email` and the template path are
   removed. The outbox is the only way email leaves.
