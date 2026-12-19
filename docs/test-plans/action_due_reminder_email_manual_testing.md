# Manual Test Plan: Action Due Reminder Email

Covers the `action-due-reminder` background sweep: the digest email that lists a user's open
actions due tomorrow, sent the day before at the start of their working hours in their own
timezone; the "Still open from before your last session" section below that list; the
record in `action_due_reminders` that keeps it once per local due day and re-arms it when the
due date moves to another day; the outbox deadline that stops it arriving on the due day; who
receives it (assignees still in the organization with
`action_due_reminder_email_enabled` on); the notification settings API field; and the
migration.

The plan seeds actions in SQL so each case is deterministic, forces a sweep tick by
restarting the backend, and reads results back from psql, the mock Resend's capture file and
the backend log. The settings switch itself is the frontend's plan, [action_due_reminder_setting_manual_testing.md](https://github.com/refactor-group/refactor-platform-fe/blob/main/docs/test-plans/action_due_reminder_setting_manual_testing.md) (fe#630), not re-run here.

Design: `docs/architecture/email_notifications.md`, `docs/architecture/background_jobs.md`,
`docs/architecture/email_outbox.md`.

## What is implemented (expected behavior)

The sweep runs at startup and then every 15 minutes. Each tick:

1. Finds each (open action, assignee) pair whose `due_by` falls on local day D in the
   assignee's timezone, where now is at or after D-1 at the assignee's `working_hours_start`
   and before the start of D. Open means `not_started` or `in_progress`. It skips actions
   created after that send time, assignees with the setting off, assignees no longer in the
   action's organization, and pairs whose `action_due_reminders` row already holds the
   action's local due day in `sent_for_day`. Candidates due in the next 50 hours are read in
   pages until the window is exhausted, leaving out in SQL each pair whose row's `due_by`
   equals the action's current one.
2. Groups them by (assignee, organization) and writes them earliest-opened window first,
   each with all of its actions, starting no new email after 5 minutes a tick; the rest wait
   for the next tick. For each group it first loads what the email
   names, including the assignee's own actions in the same relationships that are not started,
   in progress or on hold and were due before the relationship's most recent past session.
3. Then, in one transaction per group, rereads each action (still open, still assigned, same
   local due day, the assignee still in the organization with the setting on), upserts `action_due_reminders` (keyed `(action_id, user_id)`, storing the
   local due day in `sent_for_day` and the due date in `due_by`) for those, and writes one `email_outbox` row of kind
   `actions_due` for the ones it recorded, `subject_key` `user/<assignee id>`, with a
   `deadline` at the start of the due day in the assignee's zone. A failure rolls back both.
   The `email-outbox` sweep delivers it within about a second.

Storing the local due day rather than a "sent at" time is what re-arms a due date moved to
another day; moving only its time within the day sends nothing more. Overdue actions and
actions due today are never reminded, and the earlier section never sends an email by
itself.

## Needs

- **Email:** the dev `.env` sends real email through Resend. Every case points the backend at
  a mock Resend with `RESEND_BASE_URL`. Do not run it without the mock.
- Local Postgres with migrations applied and seed data (`cargo run --bin seed_db`).
- psql against the local database (`DATABASE_URL`); case M needs two psql sessions.
- A cookie jar for the coachee and the coach (case I).
- Env vars when starting the backend: `RESEND_BASE_URL`, `RESEND_API_KEY` (any non-empty
  value), `FRONTEND_BASE_URL`. Without `FRONTEND_BASE_URL` the backend logs
  `[action-due-reminder] FRONTEND_BASE_URL is not set` at startup and never schedules the
  sweep.
- Run it between 00:30 and 23:00 in `America/Chicago`, so the working-hours start the
  fixture sets and "tomorrow" stay on the days it expects.
- Changes the coachee's timezone and working hours, removes and restores one role, adds one
  past session, and rolls one migration back. Cleanup restores them.

## Setup

1. Save and start the mock Resend from
   [`email_outbox_manual_testing.md`](email_outbox_manual_testing.md) (its Setup steps 1 and
   2). Keep `/tmp/resend_fail` absent except in case K.
2. Build the backend (`cargo build`). Keep this helper, which (re)starts it; every restart
   runs one sweep tick at startup:

   ```sh
   restart_backend() {
     [ -n "$BACKEND_PID" ] && kill "$BACKEND_PID" && wait "$BACKEND_PID" 2>/dev/null
     RESEND_BASE_URL=http://localhost:4555 \
     RESEND_API_KEY=re_mock_capture_key \
     FRONTEND_BASE_URL=http://localhost:3000 \
       ./target/debug/refactor_platform_rs -l INFO --port 4001 \
       >> /tmp/action_due_backend.log 2>&1 &
     BACKEND_PID=$!
     sleep 5
   }
   ```

3. Keep the API helpers for case I:

   ```sh
   BASE=http://localhost:4001
   VER='x-version: 1.0.0'
   login() { curl -s -c "/tmp/$1.jar" -X POST "$BASE/login" \
     -H 'content-type: application/x-www-form-urlencoded' \
     --data-urlencode "email=$2" --data-urlencode "password=$3" -o /dev/null -w '%{http_code}\n'; }
   login coachee calebbourg2@gmail.com password
   login coach james.hodapp@gmail.com password
   ```

4. Pick a session of the seeded relationship and note the people:

   ```sql
   SELECT s.id AS session, r.coach_id, r.coachee_id, r.organization_id, s.date
   FROM refactor_platform.coaching_sessions s
   JOIN refactor_platform.coaching_relationships r ON r.id = s.coaching_relationship_id
   ORDER BY s.date DESC LIMIT 5;
   ```

   Keep the coachee's current `timezone` and `working_hours_start` to restore in Cleanup.

## Fixture

Run in psql with the ids from Setup step 4. It puts the coachee in `America/Chicago` with
working hours that started at the last half hour (a check constraint allows only `:00` and
`:30`), so the send time for actions due tomorrow has just passed, and seeds actions created two days ago. Every action body ends in
`[manual_test]` so Cleanup can find it.

```sql
\set session '<session>'
\set coach '<coach>'
\set coachee '<coachee>'
\set org '<organization>'
SET search_path TO refactor_platform;

UPDATE users
SET timezone = 'America/Chicago',
    working_hours_start = (to_timestamp(floor(extract(epoch FROM now()) / 1800) * 1800)
                           AT TIME ZONE 'America/Chicago')::time
WHERE id = :'coachee';

-- Noon tomorrow, the day after, and today, in Chicago.
SELECT ((now() AT TIME ZONE 'America/Chicago')::date + 1 + time '12:00') AT TIME ZONE 'America/Chicago' AS tomorrow,
       ((now() AT TIME ZONE 'America/Chicago')::date + 2 + time '12:00') AT TIME ZONE 'America/Chicago' AS day_after,
       ((now() AT TIME ZONE 'America/Chicago')::date + time '23:00') AT TIME ZONE 'America/Chicago' AS today
\gset

-- Seeds one action; prints its id.
PREPARE seed_action(text, timestamptz, status, timestamptz) AS
INSERT INTO actions (id, coaching_session_id, user_id, body, due_by, status, status_changed_at, created_at, updated_at)
VALUES (gen_random_uuid(), :'session', :'coach', $1 || ' [manual_test]', $2, $3, now(), $4, now())
RETURNING id;
```

Seed and assign per case with:

```sql
EXECUTE seed_action('Draft the hiring plan', :'tomorrow', 'not_started', now() - interval '2 days') \gset a1_
INSERT INTO actions_users (id, action_id, user_id, created_at, updated_at)
VALUES (gen_random_uuid(), :'a1_id', :'coachee', now(), now());
```

Read the state back with:

```sql
SELECT action_id, user_id, sent_for_day, due_by, updated_at FROM action_due_reminders ORDER BY created_at;

SELECT kind, subject_key, recipient_user_id, state, deadline
FROM email_outbox WHERE kind = 'actions_due' ORDER BY created_at;
```

Reset between cases (keeps the coachee's fixture settings):

```sql
DELETE FROM action_due_reminders;
DELETE FROM email_outbox WHERE kind = 'actions_due';
DELETE FROM actions WHERE body LIKE '%[manual_test]';
```

and `: > /tmp/resend_capture.jsonl`.

---

## Cases

### A. Happy path: one digest listing everything due tomorrow

Seed and assign to the coachee: `Draft the hiring plan` and `Send the interview rubric` due
`:'tomorrow'` (`not_started` and `in_progress`), and `Book the offsite` due `:'day_after'`.
Run `restart_backend`.

- **Expect** log `[action-due-reminder] processed 2 item(s)` (or the job's equivalent count
  line) and no ERROR.
- **Expect** one outbox row of kind `actions_due`, `subject_key` `user/<coachee>`, `sent`.
- **Expect** one capture addressed to the coachee, subject `2 actions due tomorrow from your
  coaching session with <coach full name>`, heading `Actions due`, with `html` and `text` bodies and no
  attachment.
- **Expect** one group for the coach, opening with the relationship's next session after now,
  which this reads:

  ```sql
  SELECT min(s.date) AS next_session FROM coaching_sessions s
  JOIN coaching_sessions f ON f.coaching_relationship_id = s.coaching_relationship_id
  WHERE f.id = :'session' AND s.date > now() AT TIME ZONE 'UTC';
  ```

  With one: `Your next coaching session with <coach full name> is <Weekday, Month D> at
  <time>. Before then, 2 actions are due tomorrow, <Weekday, Month D>.`, the session's day
  and time as Chicago reads them. With none (`next_session` empty): `2 actions are due
  tomorrow, <Weekday, Month D>, from your coaching sessions with <coach full name>.`. Either
  date adds `, YYYY` only when its year is not the current one in Chicago.
- **Expect** both tomorrow actions listed under it, without a `With` line, each linking to
  `http://localhost:3000/coaching-sessions/<session>?tab=actions`; tomorrow's date, as
  Chicago reads it, in the intro; `Book the offsite` absent.
- **Expect** a `View your actions` button (`View your actions:` in `text`) linking to
  `http://localhost:3000/actions`.
- **Expect** the footer's Notification settings link,
  `http://localhost:3000/settings/notifications`.
- **Expect** two `action_due_reminders` rows for the coachee, each `sent_for_day` equal to
  tomorrow's date in Chicago and `due_by` equal to its action's; none for `Book the offsite`.
- **Expect** a `Still open from before your last session` section only if the seed data holds
  such actions for the coachee; case L covers it.

### B. Not resent on later ticks

After A, run `restart_backend` twice.

- **Expect** no new outbox row, no new capture, and the `action_due_reminders` rows'
  `updated_at` unchanged.

This is the guard that matters most: losing it mails every assignee every tick.

### C. Nothing before the send time

Reset. Set the coachee's `working_hours_start` to the next half hour:

```sql
UPDATE users SET working_hours_start = (to_timestamp(floor(extract(epoch FROM now()) / 1800) * 1800 + 1800)
                                        AT TIME ZONE 'America/Chicago')::time
WHERE id = :'coachee';
```

Seed and assign one action due `:'tomorrow'`. Run `restart_backend`.

- **Expect** no outbox row and no `action_due_reminders` row.
- Move `working_hours_start` back to the last half hour (the Fixture's `UPDATE`) and run
  `restart_backend`.
- **Expect** the email now, since due-ness is re-derived every tick.

### D. Moving the due date to another day re-arms the reminder

After A, move `Draft the hiring plan` to 15:00 tomorrow:

```sql
UPDATE actions SET due_by = :'tomorrow'::timestamptz + interval '3 hours' WHERE id = :'a1_id';
```

Run `restart_backend`.

- **Expect** no new email: the due day did not change. Its `action_due_reminders` row keeps
  `sent_for_day` and now holds the new `due_by` (15:00 tomorrow), with a newer `updated_at`.
- Run `restart_backend` again. **Expect** the row's `updated_at` unchanged: the pair is no
  longer read.

Move it to `:'day_after'` and restart.

- **Expect** no email (outside the window), the row unchanged.

Then simulate a reminder already sent for another day, and move it back to tomorrow:

```sql
UPDATE action_due_reminders SET sent_for_day = sent_for_day - 3 WHERE action_id = :'a1_id';
UPDATE actions SET due_by = :'tomorrow' WHERE id = :'a1_id';
```

Run `restart_backend`.

- **Expect** a second `actions_due` email listing only `Draft the hiring plan`, subject
  `1 action due tomorrow from your coaching session with <coach full name>`.
- **Expect** its row's `sent_for_day` back to tomorrow's date and `due_by` equal to
  `:'tomorrow'`, still one row per pair.

### E. Only open actions are listed

Reset. Seed and assign five actions due `:'tomorrow'`, one per status: `not_started`,
`in_progress`, `completed`, `on_hold`, `wont_do`. Run `restart_backend`.

- **Expect** one email, subject `2 actions due tomorrow from your coaching session with <coach full
  name>`, listing only the `not_started` and
  `in_progress` ones; `action_due_reminders` rows for those two only.

### F. Only the assignee is reminded

Reset. Seed three actions due `:'tomorrow'`: one assigned to the coachee, one assigned to the
coach, one assigned to nobody. Give the coach the same timezone and working hours as the
coachee (Fixture `UPDATE` with `:'coach'`). Run `restart_backend`.

- **Expect** two emails, one to each, each listing only that person's action, the coachee's
  subject naming the coach and the coach's naming the coachee.
- **Expect** no email or `action_due_reminders` row for the unassigned action.

### G. An action created after the send time is not reminded

Reset. Seed and assign one action due `:'tomorrow'` with `created_at` `now()`. Run
`restart_backend`.

- **Expect** no email and no `action_due_reminders` row, now or on later ticks today.

### H. Actions due today or overdue are never reminded

Reset. Seed and assign one action due `:'today'` and one due `:'today'::timestamptz -
interval '3 days'`. Run `restart_backend`.

- **Expect** no email and no `action_due_reminders` row.

### I. The setting: API and effect

Read and change it through the API:

```sh
curl -s -b /tmp/coachee.jar -H "$VER" "$BASE/users/<coachee>/notification_settings"
curl -s -b /tmp/coachee.jar -H "$VER" -H 'content-type: application/json' -X PUT \
  "$BASE/users/<coachee>/notification_settings" -d '{"action_due_reminder_email_enabled": false}'
```

- **Expect** the GET to return both `suggested_actions_email_enabled` and
  `action_due_reminder_email_enabled`, the latter `true` for a user who never chose.
- **Expect** the PUT to return `200` with `action_due_reminder_email_enabled: false` and
  `suggested_actions_email_enabled` unchanged.
- **Expect** a PUT with `{"action_due_reminder_email_enabld": false}` (misspelled) to return
  `422`, and the coach's jar reading or writing `/users/<coachee>/notification_settings` to
  return `403`.

Reset, seed and assign one action due `:'tomorrow'`, run `restart_backend`.

- **Expect** no email and no `action_due_reminders` row.
- PUT `true` and run `restart_backend`.
- **Expect** the email now: turning it off left the pair unrecorded.

### J. A removed member is not reminded

Reset. Seed and assign one action due `:'tomorrow'`. Note and remove the coachee's role in the
organization:

```sql
SELECT * FROM user_roles WHERE user_id = :'coachee' AND organization_id = :'org';
DELETE FROM user_roles WHERE user_id = :'coachee' AND organization_id = :'org';
```

Run `restart_backend`.

- **Expect** no email and no `action_due_reminders` row.
- Re-insert the noted role row and run `restart_backend`.
- **Expect** the email now.

### K. Delivery failure is the outbox's to retry, until the due day begins

Reset. Seed and assign one action due `:'tomorrow'`. `touch /tmp/resend_fail`, run
`restart_backend`.

- **Expect** one outbox row of kind `actions_due` left pending with attempts counted, its
  `action_due_reminders` row kept (the outbox owns delivery), and its `deadline` equal to
  tomorrow's midnight in Chicago as naive UTC:

  ```sql
  SELECT deadline = (((now() AT TIME ZONE 'America/Chicago')::date + 1)::timestamp
                     AT TIME ZONE 'America/Chicago') AT TIME ZONE 'UTC' AS at_midnight
  FROM email_outbox WHERE kind = 'actions_due';
  ```

- Pull the deadline into the past, as if delivery had kept failing past midnight:

  ```sql
  UPDATE email_outbox SET deadline = (now() AT TIME ZONE 'UTC') - interval '1 minute',
                          not_before = now() AT TIME ZONE 'UTC'
  WHERE kind = 'actions_due';
  ```

- **Expect** the row `failed` with no body and `last_error` naming the deadline, an ERROR log
  line containing `cannot meet its deadline`, and no capture.
- Reset, seed and assign again, `rm /tmp/resend_fail`, and run `restart_backend`.
- **Expect** the row `sent` and one capture, and no second `actions_due` row on the next
  `restart_backend`.

### L. Actions still open from before the last session

Reset. Add a session to the relationship one hour ago, so it is the most recent past one, and
note the relationship:

```sql
SELECT coaching_relationship_id AS rel FROM coaching_sessions WHERE id = :'session' \gset
INSERT INTO coaching_sessions (id, coaching_relationship_id, date, duration_minutes, ical_sequence,
                               scheduled_by_user_id, created_at, updated_at)
VALUES (gen_random_uuid(), :'rel', (now() - interval '1 hour') AT TIME ZONE 'UTC', 60, 0,
        :'coach', now(), now())
RETURNING id AS past_session \gset
```

List what the seed data already has in the section, to expect beside the cases below:

```sql
SELECT a.body, a.status, a.due_by FROM actions a
JOIN actions_users au ON au.action_id = a.id
JOIN coaching_sessions s ON s.id = a.coaching_session_id
WHERE au.user_id = :'coachee' AND s.coaching_relationship_id = :'rel'
  AND a.status IN ('not_started', 'in_progress', 'on_hold')
  AND a.due_by < now() - interval '1 hour'
  AND a.body NOT LIKE '%[manual_test]'
ORDER BY a.due_by;
```

Seed: `Old not started`, `Old in progress`, `Old on hold`, `Old completed` and `Old won't do`
due `:'today'::timestamptz - interval '5 days'` with the matching statuses, assigned to the
coachee; `Old but the coach's` the same way, `not_started`, assigned to the coach; and
`Due since the session` due `now() - interval '30 minutes'`, `on_hold`, assigned to the
coachee. Run `restart_backend`.

- **Expect** no email: earlier actions alone never send one.

Seed and assign `Draft the hiring plan` due `:'tomorrow'` to the coachee. Run
`restart_backend`.

- **Expect** one email, subject `1 action due tomorrow from your coaching session with <coach full
  name>`, opening `Your next coaching session with <coach full name> is` only if
  a session after now exists, listing `Draft the hiring plan`, and
  below it `Still open from before your last session:` and then the sections `In progress`
  (`Old in progress`), `Not started` (`Old not started`) and `On hold` (`Old on hold`), in that
  order, plus any seed actions from the query above under their status, each section oldest
  due first; each item shows `Due <Mon D>` as Chicago reads it (`Due <Mon D>, YYYY` when from another year) and `With <coach>`, with no
  status of its own, and links to its session's actions tab.
- **Expect** `Old completed`, `Old won't do`, `Old but the coach's` and `Due since the
  session` absent.
- **Expect** one `action_due_reminders` row, for `Draft the hiring plan` only.

Reset, seed seven `in_progress` and two `not_started` actions assigned to the coachee due one
to nine days before `:'today'`, and one due `:'tomorrow'`, and run `restart_backend`.

- **Expect** an `In progress` section listing its five oldest and ending `And 2 more in your
  actions.`, then a `Not started` section listing both with no `more` line, and no `On hold`
  section (each count higher by any seed actions the query above listed).

### M. Opting out or leaving after the sweep reads, before it writes

The sweep reads its candidates, then loads what the email names (the organization's name
among it), then opens the write transaction, which checks the setting and membership again.
Holding the `organizations` table locked stops the sweep between the read and the write: the
page read never touches that table, and the recheck runs after it. While the lock is held,
anything else on the local backend that reads `organizations` stalls too.

Open psql session 2 and repeat the Fixture's `\set` lines in it. Reset. Seed and assign one
action due `:'tomorrow'` to the coachee. In psql session 1:

```sql
BEGIN;
LOCK TABLE refactor_platform.organizations IN ACCESS EXCLUSIVE MODE;
```

Run `restart_backend`. In psql session 2, confirm the sweep is waiting on it:

```sql
SELECT pid, wait_event_type, state, left(query, 80)
FROM pg_stat_activity WHERE wait_event_type = 'Lock';
```

- **Expect** a row whose query reads `organizations`.

Turn the setting off in session 2 (not through the API, which may wait on the lock too):

```sql
INSERT INTO refactor_platform.user_notification_settings
  (user_id, suggested_actions_email_enabled, action_due_reminder_email_enabled, created_at, updated_at)
VALUES (:'coachee', true, false, now(), now())
ON CONFLICT (user_id) DO UPDATE SET action_due_reminder_email_enabled = false, updated_at = now();
```

Then `ROLLBACK;` in session 1.

- **Expect** no `actions_due` outbox row, no capture, and no `action_due_reminders` row for the
  coachee's action.
- Set `action_due_reminder_email_enabled = true` for the coachee and run `restart_backend`.
- **Expect** the email now.

Variant, removal from the organization: Reset, seed and assign again, take the lock in
session 1 and run `restart_backend`; in session 2 note and delete the coachee's role (case J's
statements) instead of turning the setting off; `ROLLBACK;` in session 1.

- **Expect** no email and no `action_due_reminders` row.
- Re-insert the noted role row and run `restart_backend`.
- **Expect** the email now.

The automated test of the same rule is
`an_assignee_who_turns_the_email_off_before_the_write_gets_nothing` in
`domain/src/jobs/action_due_reminder_sqlite_tests.rs`.

### N. Migration down and up

Stop the backend. Roll back one migration and reapply:

```sh
DATABASE_URL=postgres://refactor:password@localhost:5432/refactor sea-orm-cli migrate down -n 1 -s refactor_platform
DATABASE_URL=postgres://refactor:password@localhost:5432/refactor sea-orm-cli migrate up -s refactor_platform
```

- **Expect** after `down`: no `action_due_reminders` table, no
  `action_due_reminder_email_enabled` column, `suggested_actions_email_enabled` values intact.
- **Expect** after `up`: both back, every existing settings row with
  `action_due_reminder_email_enabled = true`, and the table owned by `refactor`
  (`\dt+ refactor_platform.action_due_reminders`).

## Not covered here

- DST transitions and other timezone edges of the send time: unit tests in the sweep's module
  cross spring-forward, fall-back and a midnight DST gap, and
  `a_due_day_after_a_fall_back_is_reminded_in_one_email` covers a window longer than 48 hours.
- The 100-emails-a-tick cap: `the_email_cap_never_splits_one_assignees_email` runs it with a
  cap of one.
- The settings switch in the UI: [action_due_reminder_setting_manual_testing.md](https://github.com/refactor-group/refactor-platform-fe/blob/main/docs/test-plans/action_due_reminder_setting_manual_testing.md) in the frontend repository (fe#630).

## Cleanup

1. Stop the backend (`kill $BACKEND_PID`) and the mock Resend.
2. Run the Reset statements, then `DEALLOCATE seed_action;`.
3. Restore the coachee's (and, after case F, the coach's) `timezone` and
   `working_hours_start` from Setup step 4.
4. Delete the session added in case L if still there
   (`DELETE FROM coaching_sessions WHERE id = :'past_session';`).
5. `ROLLBACK;` any psql session still holding case M's lock. Restore any role removed in case
   J or M, and delete the coachee's
   `user_notification_settings` row if case I or M created it.
6. `rm -f /tmp/resend_fail /tmp/resend_capture.jsonl /tmp/action_due_backend.log`.
