# Manual Test Plan: Suggested Actions Email

Covers the email that lists the actions suggested from a session (rs#514): the
`transcript_analysis_effects` row a completed scan leaves, the `transcript-analysis-effects`
job that runs it, the once-ever claim in `coaching_session_suggested_actions_emails`, who
receives a copy (members with `suggested_actions_email_enabled` on), retries and failure, a
cancel before the email goes out, the settings API and the migration's backfill.

The plan drives the job directly: an SQL fixture writes what a scan's commit leaves (a
completed analysis, its suggestions and a pending effect), the job writes the emails to the
outbox, and the outbox delivers them to a mock Resend. Results are read back with psql, the
mock's capture file and the backend log. The landing page and the settings switch are the
frontend's plan (fe#593), not re-run here.

Design: `docs/architecture/transcript_suggestions.md` (Effects),
`docs/architecture/email_notifications.md`, `docs/architecture/email_outbox.md`.

## What is implemented (expected behavior)

- A pending effect is run at startup, on a wake after a scan commits, and on a 60 second tick.
- The run claims the session once ever, then writes one `email_outbox` row of kind
  `suggested_actions` per participant who is still a member of the organization and has
  `suggested_actions_email_enabled` on (the default when they have no settings row), each with
  `subject_key` `user/{their id}`. The effect row is deleted in the same transaction.
- A session claimed before gets no email; the effect row is still deleted.
- The claim is kept even when nobody receives a copy.
- Each copy lists the analysis's suggestions still waiting for review (pending, with no
  created action), oldest first, and its subject counts only those. When none are left, no
  email is written and the claim is kept. Each item shows its text, `For:` (You, the
  other participant's full name, Both of you, or No one yet), `Due:` (the date in the
  recipient's own zone, or the spoken deadline in quotes, or No due date) and, for a flagged
  duplicate, `Possible duplicate of other action:` with the existing action's text. Its one button opens
  `/coaching-sessions/{session_id}?tab=actions&review=suggestions`.
- A failed run rolls back (no claim, no outbox rows), keeps the row with `attempts` counted,
  `last_error` the error kind only and `not_before` pushed out by the backoff. The fifth
  failure marks the row `failed` with `finished_at` set and logs
  `[transcript-analysis-effects] suggested_actions <id> failed` at ERROR.
- A row naming an effect this build does not know is released with its attempt given back,
  to run again after as long as it has been owed (at least 30 seconds, at most 30 minutes).
  Once it is over 24 hours old it is marked `failed` with `last_error` `unknown effect` and
  one ERROR line `[transcript-analysis-effects] <effect> <id> failed: unknown effect`.
- Deleting the session cascades to its pending effects, so nothing is sent.
- `GET /users/{user_id}/notification_settings` answers the defaults when there is no row;
  `PUT` writes only the fields it is given and answers the full settings; an unknown field
  is a 422; another user's settings are a 403.
- The migration `m20261204_000001_create_transcript_analysis_effects` writes a claim row for
  every session that already has suggestions.

## Needs

- **Email:** the dev `.env` sends real email through Resend. Every case points the backend
  at a mock Resend with `RESEND_BASE_URL`. Do not run it without the mock.
- Local Postgres with migrations applied and seed data (`cargo run --bin seed_db`), so the
  seeded coaching relationship and its sessions exist.
- psql against the local database (`DATABASE_URL`).
- A cookie jar for the coach and the coachee (cases I and J).
- Env vars when starting the backend: `RESEND_BASE_URL`, `RESEND_API_KEY` (any non-empty
  value), `FRONTEND_BASE_URL`. Without `FRONTEND_BASE_URL` the backend logs
  `[suggested-actions] FRONTEND_BASE_URL is not set` at startup and never runs the effect.
- No model calls, except the optional case B, which needs `ASSEMBLY_AI_API_KEY`, a working
  Recall setup and a real recording, and is **paid**.

## Setup

1. Save the mock Resend as `/tmp/mock_resend.py`. It records every request and answers 200:

   ```python
   import json, http.server
   class H(http.server.BaseHTTPRequestHandler):
       def do_POST(self):
           body = self.rfile.read(int(self.headers.get('content-length', 0)))
           with open('/tmp/resend_capture.jsonl', 'a') as f:
               f.write(json.dumps({'path': self.path, 'key': self.headers.get('Idempotency-Key'),
                                   'body': json.loads(body or b'{}')}) + '\n')
           self.send_response(200); self.end_headers()
           self.wfile.write(b'{"id":"mock"}')
       def log_message(self, *a): pass
   http.server.HTTPServer(('127.0.0.1', 4555), H).serve_forever()
   ```

2. Start it: `python3 /tmp/mock_resend.py &`
3. Build the backend (`cargo build`), but do not start it yet; case A starts it.

   ```
   RESEND_BASE_URL=http://localhost:4555 \
   RESEND_API_KEY=<any value> \
   FRONTEND_BASE_URL=http://localhost:3000 \
     ./target/debug/refactor_platform_rs -l INFO --port 4001 2>&1 | tee /tmp/suggested_actions_backend.log
   ```

4. Keep the API helpers for cases I and J:

   ```sh
   BASE=http://localhost:4001
   VER='x-version: 1.0.0'
   login() { curl -s -c "/tmp/$1.jar" -X POST "$BASE/login" \
     -H 'content-type: application/x-www-form-urlencoded' \
     --data-urlencode "email=$2" --data-urlencode "password=$3" -o /dev/null -w '%{http_code}\n'; }
   login coach james.hodapp@gmail.com password
   login coachee calebbourg2@gmail.com password
   ```

5. Pick a session of the seeded relationship with no transcription yet and note the people:

   ```sql
   SELECT s.id AS session, r.coach_id, r.coachee_id, r.organization_id, s.date
   FROM refactor_platform.coaching_sessions s
   JOIN refactor_platform.coaching_relationships r ON r.id = s.coaching_relationship_id
   WHERE NOT EXISTS (SELECT 1 FROM refactor_platform.transcriptions t WHERE t.coaching_session_id = s.id)
   ORDER BY s.date DESC LIMIT 5;
   ```

   Keep the coach's and coachee's current `timezone` (`SELECT id, timezone FROM
   refactor_platform.users WHERE id IN (...)`) to restore in Cleanup, then put them in
   different zones so the due dates differ:

   ```sql
   UPDATE refactor_platform.users SET timezone = 'America/New_York' WHERE id = '<coach>';
   UPDATE refactor_platform.users SET timezone = 'Europe/London' WHERE id = '<coachee>';
   ```

## Fixture

Run in psql with the ids from Setup step 5. It writes what a scan's commit leaves: a
completed transcription with one segment, a completed action analysis, three suggestions
and a pending effect. Everything carries `manual_test` (the recording's `bot_id`, the
transcription's `external_id`, the duplicate action's text) so Cleanup can find it.

```sql
\set session '<session>'
\set coach '<coach>'
\set coachee '<coachee>'
SET search_path TO refactor_platform;

BEGIN;
-- The existing action the third suggestion may repeat.
INSERT INTO actions (id, coaching_session_id, user_id, body, status, status_changed_at, created_at, updated_at)
VALUES (gen_random_uuid(), :'session', :'coach', 'Pick the first roles to hire [manual_test]',
        'not_started', now(), now(), now())
RETURNING id AS existing_action \gset

INSERT INTO meeting_recordings (id, coaching_session_id, bot_id, status)
VALUES (gen_random_uuid(), :'session', 'manual_test-' || gen_random_uuid(), 'completed')
RETURNING id AS recording \gset

INSERT INTO transcriptions (id, coaching_session_id, meeting_recording_id, external_id, status)
VALUES (gen_random_uuid(), :'session', :'recording', 'manual_test-' || gen_random_uuid(), 'completed')
RETURNING id AS transcription \gset

INSERT INTO transcript_segments (id, transcription_id, speaker_label, text, start_ms, end_ms)
VALUES (gen_random_uuid(), :'transcription', 'Coach', 'What will you each do before we meet again?', 0, 2000)
RETURNING id AS segment \gset

INSERT INTO transcript_analyses (id, transcription_id, target, status, attempts, model)
VALUES (gen_random_uuid(), :'transcription', 'action', 'completed', 1, 'manual_test')
RETURNING id AS analysis \gset

-- 1: the coachee's, due 23:59 New York time on December 10, 2026 (04:59 UTC on the 11th).
-- 2: the coach's, a spoken deadline only.
-- 3: both, no deadline, may repeat the existing action.
INSERT INTO transcript_suggestions
  (id, coaching_session_id, transcript_analysis_id, target, proposal, segment_id, quote,
   duplicate_of_id, status, created_at, updated_at)
VALUES
  (gen_random_uuid(), :'session', :'analysis', 'action',
   jsonb_build_object('coaching_session_id', :'session', 'goal_id', null,
     'body', 'Draft the hiring plan', 'due_by', '2026-12-11T04:59:00Z', 'status', 'NotStarted',
     'assignee_ids', jsonb_build_array(:'coachee'), 'due_phrase', 'by Thursday'),
   :'segment', 'a quote', null, 'pending', now(), now()),
  (gen_random_uuid(), :'session', :'analysis', 'action',
   jsonb_build_object('coaching_session_id', :'session', 'goal_id', null,
     'body', 'Send the interview rubric', 'due_by', null, 'status', 'NotStarted',
     'assignee_ids', jsonb_build_array(:'coach'), 'due_phrase', 'before the next hiring sync'),
   :'segment', 'a quote', null, 'pending', now() + interval '1 second', now()),
  (gen_random_uuid(), :'session', :'analysis', 'action',
   jsonb_build_object('coaching_session_id', :'session', 'goal_id', null,
     'body', 'Agree on the first two roles', 'due_by', null, 'status', 'NotStarted',
     'assignee_ids', jsonb_build_array(:'coach', :'coachee'), 'due_phrase', null),
   :'segment', 'a quote', :'existing_action', 'pending', now() + interval '2 seconds', now());

INSERT INTO transcript_analysis_effects (id, transcript_analysis_id, effect, state, attempts, not_before)
VALUES (gen_random_uuid(), :'analysis', 'suggested_actions', 'pending', 0, now() AT TIME ZONE 'UTC')
RETURNING id AS effect \gset
COMMIT;
```

The `\gset` variables (`:'analysis'`, `:'effect'` and the rest) last only for this psql
session; the cases below that use them assume you stay in it.

Read the state back with:

```sql
SELECT id, effect, state, attempts, not_before, last_error, finished_at
FROM refactor_platform.transcript_analysis_effects ORDER BY created_at;

SELECT kind, subject_key, recipient_user_id, state, request->>'subject' AS subject
FROM refactor_platform.email_outbox WHERE kind = 'suggested_actions' ORDER BY created_at;

SELECT * FROM refactor_platform.coaching_session_suggested_actions_emails
WHERE coaching_session_id = :'session';
```

To rerun the fixture on the same session, first delete what the last run left: its claim row,
its outbox rows and its fixture rows (Cleanup steps 1 to 3). A case that says "a fresh
session" may use another session from Setup step 5 instead.

---

## Cases

### A. Happy path

Load the fixture with the backend stopped, then start it.

- **Expect** within a few seconds of startup: two outbox rows of kind `suggested_actions`,
  `subject_key` `user/<coachee>` and `user/<coach>`, each `sent`; the session's claim row; no
  `transcript_analysis_effects` row left.
- **Expect** two captures in `/tmp/resend_capture.jsonl`, subject
  `3 suggested actions from your session with <other full name>`.
- **Expect** in each capture's `text`, in this order: `Action: Draft the hiring plan`,
  `Action: Send the interview rubric`, `Action: Agree on the first two roles`.
- **Expect** in the coachee's copy (London): `For: You` and `Due: Friday, December 11, 2026`
  under the first; `For: <coach full name>` and `Due: "before the next hiring sync"` under
  the second; `For: Both of you`, `Due: No due date` and
  `Possible duplicate of other action: Pick the first roles to hire [manual_test]` under the third.
- **Expect** in the coach's copy (New York): `For: <coachee full name>` and
  `Due: Thursday, December 10, 2026` under the first; `For: You` under the second; the same
  third item.
- **Expect** both to link `http://localhost:3000/coaching-sessions/<session>?tab=actions&review=suggestions`
  and to end with `You can turn these emails off in Settings, Notifications.`

### B. Wake after commit (optional, paid)

With `ASSEMBLY_AI_API_KEY` set, record a real session on a session with no suggestions yet,
and let its transcript and scan finish.

- **Expect** the outbox rows within seconds of the log line `Analysis <id> stored <n>
  suggestion(s)`, not up to a minute later, and no `transcript_analysis_effects` row left.
- A scan that stores no suggestions leaves no effect row and sends nothing.

### C. Once ever

After A, with the backend running and A's claim row left in place, run the fixture's
statements from the `meeting_recordings` insert through the effect insert again on the same
session. That is a second recording and transcription, as a second recording of one session
leaves, with its own analysis and pending effect.

- **Expect** the new effect row gone within a minute (at once if you restart the backend),
  no new outbox rows and no new captures.

### D. Opt-out

On a fresh session: set the coachee's setting off, then load the fixture.

```sh
curl -s -b /tmp/coachee.jar -H "$VER" -H 'content-type: application/json' -X PUT \
  "$BASE/users/<coachee>/notification_settings" -d '{"suggested_actions_email_enabled": false}'
```

- **Expect** one outbox row, `user/<coach>`, and the claim row.

Then on another fresh session, set the coach's off too and load the fixture.

- **Expect** no outbox rows, the claim row present and the effect row gone.

Turn both back on (`true`) afterwards.

### E. Non-member

On a fresh session, remove the coachee's role in the organization (keep the row to put back):

```sql
SELECT * FROM refactor_platform.user_roles
WHERE user_id = '<coachee>' AND organization_id = '<organization>';
DELETE FROM refactor_platform.user_roles
WHERE user_id = '<coachee>' AND organization_id = '<organization>';
```

Load the fixture.

- **Expect** one outbox row, `user/<coach>`.

Re-insert the role row you kept afterwards.

### F. Retry

Block outbox writes, then load the fixture on a fresh session:

```sql
ALTER TABLE refactor_platform.email_outbox
  ADD CONSTRAINT manual_test_block CHECK (false) NOT VALID;
```

- **Expect** the effect row still `pending` with `attempts` 1, `last_error` an error kind
  only (for example `domain error: internal/entity/service_unavailable`, never email text),
  `not_before` in the future and `claim_id` null; no claim row and no outbox rows.
- **Expect** a WARN line `[transcript-analysis-effects] suggested_actions <id> attempt 1 will
  be retried`.

Drop the block: `ALTER TABLE refactor_platform.email_outbox DROP CONSTRAINT manual_test_block;`

- **Expect** on the first tick after `not_before`: both emails written and sent, the claim
  row, the effect row gone.

### G. Failed after five

Add the block again, load the fixture on a fresh session, and set the row to its last
attempt and due now:

```sql
UPDATE refactor_platform.transcript_analysis_effects
SET attempts = 4, not_before = now() AT TIME ZONE 'UTC'
WHERE id = :'effect';
```

- **Expect** within a minute: `state` `failed`, `attempts` 5, `finished_at` set, `last_error`
  an error kind only, and one ERROR line
  `[transcript-analysis-effects] suggested_actions <id> failed`.
- **Expect** no claim row and no outbox rows. The row is not claimed again.

Drop the block afterwards.

### H. Unknown effect

Insert a row for an effect this build does not know, against the fixture's analysis:

```sql
INSERT INTO refactor_platform.transcript_analysis_effects
  (id, transcript_analysis_id, effect, state, attempts, not_before)
VALUES (gen_random_uuid(), :'analysis', 'manual_test_unknown', 'pending', 0, now() AT TIME ZONE 'UTC');
```

- **Expect** a WARN line `manual_test_unknown <id> is not a known effect; released for later`,
  the row `pending` with `attempts` 0, `last_error` `unknown effect` and `not_before` about
  30 seconds out.

Age it past a day and make it due:

```sql
UPDATE refactor_platform.transcript_analysis_effects
SET created_at = now() - interval '25 hours', not_before = now() AT TIME ZONE 'UTC'
WHERE effect = 'manual_test_unknown';
```

- **Expect** within a minute: `state` `failed`, `attempts` 1, `finished_at` set, `last_error`
  `unknown effect`, and one ERROR line
  `[transcript-analysis-effects] manual_test_unknown <id> failed: unknown effect`.

### I. Cancelled session

On a fresh session, load the fixture, then push the effect out before the job takes it, and
cancel the session through the API:

```sql
UPDATE refactor_platform.transcript_analysis_effects
SET not_before = (now() AT TIME ZONE 'UTC') + interval '1 hour' WHERE id = :'effect';
-- A session with actions can't be cancelled yet (#568): drop the fixture's action first.
DELETE FROM refactor_platform.actions
WHERE coaching_session_id = :'session' AND body LIKE '%[manual_test]';
```

```sh
curl -s -b /tmp/coach.jar -H "$VER" -X DELETE "$BASE/coaching_sessions/<session>" -w '%{http_code}\n'
```

- **Expect** the effect row gone (cascaded with the session), no claim row, no outbox rows of
  kind `suggested_actions` for the session, and no captures for it.

### J. Settings API

As the coachee, with no settings row (`DELETE FROM refactor_platform.user_notification_settings
WHERE user_id = '<coachee>'` first):

| Request | Expect |
|---|---|
| `GET /users/<coachee>/notification_settings` | 200, `suggested_actions_email_enabled` `true`, and still no row |
| `PUT` with `{}` | 200, the full settings, unchanged |
| `PUT` with `{"suggested_actions_email_enabled": false}` | 200, `false`; a row now exists |
| `PUT` with `{"suggested_actions_email_enabled": null}` | 200, still `false` |
| `PUT` with `{"unknown_field": true}` | 422 |
| `GET` and `PUT` `/users/<coach>/notification_settings` | 403 |

```sh
curl -s -b /tmp/coachee.jar -H "$VER" "$BASE/users/<coachee>/notification_settings"
curl -s -b /tmp/coachee.jar -H "$VER" -H 'content-type: application/json' -X PUT \
  "$BASE/users/<coachee>/notification_settings" -d '{}' -w '\n%{http_code}\n'
```

Turn the setting back on afterwards.

### K. Backfill

With the backend stopped, roll the effects migration back, load the fixture's rows from
`actions` through `transcript_suggestions` on a fresh session (skip the effect insert, whose
table is gone), then migrate up again:

```sh
DATABASE_URL=postgres://refactor:password@localhost:5432/refactor \
  sea-orm-cli migrate down -n 1 -s refactor_platform
# load the fixture without its last INSERT
DATABASE_URL=postgres://refactor:password@localhost:5432/refactor \
  sea-orm-cli migrate up -s refactor_platform
```

Check first that `m20261204_000001_create_transcript_analysis_effects` is the last applied
migration (`SELECT version FROM refactor_platform.seaql_migrations ORDER BY version DESC
LIMIT 1`), so `-n 1` rolls back only it.

- **Expect** a claim row for that session and for every other session that has
  suggestions:

  ```sql
  SELECT count(DISTINCT coaching_session_id) FROM refactor_platform.transcript_suggestions;
  SELECT count(*) FROM refactor_platform.coaching_session_suggested_actions_emails;
  ```

  The two counts match.
- **Expect** case C's behavior for that session: a pending effect inserted for its analysis
  completes with no email.

## Cleanup

1. Outbox rows: `DELETE FROM refactor_platform.email_outbox WHERE kind = 'suggested_actions'
   AND recipient_user_id IN ('<coach>', '<coachee>');`
2. Claim rows of the sessions you used: `DELETE FROM
   refactor_platform.coaching_session_suggested_actions_emails WHERE coaching_session_id IN
   (...);` (after case K, only those, not the backfilled ones).
3. Fixture rows: deleting the transcriptions cascades to their analyses, suggestions and
   effects, and to their segments.

   ```sql
   DELETE FROM refactor_platform.transcriptions WHERE external_id LIKE 'manual_test-%';
   DELETE FROM refactor_platform.meeting_recordings WHERE bot_id LIKE 'manual_test-%';
   DELETE FROM refactor_platform.actions WHERE body LIKE '%[manual_test]';
   ```

4. `ALTER TABLE refactor_platform.email_outbox DROP CONSTRAINT IF EXISTS manual_test_block;`
5. Restore both users' `timezone`, their settings (`DELETE FROM
   refactor_platform.user_notification_settings WHERE user_id IN ('<coach>', '<coachee>')`)
   and the coachee's role if case E left it removed.
6. A session cancelled in case I stays cancelled; reseed (`cargo run --bin seed_db`) if you
   need it back.
7. Stop the mock and remove `/tmp/resend_capture.jsonl`.
