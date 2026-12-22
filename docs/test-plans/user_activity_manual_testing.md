# Test Plan: Manually Testing User Login and Activity

Verify that the backend records each user's last login and last activity, writes it once a
minute, and shows it only to super admins and the organization's admins:

```
GET /organizations/{organization_id}/user_activity
```

and that a participant in a coaching relationship can read the other participant's last
activity, and no one else can (section I):

```
GET /organizations/{organization_id}/coaching_relationships/{relationship_id}/activity
```

How it works, in short: every signed-in request except the `/sse` event stream and the
relationship activity read notes the user as active, in memory; a password login also
notes the login. The `user-activity` job writes what was noted every 60 seconds, one row
per user in `refactor_platform.user_activity`. The values are platform-wide, not per organization.

The section that matters most is **E (access)**: the endpoint shows when each member of an
organization was last around, so anyone who is not an admin of that organization, or a
super admin, must be refused.

> [!IMPORTANT]
> **Writes land up to 60 seconds late.** After any step that should change a row, wait about
> 65 seconds, or watch the backend log for `[user-activity] processed N item(s)`, before
> reading psql or the endpoint. Reading sooner shows the previous values and looks like a bug.

## 1. Prerequisites

- Local Postgres, migrations applied (`./scripts/rebuild_db.sh`, then the migrator), and
  seed data from `cargo run --bin seed_db`.
- Backend running locally (`cargo run`), on the branch under test, with its log visible.
- `curl` and `psql`. No email is sent by any step: no Resend setup needed.
- Every request needs the `x-version: 1.0.0` header, or it is refused with 400 before any
  handler runs.

### Helpers

```sh
BASE=http://localhost:4000
VER='x-version: 1.0.0'

# Log in and keep a per-actor cookie jar. $1 = jar name, $2 = email, $3 = password.
login() { curl -s -c "/tmp/$1.jar" -X POST "$BASE/login" \
  -H 'content-type: application/x-www-form-urlencoded' \
  --data-urlencode "email=$2" --data-urlencode "password=$3" -o /dev/null -w '%{http_code}\n'; }

# Read an organization's activity. $1 = jar, $2 = org id.
activity() { curl -s -w '\n%{http_code}\n' -b "/tmp/$1.jar" -H "$VER" \
  "$BASE/organizations/$2/user_activity"; }

# Any signed-in GET. $1 = jar, $2 = path.
get() { curl -s -w '\n%{http_code}\n' -b "/tmp/$1.jar" -H "$VER" "$BASE$2"; }

q() { PGPASSWORD=password psql -h localhost -U refactor -d refactor -tA -c "$1"; }

# One user's stored row: last_login_at | last_active_at.
row() { q "SELECT last_login_at, last_active_at FROM refactor_platform.user_activity
           WHERE user_id = '$1';"; }
```

### Fixture

The seed data has the people this plan needs; every seeded password is `password`. Derive ids
rather than hardcoding them:

```sh
ORG_A=$(q "SELECT id FROM refactor_platform.organizations WHERE name = 'Acme Corp';")
ORG_B=$(q "SELECT id FROM refactor_platform.organizations WHERE slug = 'refactor-group';")

U_SUPER=$(q   "SELECT id FROM refactor_platform.users WHERE email = 'admin@refactorcoach.com';")
U_A_ADMIN=$(q "SELECT id FROM refactor_platform.users WHERE email = 'calebbourg2@gmail.com';")
U_COACH=$(q   "SELECT id FROM refactor_platform.users WHERE email = 'james.hodapp@gmail.com';")
U_COACHEE=$(q "SELECT id FROM refactor_platform.users WHERE email = 'dmanley@hotmail.com';")
U_B_ADMIN=$(q "SELECT id FROM refactor_platform.users WHERE email = 'jim@refactorgroup.com';")
FAKE=00000000-0000-0000-0000-000000000000
```

| Who | Acme Corp (org A) | Refactor Group (org B) |
|---|---|---|
| `admin@refactorcoach.com` (**super**) | global `SuperAdmin`, no membership | |
| `calebbourg2@gmail.com` (**a_admin**) | **Admin**, coaches james and dinah | User |
| `james.hodapp@gmail.com` (**coach**, the two-org user) | User, coached by caleb, coaches `other_user` | User |
| `dmanley@hotmail.com` (**coachee**) | User, coached by caleb | |
| `jim@refactorgroup.com` (**b_admin**) | | **Admin** |
| `other_user@gmail.com` | User, coached by james | |

Add one org A member who never signs in, for sections F and H:

```sh
U_NEVER=$(q "INSERT INTO refactor_platform.users (email, first_name, last_name, created_at, updated_at)
             VALUES ('never@example.test', 'Never', 'Seen', now(), now()) RETURNING id;")
q "INSERT INTO refactor_platform.user_roles (role, organization_id, user_id, created_at, updated_at)
   VALUES ('user', '$ORG_A', '$U_NEVER', now(), now());"
```

Start with an empty table, so every row below comes from this run:

```sh
q "DELETE FROM refactor_platform.user_activity;"
```

## 2. Scenarios

### A. Migration

| # | Step | Expect |
|---|---|---|
| A1 | `q "\d refactor_platform.user_activity"` | Columns `user_id` (uuid, primary key, references `users(id)` on delete cascade), `last_login_at` (timestamptz, nullable), `last_active_at` (timestamptz, not null), `created_at`, `updated_at` (timestamptz, not null, default `now()`) |
| A2 | `q "SELECT tableowner FROM pg_tables WHERE schemaname = 'refactor_platform' AND tablename = 'user_activity';"` | `refactor` |
| A3 | With the backend stopped: `DATABASE_URL=postgres://refactor:password@localhost:5432/refactor sea-orm-cli migrate down -n 1 -s refactor_platform`, then A1 | The migration rolled back is `m20261218_000000_create_user_activity`; A1 reports no such relation |
| A4 | The same with `migrate up -s refactor_platform`, then A1 and A2 | The table is back, as in A1, owned by `refactor` |

A3 rolls back the newest migration. If a later migration has landed, roll back with `-n` covering
it too, and re-apply both in A4.

### B. Login

| # | Step | Expect |
|---|---|---|
| B1 | `login a_admin calebbourg2@gmail.com password` | 200 |
| B2 | Wait for the flush, then `row $U_A_ADMIN` | Both set, at the login time |
| B3 | `activity a_admin $ORG_A` | 200; caleb's entry carries the same two values as B2 |
| B4 | `login nobody dmanley@hotmail.com wrong-password`, wait for the flush, `row $U_COACHEE` | 401; no row for dinah |

### C. Activity

| # | Step | Expect |
|---|---|---|
| C1 | Note B2's values. Wait a little over a minute, then `get a_admin /users/$U_A_ADMIN` | 200 |
| C2 | Wait for the flush, `row $U_A_ADMIN` | `last_active_at` later than in B2; `last_login_at` unchanged |
| C3 | `for i in $(seq 50); do get a_admin /users/$U_A_ADMIN > /dev/null; done` | 50 requests within a few seconds |
| C4 | Watch the next flush in the log; `row $U_A_ADMIN` | One `[user-activity] processed N item(s)` line for the minute, N counting caleb once (not fifty); still one row for caleb, `last_active_at` moved to the last of the 50 |

### D. Event stream

Needs the frontend (`refactor-platform-fe`) running against this backend.

| # | Step | Expect |
|---|---|---|
| D1 | `login coach james.hodapp@gmail.com password`. Sign in as james in a browser and open a page of the coaching session he shares with caleb in Acme. Note `row $U_COACH` after the next flush | A row for james |
| D2 | Leave that tab idle for 3 minutes or more, with only its `/sse` stream open (check the browser's network panel: no other requests). `row $U_COACH` after each flush | `last_active_at` does not move |
| D3 | While the tab stays idle, as caleb (`a_admin`) make a change the tab receives live, such as adding an action to that shared session. After the next flush, `row $U_COACH` | `last_active_at` advances: the tab re-reads data after the live update, and that read is a normal request. Expected |

### E. Access

Log the rest in:

```sh
login super   admin@refactorcoach.com password
login coach   james.hodapp@gmail.com  password
login coachee dmanley@hotmail.com     password
login b_admin jim@refactorgroup.com   password
```

| # | Actor | Request | Expect |
|---|---|---|---|
| E1 | super | `activity super $ORG_A` | 200, the member list |
| E2 | a_admin | `activity a_admin $ORG_A` | 200, the same list as E1 |
| E3 | b_admin | `activity b_admin $ORG_A` | 403 |
| E4 | coach | `activity coach $ORG_A` | 403 |
| E5 | coachee | `activity coachee $ORG_A` | 403 |
| E6 | signed out | `curl -s -w '\n%{http_code}\n' -H "$VER" "$BASE/organizations/$ORG_A/user_activity"` | 401 |
| E7 | a_admin | `curl -s -w '\n%{http_code}\n' -b /tmp/a_admin.jar "$BASE/organizations/$ORG_A/user_activity"` (no `x-version`) | 400 |
| E8 | super | `activity super $FAKE` | 404 |
| E9 | b_admin | `activity b_admin $FAKE` | 403, the same body as E3: a non-admin cannot tell which organizations exist |
| E10 | b_admin | `activity b_admin $ORG_B` | 200: b_admin administers org B, so E3's refusal is about the organization, not the caller |
| E11 | a_admin | `curl -s -w '\n%{http_code}\n' -b /tmp/a_admin.jar -H "$VER" "$BASE/organizations/not-a-uuid/user_activity"` | 400, `Invalid organization_id` |

### F. Response

After a flush, with E's logins recorded:

| # | Step | Expect |
|---|---|---|
| F1 | `activity a_admin $ORG_A` | One entry per org A member (caleb, james, dinah, `other_user@gmail.com`, never), each `user_id` once, ordered by `user_id`; compare with `q "SELECT DISTINCT user_id FROM refactor_platform.user_roles WHERE organization_id = '$ORG_A' ORDER BY 1;"` |
| F2 | F1's entry for `$U_NEVER` | `last_login_at: null`, `last_active_at: null` |
| F3 | Each entry's keys | Exactly `user_id`, `last_login_at`, `last_active_at` |
| F4 | `activity super $ORG_A` and `activity super $ORG_B`, james's entry in each | The same two values in both: activity is platform-wide |
| F5 | `get a_admin /users/$U_A_ADMIN`, `get a_admin /organizations/$ORG_A/users`, and the body of a fresh `POST /login` | None carries `last_login_at` or `last_active_at` |
| F6 | `q "UPDATE refactor_platform.user_activity SET last_login_at = NULL WHERE user_id = '$U_COACHEE';"`, then `activity a_admin $ORG_A` | dinah's `last_login_at` is `null`, `last_active_at` still set: someone seen but not logged in since recording began |

### G. Restart

| # | Step | Expect |
|---|---|---|
| G1 | Right after a flush, note `row $U_A_ADMIN`; then `get a_admin /users/$U_A_ADMIN` and stop the backend within 60 seconds, before the next flush | The stop comes before any `[user-activity] processed` line for that request |
| G2 | Start the backend; `row $U_A_ADMIN` | Unchanged from G1: the unflushed request was lost. Expected, by design |
| G3 | `get a_admin /users/$U_A_ADMIN` (the session cookie survives the restart), wait for the flush, `row $U_A_ADMIN` | `last_active_at` moves to this request |

### H. Delete

| # | Step | Expect |
|---|---|---|
| H1 | `q "INSERT INTO refactor_platform.user_activity (user_id, last_active_at) VALUES ('$U_NEVER', now());"` | One row |
| H2 | `curl -s -w '\n%{http_code}\n' -b /tmp/a_admin.jar -H "$VER" -X DELETE "$BASE/organizations/$ORG_A/users/$U_NEVER"` | 200 (status_code 204) |
| H3 | `row $U_NEVER` | No row: it went with the user |

### I. Relationship read

The relationship in Acme where james coaches `other_user@gmail.com`. Run I1 before anyone
signs in as `other_user`, so they are still unseen:

```sh
U_OTHER=$(q "SELECT id FROM refactor_platform.users WHERE email = 'other_user@gmail.com';")
REL=$(q "SELECT id FROM refactor_platform.coaching_relationships
         WHERE coach_id = '$U_COACH' AND coachee_id = '$U_OTHER' AND organization_id = '$ORG_A';")

# Read a relationship's activity. $1 = jar, $2 = org id, $3 = relationship id.
rel_activity() { curl -s -w '\n%{http_code}\n' -b "/tmp/$1.jar" -H "$VER" \
  "$BASE/organizations/$2/coaching_relationships/$3/activity"; }
```

| # | Actor | Step | Expect |
|---|---|---|---|
| I1 | coach | `q "DELETE FROM refactor_platform.user_activity WHERE user_id = '$U_OTHER';"`, then `rel_activity coach $ORG_A $REL` | 200; `user_id` is `$U_OTHER`, `last_active_at: null`: never seen |
| I2 | other | `login other other_user@gmail.com password`, wait for the flush, then `rel_activity coach $ORG_A $REL` | 200; `user_id` is `$U_OTHER`, `last_active_at` equals `row $U_OTHER`'s second value |
| I3 | other | `rel_activity other $ORG_A $REL` | 200; `user_id` is `$U_COACH`, `last_active_at` equals `row $U_COACH`'s second value |
| I4 | coach | I2's body | `data` has exactly the keys `user_id` and `last_active_at`; no `last_login_at` |
| I5 | coachee | `rel_activity coachee $ORG_A $REL` | 403: dinah is not a participant |
| I6 | a_admin | `rel_activity a_admin $ORG_A $REL` | 403: administering the organization is not participating |
| I7 | super | `rel_activity super $ORG_A $REL` | 403 |
| I8 | coach | `q "DELETE FROM refactor_platform.user_roles WHERE user_id = '$U_OTHER' AND organization_id = '$ORG_A';"`, then `rel_activity coach $ORG_A $REL` | 200; `user_id` is `$U_OTHER`, `last_active_at: null`: a removed participant is hidden even though their row exists |
| I9 | other | `login other other_user@gmail.com password`, then `rel_activity other $ORG_A $REL` | 403: no longer a member of the organization |
| I10 | coach | `q "INSERT INTO refactor_platform.user_roles (role, organization_id, user_id, created_at, updated_at) VALUES ('user', '$ORG_A', '$U_OTHER', now(), now());"`, then `rel_activity coach $ORG_A $REL` | 200; `last_active_at` is set again |
| I11 | coach | `rel_activity coach $ORG_B $REL` | 404: the relationship is not in org B |
| I12 | coach | `rel_activity coach $ORG_A $FAKE` | 404 |
| I13 | signed out | `curl -s -w '\n%{http_code}\n' -H "$VER" "$BASE/organizations/$ORG_A/coaching_relationships/$REL/activity"` | 401 |
| I14 | a_admin | Rerun E1, E2 and F3 | Unchanged: the admin list still carries `last_login_at` and is still admin-only |
| I15 | coach | Note `row $U_COACH`; wait past a flush with no requests as james except `rel_activity coach $ORG_A $REL` calls; `row $U_COACH` again | `last_active_at` unchanged: reading the route does not count as activity |

I10 restores `other_user`'s membership; run it even if I8 or I9 fails.

## 3. Restoring the fixture

H deletes the added user. To reset everything else, rerun `./scripts/rebuild_db.sh`, the
migrations and `cargo run --bin seed_db`.
