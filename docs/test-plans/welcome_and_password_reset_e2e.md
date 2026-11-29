# Manual Test Plan: Welcome and Password Reset, End to End

Covers the emails that carry a sign-in link, run against a local backend and frontend with
real delivery to an inbox the tester owns.

- **Part A** (welcome): an admin adds a member, the welcome email arrives through the outbox,
  its setup link signs them in, a resent invite replaces an unsent older one, and an expired
  link falls back to "Forgot password".
- **Part B** (password reset): not yet written.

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

## Prerequisites

- **Email:** this plan **sends real email**. Use only inbox addresses you own. Each address is one
  account: before reusing one, delete the local user that holds it.
- Local Postgres with migrations applied and seed data (`cargo run --bin seed_db`), and an
  admin of one organization you can sign in as.
- psql against the local database (`DATABASE_URL`).
- The frontend running locally against this backend.
- Env vars set when starting the backend (names only; take the values from your own setup):
  `RESEND_API_KEY`, `FRONTEND_BASE_URL` (the local frontend's URL), and for the reset
  fallback `PASSWORD_RESET_EMAIL_TEMPLATE_ID`. `RESEND_BASE_URL`, `MAGIC_LINK_EXPIRY_SECONDS`
  and `MAGIC_LINK_EMAIL_URL_PATH` keep their defaults unless a step says otherwise.
- A dead local port for A3 (nothing listening), for example `http://localhost:4599`.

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

Delete the members this plan added from the members list (they have no coaching sessions).

## Part B: password reset

The password reset PR adds this part.
