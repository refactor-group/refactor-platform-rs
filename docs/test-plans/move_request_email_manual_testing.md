# Manual Test Plan: Move Request Emails

Covers the two emails about a request to move a coaching session: the move-requested email
to the coach, written by the `coaching-session-pending-reschedule` sweep once a request has
stayed pending for the settle period, and the move-declined email to the requester, written
when the coach declines. Also covers `coach_notified_at`, which keeps the coach email to one
per request, the rules that leave a request owed nothing, and the migration that adds the
column.

The plan makes requests through the API, adjusts rows in SQL where a case needs a state the
API can't reach quickly, waits for the sweep, and reads results back from psql, the mock
Resend's capture file and the backend log. The request UI is the frontend's to test.

Design: `docs/architecture/email_notifications.md` (Move Requests),
`docs/architecture/email_composition.md`, `docs/architecture/email_outbox.md`,
`docs/architecture/background_jobs.md`.

## What is implemented (expected behavior)

The sweep runs at startup and then every 15 seconds. Its last step reads the requests whose
coach is owed an email, oldest first, at most 20 a tick. A request is owed one while:

- it is `pending` and `coach_notified_at` is null;
- it was made at least `SESSION_RESCHEDULE_SETTLE_SECONDS` ago;
- its `requested_start` and its session's start are both still ahead;
- its session has no `coaching_session_pending_reschedules` row (a change participants
  haven't been told);
- the coach and the coachee are both still in the relationship's organization, and it is not
  archived.

For each, one transaction locks the session and then the request, rechecks the same rule,
sets `coach_notified_at` and writes one `email_outbox` row of kind `move_requested` to the
coach, `subject_key` `coaching_relationship/<relationship id>`, with `deadline` at the
earlier of the session's start and the requested start. A database failure leaves the
request owed for the next tick; any other failure records it handled unemailed and logs it
at ERROR. Without `FRONTEND_BASE_URL` the step does nothing.

Declining writes one `move_declined` row to the requester, in the same conversation and with
no deadline, in the decline's transaction, while that transaction finds the requester still
in the organization and the organization not archived. A decline the API refuses writes
nothing.

## Needs

- **A throwaway Postgres.** The migration case rolls a migration back, and the cases change
  roles, sessions and requests. Run it against a database of its own on its own port, never
  the shared local database on 5432. Setup starts one in Docker on 5434.
- **Email:** the dev `.env` sends real email through Resend. Every step points the backend at
  a mock Resend with `RESEND_BASE_URL`. Do not run it without the mock.
- Docker, psql, `jq`, and a built backend (`cargo build`).
- Env vars when starting the backend: `RESEND_BASE_URL`, `RESEND_API_KEY` (any non-empty
  value), `FRONTEND_BASE_URL`, `SESSION_RESCHEDULE_SETTLE_SECONDS` (30 here, to keep waits
  short), and `--database-url` for the throwaway database.

## Setup

1. Start the throwaway database, migrate and seed it:

   ```sh
   docker run -d --rm --name move_request_pg -e POSTGRES_USER=refactor \
     -e POSTGRES_PASSWORD=password -e POSTGRES_DB=refactor -p 5434:5432 postgres:16
   export DB=postgres://refactor:password@localhost:5434/refactor
   psql "$DB" -c 'CREATE SCHEMA refactor_platform' \
     -c 'ALTER ROLE refactor SET search_path TO refactor_platform, public'
   DATABASE_URL=$DB cargo run -p migration -- up -s refactor_platform
   DATABASE_URL=$DB cargo run --bin seed_db
   ```

   Every `psql` below is `psql "$DB"`. Check before going on that it says port 5434.
2. Save and start the mock Resend from
   [`email_outbox_manual_testing.md`](email_outbox_manual_testing.md) (its Setup steps 1 and
   2).
3. Keep this helper, which (re)starts the backend; `email_capture` prints the newest
   capture's recipient, subject, text and HTML:

   ```sh
   restart_backend() {
     [ -n "$BACKEND_PID" ] && kill "$BACKEND_PID" && wait "$BACKEND_PID" 2>/dev/null
     RESEND_BASE_URL=http://localhost:4555 \
     RESEND_API_KEY=re_mock_capture_key \
     FRONTEND_BASE_URL=http://localhost:3000 \
     SESSION_RESCHEDULE_SETTLE_SECONDS=30 \
       ./target/debug/refactor_platform_rs -l INFO --port 4001 --database-url "$DB" \
       >> /tmp/move_request_backend.log 2>&1 &
     BACKEND_PID=$!
     sleep 5
   }
   email_capture() { tail -1 /tmp/resend_capture.jsonl | jq -r '.body | .to[0].email, .subject, .text, .html'; }
   restart_backend
   ```

4. Log in both seeded participants and keep the API helpers:

   ```sh
   BASE=http://localhost:4001
   VER='x-version: 1.0.0'
   login() { curl -s -c "/tmp/$1.jar" -X POST "$BASE/login" \
     -H 'content-type: application/x-www-form-urlencoded' \
     --data-urlencode "email=$2" --data-urlencode "password=$3" -o /dev/null -w '%{http_code}\n'; }
   login coachee calebbourg2@gmail.com password
   login coach james.hodapp@gmail.com password
   # ask <session> <start> [note]: the coachee asks; prints the request.
   ask() { jq -n --arg s "$2" --arg n "${3:-}" '{requested_start: $s, note: (if $n == "" then null else $n end)}' |
     curl -s -b /tmp/coachee.jar -H "$VER" -H 'content-type: application/json' \
       -X POST "$BASE/coaching_sessions/$1/move_requests" -d @-; echo; }
   # answer <jar> <session> <request> <accept|decline|withdraw> [json body]
   answer() { curl -s -b "/tmp/$1.jar" -H "$VER" -H 'content-type: application/json' \
     -X POST "$BASE/coaching_sessions/$2/move_requests/$3/$4" ${5:+-d "$5"}; echo; }
   ```

## Fixture

Run in psql. It puts the coach in `America/Chicago` and the coachee in `Europe/London`, so
each email's times show the recipient's own zone, and adds a session a week out, on the
minute, so it is well outside the coach's default 24-hour notice.

```sql
SET search_path TO refactor_platform;
SELECT r.id AS rel, r.coach_id AS coach, r.coachee_id AS coachee, r.organization_id AS org
FROM coaching_relationships r JOIN users u ON u.id = r.coachee_id
WHERE u.email = 'calebbourg2@gmail.com' \gset
UPDATE users SET timezone = 'America/Chicago' WHERE id = :'coach';
UPDATE users SET timezone = 'Europe/London' WHERE id = :'coachee';

PREPARE seed_session AS
INSERT INTO coaching_sessions (id, coaching_relationship_id, date, duration_minutes, ical_sequence,
                               scheduled_by_user_id, created_at, updated_at)
VALUES (gen_random_uuid(), :'rel', date_trunc('minute', now() AT TIME ZONE 'UTC') + interval '7 days',
        60, 0, :'coach', now(), now())
RETURNING id AS session, to_char(date + interval '1 day 2 hours', 'YYYY-MM-DD"T"HH24:MI:SS') AS asked,
          to_char(date + interval '1 day 3 hours', 'YYYY-MM-DD"T"HH24:MI:SS') AS asked_later;
EXECUTE seed_session \gset
```

In the shell, set `S=<session>`, `ASKED=<asked>` and `LATER=<asked_later>` from what it
printed. Run `EXECUTE seed_session \gset` again for a fresh session whenever a case says so.

Read the state back with:

```sql
SELECT id, coaching_session_id, status, requested_start, created_at, coach_notified_at
FROM coaching_session_move_requests ORDER BY created_at;

SELECT kind, subject_key, recipient_user_id, state, deadline
FROM email_outbox WHERE kind LIKE 'move_%' ORDER BY created_at;
```

Reset between cases:

```sql
DELETE FROM coaching_session_move_requests;
DELETE FROM email_outbox;
```

and `: > /tmp/resend_capture.jsonl`. "Wait out the settle" below means wait 60 seconds:
the 30-second settle period plus two sweep ticks.

---

## Cases

### A. The coach is emailed once after the settle period

Ask with a note that holds markup and a line break:

```sh
ask $S $ASKED $'I have a <b>conflict</b> that morning.\nCould we try the afternoon?'
```

- **Expect** a 201 in the envelope's `status_code`, the request `pending`, and no
  `coach_notified_at` field in the response.
- Within 15 seconds, **expect** no `move_requested` row and `coach_notified_at` null: the
  request has not settled.

Wait out the settle.

- **Expect** one `move_requested` row, `subject_key` `coaching_relationship/<rel>`,
  `recipient_user_id` the coach, `sent`, its `deadline` equal to the session's `date`.
- **Expect** the request's `coach_notified_at` set, a few seconds after `created_at` plus 30
  seconds.
- **Expect** `email_capture` to show, addressed to `james.hodapp@gmail.com`:
  - subject `Caleb Bourg asked to move your coaching session on <Ddd, Mon D>`, the session's
    current day in Chicago;
  - heading `Caleb Bourg requested to reschedule an upcoming coaching session`;
  - in the HTML's hidden preview line, `Requested time: <Weekday, Month D> at <time>. Your
    current coaching session with Caleb remains in place until you accept or decline their
    request.`, adding `, YYYY` only when the year is not the current one;
  - `Now:` the session's start and `Requested:` the asked start, both as Chicago reads them,
    in bold;
  - `Note from Caleb:` with the note in regular weight, escaped in the HTML
    (`&lt;b&gt;conflict&lt;/b&gt;`, no `<b>` tag), its line break as `<br>`, and verbatim in
    the text;
  - a `Review request` button (`Review request:` in the text) linking to
    `http://localhost:3000/coaching-sessions/<session>`, and no attachment;
  - the closing line `You can accept or decline from the session page. Your current coaching
    session with Caleb remains in place until you accept or decline their request.`

Wait out the settle again.

- **Expect** still one `move_requested` row and one capture: the coach is emailed once.

### B. A quick replacement sends one email, about the newer request

Reset. Ask, then within 30 seconds ask again for a later start:

```sh
ask $S $ASKED
ask $S $LATER
```

- **Expect** the first request `withdrawn` and the second `pending`.

Wait out the settle.

- **Expect** one `move_requested` row and one capture, its `Requested:` row showing the
  later start; `coach_notified_at` set on the second request only.

### C. A request that ends before the settle period sends no coach email

Reset. For each of withdraw, accept and decline, run `EXECUTE seed_session \gset`, set `S`
and `ASKED`, ask, note the request id as `R`, and within 30 seconds:

```sh
answer coachee $S $R withdraw
answer coach $S $R accept
answer coach $S $R decline
```

(one per fresh session). Wait out the settle.

- **Expect** no `move_requested` row and every `coach_notified_at` null.
- **Expect** the decline's `move_declined` row to the coachee (case F covers its copy), and
  the accept's moved session to bring the usual `session_rescheduled` emails once its
  reschedule settles. Neither is a coach email about the request.

### D. Requests owed nothing

Reset. For each change below, run `EXECUTE seed_session \gset`, set `S` and `ASKED`, ask,
note the request id as `R` in psql (`\set r '<id>'`), make the change within 30 seconds, then
wait out the settle.

- **Session started:**
  `UPDATE coaching_sessions SET date = date_trunc('minute', now() AT TIME ZONE 'UTC') - interval '1 minute' WHERE id = '<session>';`
- **Requested time passed:**
  `UPDATE coaching_session_move_requests SET requested_start = (now() AT TIME ZONE 'UTC') - interval '1 hour' WHERE id = :'r';`
- **Coach left:** note, then delete the coach's role:
  `SELECT * FROM user_roles WHERE user_id = :'coach' AND organization_id = :'org';`
  `DELETE FROM user_roles WHERE user_id = :'coach' AND organization_id = :'org';`
- **Coachee left:** the same with `:'coachee'`.

- **Expect** after each: no `move_requested` row, the request still `pending`, and its
  `coach_notified_at` null.
- After each role case, re-insert the noted role row before the next case. The request is
  then owed again; **expect** its email on the next tick, as the rule is re-derived every
  tick.

**Untold schedule change.** Run `EXECUTE seed_session \gset`, ask, and within 30 seconds hold
a pending reschedule on the session under a claim the sweep can't take:

```sql
INSERT INTO coaching_session_pending_reschedules
  (coaching_session_id, announced_date, announced_duration_minutes, unannounced_since,
   changed_at, revision, attempts, claim_id, claimed_at, created_at, updated_at)
SELECT id, date, duration_minutes, now() AT TIME ZONE 'UTC', now() AT TIME ZONE 'UTC', 1, 0,
       gen_random_uuid(), (now() AT TIME ZONE 'UTC') + interval '1 day', now(), now()
FROM coaching_sessions WHERE id = :'session';
```

Wait out the settle.

- **Expect** no `move_requested` row and `coach_notified_at` null.
- Tell the change by deleting the row
  (`DELETE FROM coaching_session_pending_reschedules WHERE coaching_session_id = :'session';`)
  and wait one tick.
- **Expect** one `move_requested` row and one capture now.

### E. With FRONTEND_BASE_URL empty nothing is sent or stamped

Reset. Restart the backend with it set empty. Leaving it out is not enough: the backend loads
`.env`, which sets it.

```sh
kill $BACKEND_PID; wait $BACKEND_PID 2>/dev/null
RESEND_BASE_URL=http://localhost:4555 RESEND_API_KEY=re_mock_capture_key \
FRONTEND_BASE_URL= SESSION_RESCHEDULE_SETTLE_SECONDS=30 \
  ./target/debug/refactor_platform_rs -l INFO --port 4001 --database-url "$DB" \
  >> /tmp/move_request_backend.log 2>&1 &
BACKEND_PID=$!
```

Run `EXECUTE seed_session \gset`, ask, and wait out the settle.

- **Expect** no `move_requested` row and `coach_notified_at` null.
- Run `restart_backend` (which sets it again) and wait one tick.
- **Expect** the email now: the request was left owed.

### F. Declining emails the requester, not the coach

Reset. Run `EXECUTE seed_session \gset`, ask, note the request id as `R`, wait out the settle
(the coach is emailed, as in case A), clear the capture file, then decline with a note:

```sh
answer coach $S $R decline '{"note": "That week is full.\nNext month works."}'
```

- **Expect** the request `declined` with `answer_note` set, and one new `move_declined` row,
  `recipient_user_id` the coachee, `subject_key` `coaching_relationship/<rel>`, no
  `deadline`, `sent`; no new `move_requested` row.
- **Expect** `email_capture` to show, addressed to `calebbourg2@gmail.com`:
  - subject `Jim Hodapp kept your coaching session on <Ddd, Mon D>`, the day in London;
  - heading `Your requested coaching session reschedule was declined`;
  - hidden preview line `Your coaching session stays on <Weekday, Month D> at <time>. Jim left
    you a note.`;
  - `When:` the session's start and `You requested:` the asked start, both as London reads
    them;
  - `Note from Jim:` with the line break kept;
  - an `Open session` button linking to `http://localhost:3000/coaching-sessions/<session>`.

Decline it again:

- **Expect** a 409 with `details.reason` `move_request_not_pending`, and no new outbox row.

Repeat with a fresh session, declining with `'{"note": "   "}'`, and again with no body.

- **Expect** each `move_declined` email to have no `Note from` row and a preview line ending
  at `<time>.`; `answer_note` null.

**Organization archived.** Run `EXECUTE seed_session \gset`, set `S`, `ask $S $ASKED`, note
`R`, and archive the organization:

```sql
UPDATE organizations SET archived_at = now(), archived_by = :'coach' WHERE id = :'org';
```

and `answer coach $S $R decline`.

- **Expect** a 200, the request `declined`, and no new `move_declined` row.
- Clear it: `UPDATE organizations SET archived_at = NULL, archived_by = NULL WHERE id = :'org';`

### G. Migration: requests made before it are never emailed

Reset. Run `EXECUTE seed_session \gset` and ask. Stop the backend (`kill $BACKEND_PID`) before
the request settles. Roll back one migration:

```sh
DATABASE_URL=$DB cargo run -p migration -- down -n 1 -s refactor_platform
```

- **Expect** no `coach_notified_at` column and no
  `coaching_session_move_requests_coach_unnotified_idx` index (`\d coaching_session_move_requests`),
  the request row intact and `pending`.

Reapply it:

```sh
DATABASE_URL=$DB cargo run -p migration -- up -s refactor_platform
```

- **Expect** the column and the partial index back, and the request's `coach_notified_at` set
  to the time of the `up`.
- Run `restart_backend` and wait out the settle. **Expect** no `move_requested` row: the
  request existed before the email did.

## Not covered here

- The lock order and the recheck under it when a request ends between the read and the write:
  `a_request_that_ended_before_its_write_is_not_emailed` and
  `notify_coach_locks_the_session_then_the_request_and_writes_the_email_last` in `domain`.
- The 20-a-tick cap and the oldest-first order: `due_requests_come_oldest_first_up_to_the_limit`.
- A request to move earlier, whose deadline is the requested start:
  `a_request_to_move_earlier_is_never_sent_once_the_requested_start_passes`.
- A request whose email can never be built, recorded handled so it holds back no newer one,
  and a database failure, which leaves the request owed:
  `a_request_whose_email_can_never_be_built_is_recorded_handled_and_holds_back_no_newer_one`
  and `a_database_failure_leaves_the_request_owed`.
- A delivery failing past the session's start: the outbox's deadline, covered by
  [`email_outbox_manual_testing.md`](email_outbox_manual_testing.md).

## Cleanup

1. Stop the backend (`kill $BACKEND_PID`) and the mock Resend.
2. Remove the throwaway database: `docker stop move_request_pg` (started with `--rm`, so this
   deletes it).
3. `rm -f /tmp/resend_fail /tmp/resend_capture.jsonl /tmp/move_request_backend.log /tmp/coach.jar /tmp/coachee.jar`.
