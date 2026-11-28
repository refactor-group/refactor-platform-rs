# Manual Test Plan: Upcoming-Session Reminder Emails

Covers the `session-reminder` background sweep: a composed reminder email written to the
email outbox for each participant the relationship reminds (a coaching relationship's
coachee, both colleagues) a configurable lead time (default 24 hours) ahead of a session,
plus the claim bookkeeping that keeps it exactly-once across replicas and re-arms it on a
reschedule.

Related: PR #395.

## What is implemented (expected behavior)

A sweep runs every `SESSION_REMINDER_POLL_MINUTES` (default 15), starting immediately at
process start rather than one interval later. Each tick:

1. Selects sessions starting in `(now, now + lead]`, more than `lead` after the coachee
   was last told the time, whose coachee has no current claim. When the coachee was last
   told is their own row in `coaching_session_notices`; a coachee with no row counts as
   never told, so the session is reminded.
2. Claims them by upserting into `coaching_session_reminders`, keyed
   `(coaching_session_id, user_id)`, storing the session's `date` in `sent_for_start`.
3. For each claimed pair, in one transaction: locks the session, checks the claim still
   holds, writes the reminder to `email_outbox` and keeps the claim. Then it reports
   `processed N item(s)`. The `email-outbox` sweep delivers the row within about a second.

The claim is the write itself. The unique index arbitrates between replicas, and the
`WHERE` on the `DO UPDATE` means an already-current pair is not returned, so a reminder
is not resent every tick.

Storing the session's start rather than a "sent at" timestamp is what makes a reschedule
re-arm the reminder: the moved session no longer matches its own claim and falls back
into scope with no reschedule-path code involved.

Recipients are the coachee of a coaching relationship and both colleagues of a colleague
one; the table is keyed by recipient, so each has their own claim.

## Config

| Variable | Default | Effect |
|---|---|---|
| `FRONTEND_BASE_URL` | none | Unset disables the job entirely: no reminder can be composed |
| `SESSION_REMINDER_LEAD_HOURS` | `24` | How far ahead the reminder goes out, clamped to >= 1 |
| `SESSION_REMINDER_POLL_MINUTES` | `15` | Sweep cadence, clamped to >= 1 |

## Running this plan sends real email

A local backend using the dev `.env` mails real people. Point the backend at a mock
Resend and assert on the captured payload instead. `RESEND_BASE_URL` is configurable
(`service/src/config.rs`), so this needs no code change.

Save as `/tmp/mock_resend.py`:

```python
import json, http.server
class H(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get('content-length', 0)))
        with open('/tmp/resend_capture.jsonl', 'a') as f:
            f.write(json.dumps({'path': self.path, 'body': json.loads(body or b'{}')}) + '\n')
        code = 500 if __import__('os').path.exists('/tmp/resend_fail') else 200
        self.send_response(code); self.end_headers()
        self.wfile.write(b'{"id":"mock"}' if code == 200 else b'{"error":"boom"}')
    def log_message(self, *a): pass
http.server.HTTPServer(('127.0.0.1', 4555), H).serve_forever()
```

Touching `/tmp/resend_fail` flips it to failing, which is how the sad paths below force a
delivery error at the outbox sweep. A `RESEND_API_KEY` must be present or the client refuses to build; the
mock never checks its value.

## Setup

1. Apply migrations so `coaching_session_reminders` exists.
2. Start the mock: `python3 /tmp/mock_resend.py &`
3. Start the backend on a spare port with a short lead and cadence so cases are
   observable in seconds rather than hours:

```
RESEND_BASE_URL=http://localhost:4555 \
RESEND_API_KEY=re_mock_capture_key \
FRONTEND_BASE_URL=http://localhost:3000 \
SESSION_REMINDER_LEAD_HOURS=1 \
SESSION_REMINDER_POLL_MINUTES=1 \
  ./target/debug/refactor_platform_rs -l INFO --port 4001
```

4. A coaching relationship whose coachee you can identify. Sessions are seeded directly
   in SQL below so the cases are deterministic.

Reset between cases with:

```sql
DELETE FROM refactor_platform.coaching_session_reminders;
```

---

## Happy paths

### H1. A session inside the lead window is reminded exactly once

Seed a session 30 minutes out (inside a 1 hour lead), then wait one tick.

- **Expect** log `[session-reminder] processed 1 item(s)`.
- **Expect** one `email_outbox` row of kind `session_reminder`, `subject_key`
  `coaching_relationship/<relationship id>`, addressed to the coachee, not the coach.
- **Expect** one capture in `/tmp/resend_capture.jsonl` addressed to the coachee, with no
  template: a rendered subject `Your coaching session with <coach> is coming up`, `html`
  and `text` bodies, and no attachment.
- **Expect** one row in `coaching_session_reminders` whose `user_id` is the coachee and
  whose `sent_for_start` equals the session's `date`.

### H2. It is not resent on later ticks

Leave the backend running through several more ticks after H1.

- **Expect** no further captures and no growth in the row count.
- **Expect** ticks log at debug only (`nothing due`), never `processed`.

This is the guard that matters most. Losing it means every coachee is emailed every poll
interval.

### H3. A session outside the window is left alone until it comes due

Seed a session 3 hours out with a 1 hour lead.

- **Expect** no email and no claim row while it sits outside the window.
- Restart with `SESSION_REMINDER_LEAD_HOURS=4`.
- **Expect** it is claimed and emailed on the first tick after restart, since due-ness is
  re-derived every tick rather than scheduled at booking time.

### H4. Rescheduling re-arms the reminder

After H1, move the session's `date` forward by 15 minutes (keeping it inside the window).

- **Expect** a second email for the same session on the next tick.
- **Expect** the existing row's `sent_for_start` updated to the new `date`, still one row.

### H5. Notice already given suppresses the reminder

Notice is how long before the session the coachee was last told its time: `date` minus the
coachee's notice row. It is set at booking, restamped on every reschedule whose email reached
the coachee, and on nothing else.

Create a session starting 20 minutes from now, with a 1 hour lead.

- **Expect** no reminder, ever. Booking it sent the scheduled-session email 20 minutes
  ahead, which is less than the lead, so a reminder would repeat what they were just told.

Now reschedule it, twice, and watch the boundary. With a 24 hour lead, a session moved to:

- **22 hours after the reschedule** -> **no reminder**. The reschedule email gave less than
  a day's notice, so it already served the purpose.
- **26 hours after the reschedule** -> **reminded**, once it enters the window. They will
  have known for more than a day by then.

The anchor is the reschedule, not the old start. The same move made a month early **is**
reminded about, because that email is a month stale by the time the session comes round.

Check the predicate without waiting on a tick:

```sql
SELECT n.notice_given_at IS NULL
       OR cs.date > (n.notice_given_at AT TIME ZONE 'UTC') + INTERVAL '24 hours' AS would_remind
FROM refactor_platform.coaching_sessions cs
JOIN refactor_platform.coaching_relationships cr ON cr.id = cs.coaching_relationship_id
LEFT JOIN refactor_platform.coaching_session_notices n
  ON n.coaching_session_id = cs.id AND n.user_id = cr.coachee_id
WHERE cs.id = '<session id>';
```

(A session with no coachee row is reminded: missing notice errs toward a reminder.)

### H5a. Only a schedule change restamps the notice

The one guarantee with no automated coverage at the database level, so worth doing by hand.

Take a session booked well in advance and note both participants' notice rows
(`coaching_session_notices`). Then, checking both after each:

- **Edit the title** -> unchanged.
- **Change the meeting URL** -> unchanged.
- **Open the session** so it hydrates -> unchanged. This is why `updated_at` cannot serve
  as the anchor: hydration moves it without telling anyone anything.
- **Move the start, or change the duration** -> restamped to now, but only once the
  reschedule email has actually gone out. Point the backend at the failing mock
  (`touch /tmp/resend_fail`) and move a session: the start changes, no email is sent, and
  both notice rows must be **unchanged**. Otherwise the coachee gets neither that email nor
  the reminder it would have suppressed.

A restamp on any of the first three would silently eat the notice the coachee already had
and suppress a reminder they are owed.

### H5b. The 1c migration settles notice before dropping the column

On a database at `m20261114_000003_drop_notes` (before phase 1c), seed: a session with no
notice rows, and one whose coachee row is a day older than its `coaching_sessions.notice_given_at`.
Note each session's column value, then apply the migrations.

- **Expect** the first session has a row for each participant at its old column value.
- **Expect** the second session's coachee row raised to its old column value, and its coach
  row unchanged: the column followed the coachee, so the sweep's answer is the same after the
  cutover.
- **Expect** `coaching_sessions.notice_given_at` gone and `scheduled_by_user_id` NOT NULL.
- `migrate down -n 2` -> the column is back, NOT NULL with default `now()`, each session's
  value its coachee row's, or its `created_at` where it has none.

### H5c. Only the coachee's own notice counts

The sweep reminds the coachee, so it measures the coachee's notice, not whoever was told
last. Take a session 12 hours out with a 24 hour lead and both notice rows stamped well in
the past (set them with psql), so it would be reminded.

- Set **the coach's** notice row to now -> **still reminded**. The coach being told says
  nothing about the coachee.
- Set **the coachee's** notice row to now -> **not reminded**. This is the row the sweep reads.
- Delete the coachee's notice row -> **reminded**, even with the coach's row at now. A session
  written outside the app (a repair script, a row deleted by hand) has no row, and a missing
  notice errs toward a reminder rather than silence.

Check each with the H5 query, or wait for a tick.

### H6. The first sweep runs at startup, not one interval later

Stop the backend, seed a session inside the window, restart.

- **Expect** `processed 1 item(s)` within seconds of startup, not after a full poll
  interval. Sessions that came due during a deploy or outage are still reminded.

### H7. A batch is bounded, and the remainder drains on later ticks

Exercised at the SQL level, since `MAX_PER_TICK` is 200 and seeding 200 sessions by hand
is not worth it. Run the claim statement from `docs/architecture/background_jobs.md`
with `LIMIT 2` against a set of due sessions.

- **Expect** exactly 2 claimed, with the remainder still unclaimed and picked up by a
  subsequent run.

---

## Sad paths

### S1. No frontend URL means the job never runs

Restart with `FRONTEND_BASE_URL` unset.

- **Expect** one startup warning `[session-reminder] FRONTEND_BASE_URL is not set,
  reminders disabled` and no `[session-reminder] scheduled every Ns` line.
- **Expect** no claim rows written and no outbox rows, ever. The feature is dark, not
  broken: nothing else in the app changes behavior.

### S2. A delivery failure is the outbox's to retry

`touch /tmp/resend_fail` so the mock returns 500, then seed a session inside the window.

- **Expect** the claim row kept and one `session_reminder` outbox row, which the
  `email-outbox` sweep retries with backoff.
- `rm /tmp/resend_fail`, then wait for the outbox backoff.
- **Expect** the reminder delivered once, and no second outbox row on later reminder ticks.

A failed write to the outbox itself (for example a dropped table) rolls back and releases
the claim, so the next tick retries it; that path is covered by
`domain/src/jobs/session_reminder_sqlite_tests.rs::a_failed_write_releases_the_claim_and_writes_nothing`.

### S3. Deleting a session removes its claim

Claim a session (H1), then delete the session row.

- **Expect** the claim row is gone via `ON DELETE CASCADE`, with no orphan left.
- **Expect** no email is attempted for it afterwards. Nothing queued survives a
  cancellation.

### S4. Past and in-progress sessions are never reminded

Seed one session an hour in the past and one starting exactly now.

- **Expect** neither is claimed. The window is half-open on the near side (`date > now`);
  a session already under way is past reminding.

### S5. Two replicas do not double-send

Start a second backend on another port against the same database, both with a 1 minute
cadence, then seed a session inside the window.

- **Expect** exactly one outbox row and one email total across both processes.
- **Expect** one claim row. Whichever replica loses the `ON CONFLICT` race gets no row
  back from `RETURNING` and writes nothing.

S11 covers the harder half of this: two replicas that both legitimately claim the same
pair at different starts, where the loser must not undo the winner's work.

### S6. Blank tuning values fall back instead of crashing

Restart with `SESSION_REMINDER_LEAD_HOURS=` and `SESSION_REMINDER_POLL_MINUTES=` set to
empty strings, which is what a Compose file produces for an unset host variable.

- **Expect** the process starts and schedules every 900s. Empty env is treated as unset
  (`sanitize_empty_env`), so clap falls back to its defaults rather than failing to parse
  an empty string as a number.

### S7. Zero and absurd values are clamped

Restart with `SESSION_REMINDER_LEAD_HOURS=0` and `SESSION_REMINDER_POLL_MINUTES=0`.

- **Expect** `[session-reminder] scheduled every 60s`, not a tight loop against the
  database.
- **Expect** the lead is 1 hour, not 0, so sessions cannot slip between two ticks
  unreminded.

### S10. A former organization member is not reminded

Removing someone from an organization deletes their `user_roles` row but deliberately
leaves their coaching relationships and sessions in place, so nothing else stops the
sweep from mailing them.

Seed a session inside the window for a coachee, then remove that coachee from the
session's organization before the next tick.

- **Expect** no email and no claim row for them, on that tick and every tick after.
- **Expect** a session for a coachee who is still a member, in the same organization, is
  still claimed and emailed on that same tick.
- Re-add the coachee to the organization.
- **Expect** they become eligible again and are reminded on the next tick, since
  eligibility is re-derived per tick rather than recorded at claim time.

This is the case with the longest exposure if it regresses. Unlike the scheduled or
cancelled emails, which fire once on a user action, the sweep would keep mailing a removed
member session, coach, and meeting details for every future session indefinitely.

Then the harder half, a removal that lands **after** the claim. Membership is read again
for each claimed pair just before its transaction, so a coachee removed between the claim
and their turn in the batch is skipped: no outbox row, and their claim row is gone, so
re-adding them before the session restores their reminder rather than leaving it marked as
already sent. The log records them as no longer a member, not as a failure. Covered by
`domain/src/jobs/session_reminder_sqlite_tests.rs::a_recipient_no_longer_a_member_is_skipped_and_released`.

### S11. A claim taken over writes nothing

Each claimed pair's transaction locks the session, then its claim row by `claim_id`, before
writing. A claim another replica has since replaced (after a reschedule, say) no longer
matches, so the older holder writes nothing and leaves the newer claim alone. A moved
session releases the claim instead of writing, so the next tick decides afresh against the
current start. Reproducing the interleaving by hand needs two replicas and a reschedule
landing between one replica's claim and its transaction, which is too narrow to hit
reliably; it is covered by
`domain/src/jobs/session_reminder_sqlite_tests.rs::a_claim_taken_over_writes_nothing_and_leaves_the_newer_claim`
and `::a_session_moved_after_its_claim_writes_nothing_and_releases_it`.

### S12. A coachee who is only a global SuperAdmin is still reminded

A global SuperAdmin holds a `user_roles` row with a NULL `organization_id` and no
per-organization row, so an exact organization match would exclude them.

Seed a session inside the window whose coachee holds only the global SuperAdmin role.

- **Expect** they are claimed and emailed like any other coachee, matching how
  `user_role::retain_organization_members` treats them.

In practice a coachee also holds a role in that organization, so this is guarding the
predicate's agreement with the canonical one rather than a reachable state today.

### S13. A zero lead time suppresses only what the job will sweep

Set `SESSION_REMINDER_LEAD_HOURS=0` before applying the migration to a database with
sessions spread across the next day.

- **Expect** the backfill stamps only sessions within **one** hour, matching the runtime's
  own clamp, not a full day.
- **Expect** a session three hours out is left unstamped and is reminded when it enters
  the one-hour window.

Suppressing a wider window than the job sweeps marks sessions as reminded that no email
was ever sent for, and the sweep then skips them permanently. There is no unit test for
this: the lead resolution lives in the migration crate, where this repo does not keep
tests.

### S8. The migration suppresses a deploy-time blast

On a database with existing sessions, apply the migration fresh.

- **Expect** every session at or inside `now + 24h` gets a claim row for its coachee, and
  sessions further out get none.
- **Expect** starting the backend afterwards emails nobody about sessions that were
  already imminent at deploy time.

### S9. The migration is reversible

Run the migration's `down`.

- **Expect** `coaching_session_reminders` is dropped cleanly, with no leftover constraint
  or index and no change to `coaching_sessions`.

---

## Automating this

H1 through H5 and S2 through S5 are all reachable from SQL seeding plus outbox, log and
capture assertions. H5 needs the coachee's notice row controlled rather than stamped at
insert, so seed it explicitly. S1, S6, and S7 require a
process restart with different env, so they suit a shell-driven matrix rather than an
in-process test. S8 and S9 need a database that has not had the migration applied.
