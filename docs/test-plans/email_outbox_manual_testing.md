# Manual Test Plan: Email Outbox Deadlines, Token Conversations and the Magic-Link Throttle

Covers the outbox groundwork for emails that carry an expiring link: a row's `deadline`,
the token conversation (`Subject::Token`, stored as `user/{id}/{purpose}`), `replace`
superseding older unsent rows, the tightened CHECK that a row keeps its body exactly while
pending, and the per-IP throttle on `/magic-link/*`.

This plan drives the outbox directly, apart from any sender (the welcome email, the one
sender using `replace`, has its own plan, `welcome_and_password_reset_e2e.md`): rows are
inserted with SQL, the sweep delivers them to a mock Resend, and results are read
back with psql and the backend log.

Design: `docs/architecture/email_outbox.md`, `docs/architecture/throttling.md`.

## What is implemented (expected behavior)

- A row expires at the earlier of `created_at + 20h` and its `deadline`. A claimed row past
  its deadline is failed without a delivery: `state` `failed`, `request` NULL, `last_error`
  `deadline passed before it could be sent`, and an ERROR log line containing
  `cannot meet its deadline after`. A row past the 20-hour cutoff keeps its own text,
  `expired before it could be sent`, and its own log line, `expired after`.
- A delivery the provider asks to retry is failed at once when its next attempt would land
  at or past the deadline: `last_error` `would miss its deadline: ` followed by the
  provider's error, and an ERROR log line containing `cannot meet its deadline after`.
- A token-conversation row never waits behind the same user's `user/{id}` rows.
- `replace` fails every pending row in its conversation that no live lease holds
  (`last_error` `superseded by a newer email`, body cleared), then sets the deadline of
  every row still pending to now, then writes the new row. The new row is claimable at once, and a
  leased older row released for a retry fails unsent at its next claim.
- The CHECK `email_outbox_request_only_while_pending` requires `request` to be non-NULL
  exactly when `state` is `pending`.
- A row with no deadline behaves exactly as before.
- `/magic-link/validate` and `/magic-link/complete-setup` share the `AUTH_ENDPOINT` per-IP
  throttle: a burst of 10, then 429.

## Prerequisites

- **Email:** the dev `.env` sends real email through Resend. Every case here points the
  backend at a mock Resend with `RESEND_BASE_URL`, so nothing real is sent. Do not run it
  without the mock.
- Local Postgres with migrations applied through `m20261128_000000_add_deadline_to_email_outbox`
  and seed data (`cargo run --bin seed_db`), so at least one user exists.
- psql against the local database (`DATABASE_URL`).
- Env vars set when starting the backend: `RESEND_BASE_URL`, `RESEND_API_KEY` (any
  non-empty value; the mock never checks it), `FRONTEND_BASE_URL`.
- A spare port: a backend from another branch may already be on 4000, so this plan uses 4001.

## Setup

1. Save the mock Resend as `/tmp/mock_resend.py`. It records every request and answers 500
   while `/tmp/resend_fail` exists, 200 otherwise:

   ```python
   import json, os, http.server
   class H(http.server.BaseHTTPRequestHandler):
       def do_POST(self):
           body = self.rfile.read(int(self.headers.get('content-length', 0)))
           with open('/tmp/resend_capture.jsonl', 'a') as f:
               f.write(json.dumps({'path': self.path, 'key': self.headers.get('Idempotency-Key'),
                                   'body': json.loads(body or b'{}')}) + '\n')
           code = 500 if os.path.exists('/tmp/resend_fail') else 200
           self.send_response(code); self.end_headers()
           self.wfile.write(b'{"id":"mock"}' if code == 200 else b'{"error":"boom"}')
       def log_message(self, *a): pass
   http.server.HTTPServer(('127.0.0.1', 4555), H).serve_forever()
   ```

2. Start it: `python3 /tmp/mock_resend.py &`
3. Start the backend, keeping its log:

   ```
   RESEND_BASE_URL=http://localhost:4555 \
   RESEND_API_KEY=<any value> \
   FRONTEND_BASE_URL=http://localhost:3000 \
     ./target/debug/refactor_platform_rs -l INFO --port 4001 2>&1 | tee /tmp/outbox_backend.log
   ```

4. Pick a user and keep their id for the SQL below:

   ```sql
   SELECT id, email FROM refactor_platform.users ORDER BY created_at LIMIT 1;
   ```

   `<user>` below is that id. Every seeded row uses `kind` `manual_test` so cleanup can find it.

A seeded row's body, used as `<body>` below (any subject works; the subject tells captures apart):

```json
{"from":{"email":"sender@example.com","name":null},"to":[{"email":"recipient@example.com","name":null}],"reply_to":null,"subject":"<label>","html":"<p><label></p>","text":"<label>","attachments":[]}
```

Insert a row with:

```sql
INSERT INTO refactor_platform.email_outbox
  (id, kind, subject_key, recipient_user_id, position, request, state, attempts,
   not_before, deadline, created_at, updated_at)
VALUES
  (gen_random_uuid(), 'manual_test', '<subject key>', '<user>', 0, '<body>'::jsonb,
   'pending', 0, <not_before>, <deadline>, <created_at>, <created_at>);
```

The sweep compares naive UTC: write `not_before` and `deadline` as
`(now() AT TIME ZONE 'UTC') + interval '...'`, and `created_at` as `now() + interval '...'`.

Read rows back with:

```sql
SELECT subject_key, request->>'subject' AS label, state, attempts, last_error,
       not_before, deadline, finished_at
FROM refactor_platform.email_outbox
WHERE kind = 'manual_test'
ORDER BY created_at;
```

---

## Cases

### 1. A row past its deadline fails unsent

Insert a row in `user/<user>/password_reset` labelled `too late`, with `not_before` now and
`deadline` one minute ago.

- **Expect** within about a second: `state` `failed`, `request` NULL, `finished_at` set,
  `last_error` `deadline passed before it could be sent`.
- **Expect** no capture for `too late` in `/tmp/resend_capture.jsonl`.
- **Expect** a log line `[email-outbox] manual_test email <id> cannot meet its deadline after
  0 attempt(s) and will not be sent` at ERROR.

### 2. A retry that would land past the deadline fails at once

`touch /tmp/resend_fail`, then insert a row in `user/<user>/password_reset` labelled
`short-lived`, with `not_before` now and `deadline` 20 seconds from now. The first backoff
is 30 seconds, so a retry could only come after the deadline.

- **Expect** one capture for `short-lived`.
- **Expect** the row `failed` with `request` NULL and `last_error`
  `would miss its deadline: ` followed by the mock's error straight away, not `pending`
  with a later `not_before`.
- **Expect** a log line containing `cannot meet its deadline after 1 attempt(s) and will not
  be sent:` followed by the mock's error, and no `will be retried` line for it.

`rm /tmp/resend_fail` afterwards.

### 3. A token-conversation row is not held back by the user's own conversation

Insert a row in `user/<user>` labelled `stuck`, `created_at` five minutes ago and
`not_before` an hour from now. Then insert a row in `user/<user>` labelled `behind`, and
one in `user/<user>/password_reset` labelled `reset`, both due now with no deadline.

- **Expect** `reset` captured and `sent` within about a second.
- **Expect** `stuck` and `behind` both still `pending` with their bodies, and no capture
  for either: `behind` waits behind `stuck` in the user's conversation.

### 4. Supersede

No route calls `replace` yet, so it cannot be driven from the API. Its behavior is covered
by `domain/src/email_outbox_sqlite_tests.rs::replace_fails_the_older_unsent_email_and_ends_the_deadline_of_one_in_flight`
and `domain/src/jobs/email_outbox_sqlite_tests.rs::a_replaced_email_in_flight_never_holds_back_the_newer_one_or_goes_on_a_retry`.
When the first sender moves onto it (a password reset requested twice, say), its end state
reads back as:

```sql
SELECT request->>'subject' AS label, state, last_error, deadline IS NOT NULL AS has_deadline,
       request IS NULL AS body_cleared
FROM refactor_platform.email_outbox
WHERE subject_key = 'user/<user>/password_reset'
ORDER BY created_at;
```

- **Expect** every older row that was not mid-send `failed`, `body_cleared` true,
  `last_error` `superseded by a newer email`.
- **Expect** an older row that was mid-send (leased) to keep its body and claim, with its
  `deadline` set to the moment of the replace: `sent` if that delivery succeeded, and if it
  was released for a retry, `failed` unsent at its next claim with `last_error`
  `deadline passed before it could be sent` and `body_cleared` true.
- **Expect** the newest row delivered at once, not waiting behind the in-flight one.

### 5. The CHECK refuses a finished row that keeps its body

Stop the backend first so the sweep cannot claim the row. Insert a row in `user/<user>`
labelled `check`, due an hour from now. Then:

```sql
UPDATE refactor_platform.email_outbox
SET state = 'sent', finished_at = now()
WHERE kind = 'manual_test' AND request->>'subject' = 'check';
```

- **Expect** `violates check constraint "email_outbox_request_only_while_pending"`.
- Repeat with `request = NULL` added to the `SET`. **Expect** it succeeds.
- Insert a pending row with `request` NULL. **Expect** the same constraint violation.

Start the backend again before the next case.

### 6. No deadline behaves as before

`touch /tmp/resend_fail`, then insert a row in `user/<user>` labelled `plain`, due now with
no deadline.

- **Expect** one capture, the row `pending` with `attempts` 1, `last_error` `500 ...` from
  the mock, `not_before` about 30 seconds later, and a `will be retried` log line.
- `rm /tmp/resend_fail` and wait out the backoff.
- **Expect** a second capture with the same `Idempotency-Key`, then `sent` with `request`
  NULL.
- Insert one more row labelled `old`, `created_at` 21 hours ago, due now, no deadline.
  **Expect** `failed`, `last_error` `expired before it could be sent`, and a log line
  `expired after 0 attempt(s)`, never `cannot meet its deadline`.

### 7. The magic-link routes answer 429 past the per-IP burst

```
for i in $(seq 1 11); do
  curl -s -o /dev/null -w '%{http_code}\n' -H 'X-Forwarded-For: 203.0.113.9' \
    'http://localhost:4001/magic-link/validate?token=not-a-token'
done
```

- **Expect** ten non-429 answers (an invalid token's error), then `429` with a
  `Retry-After` header on the eleventh.
- **Expect** the same from `POST /magic-link/complete-setup` with a different
  `X-Forwarded-For`, which gets its own bucket:

  ```
  for i in $(seq 1 11); do
    curl -s -o /dev/null -w '%{http_code}\n' -X POST -H 'X-Forwarded-For: 203.0.113.10' \
      -H 'Content-Type: application/json' -d '{}' \
      http://localhost:4001/magic-link/complete-setup
  done
  ```

The bucket refills one request every 6 seconds; wait a minute before repeating.

### 8. The migration reverses cleanly

Stop the backend, delete the seeded rows (Cleanup), then:

```
DATABASE_URL=<local database URL> sea-orm-cli migrate down -n 1 -s refactor_platform
```

- **Expect** `deadline` gone from `\d refactor_platform.email_outbox`, the constraint
  `email_outbox_pending_has_request` back as `CHECK (state <> 'pending' OR request IS NOT
  NULL)`, and `email_outbox_request_only_while_pending` gone.
- Run `migrate up`. **Expect** the column and the tightened constraint back.

---

## Cleanup

```sql
DELETE FROM refactor_platform.email_outbox WHERE kind = 'manual_test';
```

Then stop the mock and remove its files: `rm -f /tmp/resend_capture.jsonl /tmp/resend_fail`.
