# Manual Test Plan: Action Due Reminder Email

Covers the `action-due-reminder` background sweep: the digest email that lists a user's open
actions due tomorrow, sent the day before at the start of their working hours in their own
timezone; the claim bookkeeping in `action_due_reminders` that keeps it once per due date and
re-arms it when a due date moves; who receives it (assignees still in the organization with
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
   action's organization, and pairs whose claim row already holds the action's current
   `due_by`.
2. Claims them by upserting into `action_due_reminders`, keyed `(action_id, user_id)`,
   storing `due_by` in `sent_for_due`.
3. Groups the claims by (assignee, organization) and, in one transaction per group,
   re-checks each action (still open, still assigned, `due_by` unchanged), releases the claim
   of any that changed, and writes one `email_outbox` row of kind `actions_due` for the rest,
   `subject_key` `user/<assignee id>`. The `email-outbox` sweep delivers it within about a
   second.

Storing `due_by` rather than a "sent at" time is what re-arms a moved due date. Overdue
actions and actions due today are never reminded.

## Needs

- **Email:** the dev `.env` sends real email through Resend. Every case points the backend at
  a mock Resend with `RESEND_BASE_URL`. Do not run it without the mock.
- Local Postgres with migrations applied and seed data (`cargo run --bin seed_db`).
- psql against the local database (`DATABASE_URL`).
- A cookie jar for the coachee and the coach (case I).
- Env vars when starting the backend: `RESEND_BASE_URL`, `RESEND_API_KEY` (any non-empty
  value), `FRONTEND_BASE_URL`. Without `FRONTEND_BASE_URL` the backend logs
  `[action-due-reminder] FRONTEND_BASE_URL is not set` at startup and never schedules the
  sweep.
- Run it between 00:30 and 23:00 in `America/Chicago`, so the working-hours start the
  fixture sets and "tomorrow" stay on the days it expects.
- Changes the coachee's timezone and working hours, removes and restores one role, and rolls
  one migration back. Cleanup restores them.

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
SELECT action_id, user_id, sent_for_due, claim_id FROM action_due_reminders ORDER BY created_at;

SELECT kind, subject_key, recipient_user_id, state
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
- **Expect** one capture addressed to the coachee, subject `2 actions due tomorrow`, with
  `html` and `text` bodies and no attachment.
- **Expect** both tomorrow actions listed, each naming the coach as the other person and
  linking to `http://localhost:3000/coaching-sessions/<session>?tab=actions`; tomorrow's
  date, as Chicago reads it, in the body; `Book the offsite` absent.
- **Expect** a `View your actions` button (`View your actions:` in `text`) linking to
  `http://localhost:3000/actions`.
- **Expect** the footer's Notification settings link,
  `http://localhost:3000/settings/notifications`.
- **Expect** two `action_due_reminders` rows for the coachee, each `sent_for_due` equal to its
  action's `due_by`; none for `Book the offsite`.

### B. Not resent on later ticks

After A, run `restart_backend` twice.

- **Expect** no new outbox row, no new capture, and the claim rows' `claim_id`s unchanged.

This is the guard that matters most: losing it mails every assignee every tick.

### C. Nothing before the send time

Reset. Set the coachee's `working_hours_start` to the next half hour:

```sql
UPDATE users SET working_hours_start = (to_timestamp(floor(extract(epoch FROM now()) / 1800) * 1800 + 1800)
                                        AT TIME ZONE 'America/Chicago')::time
WHERE id = :'coachee';
```

Seed and assign one action due `:'tomorrow'`. Run `restart_backend`.

- **Expect** no outbox row and no claim row.
- Move `working_hours_start` back to the last half hour (the Fixture's `UPDATE`) and run
  `restart_backend`.
- **Expect** the email now, since due-ness is re-derived every tick.

### D. Moving the due date re-arms the reminder

After A, move `Draft the hiring plan` to 15:00 tomorrow:

```sql
UPDATE actions SET due_by = :'tomorrow'::timestamptz + interval '3 hours' WHERE id = :'a1_id';
```

Run `restart_backend`.

- **Expect** a second `actions_due` email listing only `Draft the hiring plan`, subject
  `1 action due tomorrow`.
- **Expect** its claim row's `sent_for_due` updated to the new `due_by`, still one row per pair.

Then move it to `:'day_after'` and restart.

- **Expect** no email (outside the window), the claim row unchanged.

### E. Only open actions are listed

Reset. Seed and assign five actions due `:'tomorrow'`, one per status: `not_started`,
`in_progress`, `completed`, `on_hold`, `wont_do`. Run `restart_backend`.

- **Expect** one email, subject `2 actions due tomorrow`, listing only the `not_started` and
  `in_progress` ones; claim rows for those two only.

### F. Only the assignee is reminded

Reset. Seed three actions due `:'tomorrow'`: one assigned to the coachee, one assigned to the
coach, one assigned to nobody. Give the coach the same timezone and working hours as the
coachee (Fixture `UPDATE` with `:'coach'`). Run `restart_backend`.

- **Expect** two emails, one to each, each listing only that person's action.
- **Expect** no email or claim for the unassigned action.

### G. An action created after the send time is not reminded

Reset. Seed and assign one action due `:'tomorrow'` with `created_at` `now()`. Run
`restart_backend`.

- **Expect** no email and no claim row, now or on later ticks today.

### H. Actions due today or overdue are never reminded

Reset. Seed and assign one action due `:'today'` and one due `:'today'::timestamptz -
interval '3 days'`. Run `restart_backend`.

- **Expect** no email and no claim row.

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

- **Expect** no email and no claim row.
- PUT `true` and run `restart_backend`.
- **Expect** the email now: turning it off left the pair unclaimed.

### J. A removed member is not reminded

Reset. Seed and assign one action due `:'tomorrow'`. Note and remove the coachee's role in the
organization:

```sql
SELECT * FROM user_roles WHERE user_id = :'coachee' AND organization_id = :'org';
DELETE FROM user_roles WHERE user_id = :'coachee' AND organization_id = :'org';
```

Run `restart_backend`.

- **Expect** no email and no claim row.
- Re-insert the noted role row and run `restart_backend`.
- **Expect** the email now.

### K. Delivery failure is the outbox's to retry

Reset. Seed and assign one action due `:'tomorrow'`. `touch /tmp/resend_fail`, run
`restart_backend`.

- **Expect** one outbox row of kind `actions_due` left pending with attempts counted, and the
  claim row kept (the outbox owns delivery).
- `rm /tmp/resend_fail`.
- **Expect** the row `sent` and one capture within the outbox's retry delay, and no second
  `actions_due` row on the next `restart_backend`.

### L. Migration down and up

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
  cross spring-forward, fall-back and a midnight DST gap.
- The settings switch in the UI: [action_due_reminder_setting_manual_testing.md](https://github.com/refactor-group/refactor-platform-fe/blob/main/docs/test-plans/action_due_reminder_setting_manual_testing.md) in the frontend repository (fe#630).

## Cleanup

1. Stop the backend (`kill $BACKEND_PID`) and the mock Resend.
2. Run the Reset statements, then `DEALLOCATE seed_action;`.
3. Restore the coachee's (and, after case F, the coach's) `timezone` and
   `working_hours_start` from Setup step 4.
4. Restore any role removed in case J, and delete the coachee's
   `user_notification_settings` row if case I created it.
5. `rm -f /tmp/resend_fail /tmp/resend_capture.jsonl /tmp/action_due_backend.log`.
