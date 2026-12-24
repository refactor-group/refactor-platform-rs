# Manual Test Plan: Session Request Emails

Covers the two emails about a coachee's request for a new coaching session: the
session-requested email to the coach, written by the `coaching-session-pending-reschedule`
sweep once a request has stayed pending for the settle period, and the
session-request-declined email to the requester, written when the coach declines. Also covers
`coach_notified_at` on `coaching_session_requests`, which keeps the coach email to one per
request, the rules that leave a request owed nothing, and the migration that adds the column.

The plan makes requests through the API, adjusts rows in SQL where a case needs a state the
API can't reach quickly, waits for the sweep, and reads results back from psql, the mock
Resend's capture file and the backend log. The request UI is the frontend's to test.

Design: `docs/architecture/email_notifications.md` (Session Requests),
`docs/architecture/email_composition.md`, `docs/architecture/email_outbox.md`,
`docs/architecture/background_jobs.md`. The move request emails share the sweep step and both
templates: [`move_request_email_manual_testing.md`](move_request_email_manual_testing.md).

## What is implemented (expected behavior)

The sweep runs at startup and then every 15 seconds. Its last step reads the session requests
whose coach is owed an email, oldest first, at most 20 a tick (move requests are read
separately, with their own 20). A request is owed one while:

- it is `pending` and `coach_notified_at` is null;
- it was made at least `SESSION_RESCHEDULE_SETTLE_SECONDS` ago;
- its `requested_start` is still ahead;
- the coach and the coachee are both still in the relationship's organization, and it is not
  archived.

For each, one transaction takes the relationship's pair lock and then locks the request,
rechecks the same rule, sets `coach_notified_at` and writes one `email_outbox` row of kind
`session_requested` to the coach, `subject_key` `coaching_relationship/<relationship id>`,
with `deadline` at the requested start. A database failure leaves the request owed for the
next tick; any other failure records it handled unemailed and logs it at ERROR. Without
`FRONTEND_BASE_URL` the step does nothing.

Declining writes one `session_request_declined` row to the requester, in the same
conversation and with no deadline, in the decline's transaction, while that transaction finds
the requester still in the organization and the organization not archived. A decline the API
refuses writes nothing. Withdrawing, accepting and a
lapse write no request email.

## Needs

- **A throwaway Postgres.** The migration case rolls a migration back, and the cases change
  roles, the organization and requests. Run it against a database of its own on its own port,
  never the shared local database on 5432. Setup starts one in Docker on 5434.
- **Email:** the dev `.env` sends real email through Resend. Every step points the backend at
  a mock Resend with `RESEND_BASE_URL`. Do not run it without the mock.
- Docker, psql, `jq`, and a built backend (`cargo build`).
- Env vars when starting the backend: `RESEND_BASE_URL`, `RESEND_API_KEY` (any non-empty
  value), `FRONTEND_BASE_URL`, `SESSION_RESCHEDULE_SETTLE_SECONDS` (30 here, to keep waits
  short), and `--database-url` for the throwaway database.
- Case C's accept and lapse create a session, which makes its notes document: the backend
  needs the document provider it uses for any session create (`docs/setup.md`).

## Setup

1. Start the throwaway database, migrate and seed it:

   ```sh
   docker run -d --rm --name session_request_pg -e POSTGRES_USER=refactor \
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
       >> /tmp/session_request_backend.log 2>&1 &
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
   # ask <start> [note]: the coachee asks in REL; prints the request.
   ask() { jq -n --arg r "$REL" --arg s "$1" --arg n "${2:-}" \
       '{coaching_relationship_id: $r, requested_start: $s, note: (if $n == "" then null else $n end)}' |
     curl -s -b /tmp/coachee.jar -H "$VER" -H 'content-type: application/json' \
       -X POST "$BASE/coaching_session_requests" -d @-; echo; }
   # answer <jar> <request> <accept|decline|withdraw> [json body]
   answer() { curl -s -b "/tmp/$1.jar" -H "$VER" -H 'content-type: application/json' \
     -X POST "$BASE/coaching_session_requests/$2/$3" ${4:+-d "$4"}; echo; }
   ```

## Fixture

Run in psql. It puts the coach in `America/Chicago` and the coachee in `Europe/London`, so
each email's times show the recipient's own zone, and prints two starts a week out, on the
minute, well outside the coach's default 24-hour notice.

```sql
SET search_path TO refactor_platform;
SELECT r.id AS rel, r.coach_id AS coach, r.coachee_id AS coachee, r.organization_id AS org
FROM coaching_relationships r JOIN users u ON u.id = r.coachee_id
WHERE u.email = 'calebbourg2@gmail.com' \gset
UPDATE users SET timezone = 'America/Chicago' WHERE id = :'coach';
UPDATE users SET timezone = 'Europe/London' WHERE id = :'coachee';
SELECT :'rel' AS rel,
       to_char(date_trunc('minute', now() AT TIME ZONE 'UTC') + interval '7 days', 'YYYY-MM-DD"T"HH24:MI:SS') AS asked,
       to_char(date_trunc('minute', now() AT TIME ZONE 'UTC') + interval '7 days 1 hour', 'YYYY-MM-DD"T"HH24:MI:SS') AS asked_later;
```

In the shell, set `REL=<rel>`, `ASKED=<asked>` and `LATER=<asked_later>` from what it
printed. After each `ask`, note the response's `data.id` as `R` in the shell and in psql
(`\set r '<id>'`).

Read the state back with:

```sql
SELECT id, status, requested_start, duration_minutes, created_at, coach_notified_at
FROM coaching_session_requests ORDER BY created_at;

SELECT kind, subject_key, recipient_user_id, state, deadline
FROM email_outbox WHERE kind LIKE 'session_request%' ORDER BY created_at;
```

Reset between cases:

```sql
DELETE FROM coaching_session_requests;
DELETE FROM email_outbox;
```

and `: > /tmp/resend_capture.jsonl`. "Wait out the settle" below means wait 60 seconds:
the 30-second settle period plus two sweep ticks.

---

## Cases

### A. The coach is emailed once after the settle period, not inside it

Ask with a note that holds markup and a line break:

```sh
ask $ASKED $'I have a <b>conflict</b> that morning.\nCould we try the afternoon?'
```

- **Expect** a 201 in the envelope's `status_code`, the request `pending`, its
  `duration_minutes` the coach's default length, and no `coach_notified_at` field in the
  response.
- Within 15 seconds, **expect** no `session_requested` row and `coach_notified_at` null: the
  request has not settled.

Wait out the settle.

- **Expect** one `session_requested` row, `subject_key` `coaching_relationship/<rel>`,
  `recipient_user_id` the coach, `sent`, its `deadline` equal to the request's
  `requested_start`.
- **Expect** the request's `coach_notified_at` set, a few seconds after `created_at` plus 30
  seconds.
- **Expect** `email_capture` to show, addressed to `james.hodapp@gmail.com`:
  - subject `Caleb Bourg asked for a new coaching session on <Ddd, Mon D>`, the requested
    day in Chicago;
  - heading `Caleb Bourg requested a new coaching session`;
  - in the HTML's hidden preview line, `Caleb asked for <Weekday, Month D> at <time>
    (<length>). Nothing is scheduled until you accept.`, adding `, YYYY` only when the year
    is not the current one, `<length>` as the Length row reads it (`1 hour`, not `60
    minutes`);
  - `Caleb Bourg asked for a new coaching session with you.`;
  - `Requested:` the asked start as Chicago reads it, and `Length:`, both in bold;
  - `Note from Caleb:` with the note in regular weight, escaped in the HTML
    (`&lt;b&gt;conflict&lt;/b&gt;`, no `<b>` tag), its line break as `<br>`, and verbatim in
    the text;
  - a `Review request` button (`Review request:` in the text) linking to
    `http://localhost:3000/dashboard?session_request=<R>`, and no attachment;
  - the closing line `You can accept or decline from your dashboard. Nothing is scheduled
    with Caleb until you accept their request.`

Wait out the settle again.

- **Expect** still one `session_requested` row and one capture: the coach is emailed once.

### B. A quick replacement sends one email, about the newer request

Reset. Ask, then within 30 seconds ask again for a later start:

```sh
ask $ASKED
ask $LATER
```

- **Expect** the first request `withdrawn` and the second `pending`.

Wait out the settle.

- **Expect** one `session_requested` row and one capture, its `Requested:` row showing the
  later start; `coach_notified_at` set on the second request only.

### C. Withdrawing, accepting and a lapse send no request email

Reset. For each of the three below, `ask $ASKED`, note `R`, and within 30 seconds:

- **Withdraw:** `answer coachee $R withdraw`
- **Accept:** `answer coach $R accept`
- **Lapse:** as the coach, schedule a session an hour after the requested start that names
  the request:

  ```sh
  jq -n --arg r "$REL" --arg d "$LATER" --arg q "$R" \
      '{coaching_relationship_id: $r, date: $d, coaching_session_request_id: $q}' |
    curl -s -b /tmp/coach.jar -H "$VER" -H 'content-type: application/json' \
      -X POST "$BASE/coaching_sessions" -d @-; echo
  ```

Wait out the settle.

- **Expect** the requests `withdrawn`, `accepted` and `lapsed`, every `coach_notified_at`
  null, and no `session_requested` or `session_request_declined` row.
- **Expect** the accept's and the lapse's new sessions to bring the usual
  `session_scheduled` emails to both participants. Neither is a request email.
- Delete the two sessions afterwards (`DELETE /coaching_sessions/{id}` as the coach).

### D. Declining emails the requester, not the coach

Reset. Ask, note `R`, wait out the settle (the coach is emailed, as in case A), clear the
capture file, then decline with a note:

```sh
answer coach $R decline '{"note": "That week is full.\nNext month works."}'
```

- **Expect** the request `declined` with `answer_note` set, and one new
  `session_request_declined` row, `recipient_user_id` the coachee, `subject_key`
  `coaching_relationship/<rel>`, no `deadline`, `sent`; no new `session_requested` row.
- **Expect** `email_capture` to show, addressed to `calebbourg2@gmail.com`:
  - subject `Jim Hodapp can't make your requested coaching session on <Ddd, Mon D>`, the
    requested day in London;
  - heading `Your requested coaching session was declined`;
  - hidden preview line `Jim can't make <Weekday, Month D> at <time>.`;
  - `Jim Hodapp can't make the time you requested.`;
  - `You requested:` the asked start as London reads it, and no `When:` or `Length:` row;
  - `Note from Jim:` with the line break kept;
  - an `Open dashboard` button (`Open dashboard:` in the text) linking to
    `http://localhost:3000/dashboard`.

Decline it again:

- **Expect** a 409 with `details.reason` `session_request_not_pending`, and no new outbox row.

Ask again and decline with `'{"note": "   "}'`, then once more with no body.

- **Expect** each `session_request_declined` email to have no `Note from` row; `answer_note`
  null.

**Requester left.** Ask again, note `R`, then note and delete the coachee's role:

```sql
SELECT * FROM user_roles WHERE user_id = :'coachee' AND organization_id = :'org';
DELETE FROM user_roles WHERE user_id = :'coachee' AND organization_id = :'org';
```

and `answer coach $R decline`.

- **Expect** a 200, the request `declined`, and no new `session_request_declined` row.
- Re-insert the noted role row.

**Organization archived.** Ask again, note `R`, archive the organization:

```sql
UPDATE organizations SET archived_at = now(), archived_by = :'coach' WHERE id = :'org';
```

and `answer coach $R decline`.

- **Expect** a 200, the request `declined`, and no new `session_request_declined` row.
- Clear it: `UPDATE organizations SET archived_at = NULL, archived_by = NULL WHERE id = :'org';`

### E. Requests owed nothing

Reset. For each change below, ask, note `R`, make the change within 30 seconds, then wait out
the settle.

- **Requested time passed:**
  `UPDATE coaching_session_requests SET requested_start = (now() AT TIME ZONE 'UTC') - interval '1 hour' WHERE id = :'r';`
- **Coach left:** note, then delete the coach's role:
  `SELECT * FROM user_roles WHERE user_id = :'coach' AND organization_id = :'org';`
  `DELETE FROM user_roles WHERE user_id = :'coach' AND organization_id = :'org';`
- **Coachee left:** the same with `:'coachee'`.
- **Organization archived:**
  `UPDATE organizations SET archived_at = now(), archived_by = :'coach' WHERE id = :'org';`

- **Expect** after each: no `session_requested` row, the request still `pending`, and its
  `coach_notified_at` null.
- After each role case, re-insert the noted role row; after the archive case, clear it
  (`UPDATE organizations SET archived_at = NULL, archived_by = NULL WHERE id = :'org';`). The
  request is then owed again; **expect** its email on the next tick, as the rule is
  re-derived every tick. Withdraw it before the next change (`answer coachee $R withdraw`).

### F. With FRONTEND_BASE_URL empty nothing is sent or stamped

Reset. Restart the backend with it set empty. Leaving it out is not enough: the backend loads
`.env`, which sets it.

```sh
kill $BACKEND_PID; wait $BACKEND_PID 2>/dev/null
RESEND_BASE_URL=http://localhost:4555 RESEND_API_KEY=re_mock_capture_key \
FRONTEND_BASE_URL= SESSION_RESCHEDULE_SETTLE_SECONDS=30 \
  ./target/debug/refactor_platform_rs -l INFO --port 4001 --database-url "$DB" \
  >> /tmp/session_request_backend.log 2>&1 &
BACKEND_PID=$!
```

Ask and wait out the settle.

- **Expect** no `session_requested` row and `coach_notified_at` null, and a startup WARN in
  the log that request emails to coaches are disabled.
- Ask nothing more; run `restart_backend` (which sets it again) and wait one tick.
- **Expect** the email now: the request was left owed.

Repeat the restart with it empty, ask again (replacing the request), note `R`, and
`answer coach $R decline`.

- **Expect** a 200, the request `declined`, and no outbox row for it. Run `restart_backend`
  afterwards.

### G. Migration: requests made before it are never emailed

Reset. Ask. Stop the backend (`kill $BACKEND_PID`) before the request settles. Roll back one
migration, which is `m20261225_000000_add_coach_notified_at_to_coaching_session_requests`:

```sh
DATABASE_URL=$DB cargo run -p migration -- down -n 1 -s refactor_platform
```

- **Expect** no `coach_notified_at` column and no
  `coaching_session_requests_coach_unnotified_idx` index (`\d coaching_session_requests`),
  the request row intact and `pending`.

Reapply it:

```sh
DATABASE_URL=$DB cargo run -p migration -- up -s refactor_platform
```

- **Expect** the column and the partial index back, and the request's `coach_notified_at` set
  to the time of the `up`.
- Run `restart_backend` and wait out the settle. **Expect** no `session_requested` row: the
  request existed before the email did.

Roll back and reapply once more, the same two commands.

- **Expect** the column and the index back, the request's `coach_notified_at` set to the
  time of this second `up`, and, after `restart_backend` and the settle, still no
  `session_requested` row.

## Not covered here

- The lock order (the pair, then the request, then the outbox) and the recheck under it when
  a request ends between the read and the write:
  `notify_coach_locks_the_pair_then_the_request_and_writes_the_email_last` and
  `a_request_that_ended_before_its_write_is_not_emailed` in `domain`.
- A replacement made after the coach was emailed, which emails again once it settles:
  `a_request_replaced_after_its_coach_was_emailed_emails_again_once_the_newer_one_settles`.
- The 20-a-tick cap and the oldest-first order: `due_requests_come_oldest_first_up_to_the_limit`.
- A request whose email can never be built, recorded handled so it holds back no newer one,
  and a database failure, which leaves the request owed:
  `a_request_whose_email_can_never_be_built_is_recorded_handled_and_holds_back_no_newer_one`
  and `a_database_failure_leaves_the_request_owed`.
- One tick handling both kinds of request, and a failed read of one kind leaving the other
  to be emailed: `one_tick_emails_the_coach_about_a_move_request_and_a_session_request` and
  `a_failed_read_of_one_kind_still_emails_the_coach_about_the_other`.
- The requested start in a zone whose date differs from UTC's, and one across a DST change:
  `a_session_request_email_shows_the_requested_start_in_the_recipients_zone` and
  `a_session_requested_email_shows_the_start_in_the_coachs_zone_across_a_dst_change`.
- A delivery failing past the requested start: the outbox's deadline, covered by
  [`email_outbox_manual_testing.md`](email_outbox_manual_testing.md).

## Cleanup

1. Stop the backend (`kill $BACKEND_PID`) and the mock Resend.
2. Remove the throwaway database: `docker stop session_request_pg` (started with `--rm`, so
   this deletes it).
3. `rm -f /tmp/resend_fail /tmp/resend_capture.jsonl /tmp/session_request_backend.log /tmp/coach.jar /tmp/coachee.jar`.
