# Manual Test Plan: Welcome and Password Reset, End to End

Covers the emails that carry a sign-in link, run against a local backend and frontend with
real delivery to an inbox the tester owns.

- **Part A** (welcome): an admin adds a member, the welcome email arrives through the outbox,
  its setup link signs them in, a resent invite replaces an unsent older one, and an expired
  link falls back to "Forgot password".
- **Part B** (password reset): a member requests a reset, the reset email arrives through
  the outbox, its link sets a new password once, a newer request replaces an older link, an
  unknown address gets the same response and no email, and an expired link shows the
  frontend's error.
- **Part C** (links that end early): changing the password or the email address ends every
  outstanding setup and reset link, an email change needs the current password, and a member
  created with a password is welcomed to sign in, with no setup link.

Design: `docs/architecture/email_outbox.md`, `docs/architecture/email_composition.md`,
`docs/architecture/email_notifications.md`.

## What is implemented (expected behavior)

- Creating a member stores their setup token and writes the welcome email (`kind`
  `welcome`, `subject_key` `user/{id}/setup`) in the create's transaction, with the token's
  expiry as the row's `deadline`. The outbox sweep sends it.
- The email's subject is "{Admin full name} invited you to Refactor Coach"; its button,
  "Finish setting up my account", opens `{FRONTEND_BASE_URL}/setup/{token}`; it says how long
  the link lasts, from `MAGIC_LINK_EXPIRY_SECONDS`.
- Resending the invite stores a new token, which ends the older link, and writes a new
  email that fails any older welcome email not yet sent (`last_error` `superseded by a newer
  email`). Only the newest link works.
- A link used after its token expires shows the frontend's error; "Forgot password" on the
  sign-in page still lets the member set a password.
- Requesting a reset answers the same for a known and an unknown address. For a known
  address, a background task then stores a reset token and writes the reset email (`kind`
  `password_reset`, `subject_key` `user/{id}/password_reset`) in one transaction, with the
  token's expiry as the row's `deadline`. The outbox sweep sends it. An unknown address
  writes nothing.
- The reset email's subject is "Reset your Refactor Coach password"; its button, "Reset my
  password", opens `{FRONTEND_BASE_URL}/reset-password/{token}`; it says the link expires a
  time after the request, from `PASSWORD_RESET_TOKEN_EXPIRY_SECONDS` (30 minutes by
  default).
- A newer request stores a new token, which ends the older link, and fails an older reset
  email not yet sent (`last_error` `superseded by a newer email`). Requests for one address
  are limited to one a minute and five a day.
- Setting a password (a change while signed in, a completed reset or a completed setup) and
  changing the email address each delete every setup and reset link the user has, in the
  same transaction as the write. A link opened afterwards shows the frontend's invalid or
  expired link error.
- Changing the email address (`PUT /users/{id}`) needs `current_password`. Without it, or
  with a wrong one, the answer is 422 with `details.reason` `current_password_required` or
  `current_password_incorrect`, and nothing is written. A wrong current password on a
  password change is the same 422, so neither signs the user out.
- A member an admin created with a password gets a welcome email that links to the dashboard
  ("Sign in to Refactor Coach", step 1 "Sign in with the password {admin} gave you") and no
  setup link is stored. A setup link works only while the account has no password
  (`GET /magic-link/validate` 404 otherwise).

## Prerequisites

- **Email:** this plan **sends real email**. Use only inbox addresses you own. Each address is one
  account: before reusing one, delete the local user that holds it.
- Local Postgres with migrations applied and seed data (`cargo run --bin seed_db`), and an
  admin of one organization you can sign in as.
- psql against the local database (`DATABASE_URL`).
- The frontend running locally against this backend.
- Env vars set when starting the backend (names only; take the values from your own setup):
  `RESEND_API_KEY` and `FRONTEND_BASE_URL` (the local frontend's URL). `RESEND_BASE_URL`,
  `MAGIC_LINK_EXPIRY_SECONDS`, `MAGIC_LINK_EMAIL_URL_PATH`, `PASSWORD_RESET_EMAIL_URL_PATH`
  and `PASSWORD_RESET_TOKEN_EXPIRY_SECONDS` keep their defaults unless a step says otherwise.
- A dead local port for A3 and B3 (nothing listening), for example `http://localhost:4599`.

Useful query, run after each step:

```sql
SELECT kind, subject_key, state, deadline, last_error, created_at
FROM refactor_platform.email_outbox
ORDER BY created_at DESC LIMIT 5;
```

## Part A: welcome

### A1. Adding a member sends the welcome email

1. Start the backend and frontend. Sign in as the admin.
2. Add a member to the organization with the first inbox address, with a coaching
   relationship to an existing coach.
3. Check the outbox: one `welcome` row in `user/{new id}/setup`, `deadline` about
   `MAGIC_LINK_EXPIRY_SECONDS` from now, `state` `sent` within a few seconds.
4. Check the inbox: the subject names the admin; the email names the organization, says
   "Before your first coaching session:", lists three steps, and says the link expires in
   3 days (at the default expiry).
5. Check the backend log: no line names the member's email address, the token or the link.

### A2. The setup link signs the member in

1. Open the email's button. The frontend's setup page loads.
2. Set a password (the page asks only for the password and its confirmation). Sign in with it.
3. Expected: sign-in succeeds. Opening the same link again shows the frontend's error, since
   a link works once.

### A3. A resent invite replaces an unsent older one

1. Stop the backend. Restart it with `RESEND_BASE_URL` set to the dead port, so the sweep
   cannot deliver.
2. Add a second member with the second inbox address.
3. Resend their invite twice from the members list.
4. Check the outbox: the two older `welcome` rows for that user are `failed` with
   `superseded by a newer email` and an empty `request`; the newest is `pending`.
5. Check the tokens: only the newest link's token is stored, so the older links, never
   delivered, could not work anyway.

   ```sql
   SELECT count(*) FROM refactor_platform.magic_link_tokens
   WHERE user_id = '<second member id>' AND purpose = 'setup';
   ```

   Expected: `1`.
6. Stop the backend. Restart it with `RESEND_BASE_URL` unset.
7. Expected: exactly one welcome email arrives in the second inbox, and the newest row is
   `sent`. Its link opens the setup page and setting a password works.

### A4. An expired link falls back to "Forgot password"

1. Stop the backend. Restart it with `MAGIC_LINK_EXPIRY_SECONDS=120`.
2. Add a third member with the third inbox address. The email says the link expires in
   2 minutes.
3. Wait more than 2 minutes, then open the email's button.
4. Expected: `GET /magic-link/validate` answers 410 (`token_expired`), and the frontend shows its
   expired link message, pointing to "Forgot password" rather than asking to retry.
5. On the sign-in page choose "Forgot password", enter the third address, and follow the
   reset email to set a password. Sign in with it.
6. Restart the backend without `MAGIC_LINK_EXPIRY_SECONDS` when done.

### Cleanup

Part B uses the A1 member, so clean up after Part B.

## Part B: password reset

Uses the member from A1, who set a password in A2. Requests for one address are limited to
one a minute: wait at least 60 seconds between requests for the same address, or the
frontend shows the rate-limit message instead.

### B1. A reset email arrives and its link sets a new password

1. Sign out. On the sign-in page choose "Forgot password" and enter the first inbox address.
2. Expected: the frontend says to check the inbox if an account exists.
3. Check the outbox: one `password_reset` row in `user/{member id}/password_reset`,
   `deadline` about `PASSWORD_RESET_TOKEN_EXPIRY_SECONDS` from now, `state` `sent` within a
   few seconds.
4. Check the inbox: the subject is "Reset your Refactor Coach password"; the email says the
   link works once and expires 30 minutes after the request (at the default expiry), and
   that ignoring it changes nothing.
5. Open the email's button. The frontend's reset page loads.
6. Set a new password. Sign in with it: sign-in succeeds. Sign out and sign in with the old
   password: sign-in fails.
7. Check the backend log: the `[password-reset]` lines name the user id only; no line names
   the address, the token or the link.

### B2. A reset link works once

1. Open the B1 email's button again.
2. Expected: the frontend shows its invalid or expired link error.

### B3. A newer request replaces the older link

1. Request a reset for the first address. Wait for the email (call it the first).
2. Wait at least 60 seconds. Request again and wait for the second email.
3. Open the first email's button. Expected: the frontend's error; the older link ended.
4. Open the second email's button and set a new password. Expected: it works.
5. Stop the backend. Restart it with `RESEND_BASE_URL` set to the dead port, so the sweep
   cannot deliver.
6. Request a reset for the first address, wait at least 60 seconds, and request again.
7. Check the outbox: the older of the two new `password_reset` rows is `failed` with
   `superseded by a newer email` and an empty `request`; the newer is `pending`.
8. Check the tokens:

   ```sql
   SELECT count(*) FROM refactor_platform.magic_link_tokens
   WHERE user_id = '<member id>' AND purpose = 'password_reset';
   ```

   Expected: `1`.
9. Stop the backend. Restart it with `RESEND_BASE_URL` unset.
10. Expected: exactly one more reset email arrives, the newest row is `sent`, and its link
    sets a new password.

### B4. An unknown address gets the same answer and no email

1. Note the newest outbox row's `created_at`.
2. On the sign-in page choose "Forgot password" and enter an address no account uses (one
   you own).
3. Expected: the frontend shows the same message as in B1, with no visible delay
   difference.
4. Check the outbox: no row newer than the one noted. No email arrives.
5. Check the backend log: a `reset requested for unknown email` line with an
   `email_hash_prefix`, and no line naming the address.

### B5. An expired link shows the frontend's error

1. Stop the backend. Restart it with `PASSWORD_RESET_TOKEN_EXPIRY_SECONDS=120`.
2. Request a reset for the first address (at least 60 seconds after the last one). The
   email says the link expires 2 minutes after the request.
3. Wait more than 2 minutes, then open the email's button.
4. Expected: the frontend shows its invalid or expired link error, and the password is
   unchanged.
5. Restart the backend without `PASSWORD_RESET_TOKEN_EXPIRY_SECONDS` when done.

### Cleanup

Delete the members this plan added from the members list (they have no coaching sessions).

## Part C: links that end early

Uses the member from A1. Wait at least 60 seconds between reset requests for one address.

### C1. Changing the password ends an emailed reset link

1. Sign out. Request a reset for the first address and wait for the email. Do not open it.
2. Sign in and change the password from the profile page. The frontend signs you out,
   since a password change ends every session.
3. Open the reset email's button.
4. Expected: `POST /password-reset/validate` answers 400 and the frontend shows its invalid
   or expired link error, with no form.
5. Check the tokens: `0`.

   ```sql
   SELECT count(*) FROM refactor_platform.magic_link_tokens
   WHERE user_id = '<member id>';
   ```

6. Control: request a fresh reset and complete it. Expected: it works, and the new password
   signs in.

### C2. Changing the email address ends an emailed reset link

1. Sign out. Request a reset for the first address and wait for the email. Do not open it.
2. Sign in and change the email address on the profile page to the second inbox address
   (free once Part A's cleanup deleted its member, or use another address you own),
   entering the current password when asked.
3. Open the reset email's button.
4. Expected: the frontend's invalid or expired link error, and the C1 token count is `0`.
5. Try the change again with a wrong current password. Expected: refused (422,
   `current_password_incorrect`), you stay signed in, and the address is unchanged. Without
   one (curl, as in C3, `PUT /users/<member id>` with only `email`): 422,
   `current_password_required`.
6. On the profile page's password tab, enter a wrong current password. Expected: refused
   (422, `current_password_incorrect`) and you stay signed in.
7. Change the email address back to the first inbox address.

### C3. A member created with a password is welcomed to sign in

The frontend's add-member dialog sends no password, so this step uses curl.

1. Sign in as the admin with curl:

   ```bash
   BASE=http://localhost:4000
   curl -s -c /tmp/admin.jar -X POST "$BASE/login" \
     -H 'content-type: application/x-www-form-urlencoded' \
     --data-urlencode 'email=<admin email>' --data-urlencode 'password=<admin password>' \
     -o /dev/null -w '%{http_code}\n'
   ```

2. Create a member with a password, using an inbox address you own that no account uses:

   ```bash
   curl -s -b /tmp/admin.jar -X POST "$BASE/organizations/<org id>/users" \
     -H 'x-version: 1.0.0' -H 'content-type: application/json' \
     -d '{"email":"<address>","first_name":"Setup","last_name":"Check","display_name":"Setup Check","timezone":"America/Chicago","password":"<a password of 12+ characters>"}'
   ```

3. Expected: the welcome email arrives. Its first step says "Sign in with the password
   {admin first name} gave you", its button is "Sign in to Refactor Coach" and opens the
   dashboard, and it says nothing about a link expiring.
4. Check the outbox and tokens: the `welcome` row's `subject_key` is `user/{new id}` with no
   `deadline`, and the member has no row in `magic_link_tokens`.
5. Expected: the member signs in with the password from step 2.
6. Delete this member from the members list.
