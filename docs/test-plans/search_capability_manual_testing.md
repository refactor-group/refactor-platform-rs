# Test Plan: Manually Testing the Search Capability

Verify that `GET /search` finds what it should, filters how it should, and —
above all — returns **nothing the caller could not already read directly**.
Companion to the
[search implementation plan](../implementation-plans/search-capability-backend.md).

The single most important property: **search is a new read path over old data,
so every authorization boundary that exists today must hold through it.** A
search hit, a snippet, a result count, or even a *difference in response shape*
that reveals the existence of another relationship's content is an access leak,
even if the full record is never returned.

> [!IMPORTANT]
> Silent dropping is part of the contract. A regular user requesting
> `types=users,organizations` gets **200 with those types absent**, not a 403.
> When a scenario below says "zero hits", a 403 or an error-shaped response is
> a **failure** — it leaks that the boundary exists and where it is.

> [!NOTE]
> Scenario applicability by delivery phase:
> A–H apply from **PR 1** (keyword core). M applies from **PR 1b**
> (transcript suggestions). I applies from **PR 2**
> (transcripts). J applies from **PR 3** (members/organizations). K applies
> from **PR 4** (MCP tool). L applies from **PR 6** (semantic). Run the full
> plan again after each phase lands — every new searchable type is a new
> potential leak path.

## 1. Prerequisites

- Backend on the branch/preview deploying the phase under test.
- An API client with an authenticated cookie jar per persona (`curl -b`,
  Postman, or devtools on a logged-in tab). Every request needs the
  `X-Version` header.
- Two organizations and six personas:

| Persona | Role | Purpose |
|---|---|---|
| *Casey* | coach in **Acme**, relationship **R1** with Robin | the regular-user searcher |
| *Robin* | coachee in R1; also a plain member of **Globex** | multi-org regular user; later the removal subject |
| *Jordan* + *Morgan* | coach/coachee of relationship **R2** in Acme (no overlap with Casey) | the leak target inside the same org |
| *Alex* | **Admin** of Acme only; participates in no relationship | proves the `Admin` role grants **no** relationship visibility |
| *Sam* | global **SuperAdmin** | the unrestricted tier |
| *Pat* | coach of relationship **G1** in Globex | the cross-org leak target |

- Seed each relationship's content with a unique sentinel word that appears
  nowhere else, in **every** searchable field:

| Sentinel | Where it must appear |
|---|---|
| `kumquat` | R1: session title, goal title *and* body, action body, agreement body, one live topic body, one **soft-deleted** topic body, a pending transcript suggestion's proposal body plus accepted/dismissed ones that must stay hidden (PR 1b+), transcript segments (PR 2+), note body via the collaborative editor (PR 5+) |
| `tamarind` | R2: same spread |
| `yuzu` | G1 (Globex): same spread |

- Additionally: one **archived** organization (*Initech*, `archived_at` set)
  and one Acme member with no relationship at all (for J).
- One **bare session** in R1: no title, no topics, no goals — containing only
  an action whose body includes `kumquat`. This is the only way to observe the
  display-title fallback, since a titleless session has no text of its own to
  match.

### 1.1 Helpers

```sh
BASE=http://localhost:4000
VER='x-version: 1.0.0'

# Log in and keep a per-persona cookie jar. $1 = jar name, $2 = email, $3 = password.
login() { curl -s -c "/tmp/$1.jar" -X POST "$BASE/login" \
  -H 'content-type: application/x-www-form-urlencoded' \
  --data-urlencode "email=$2" --data-urlencode "password=$3" -o /dev/null -w '%{http_code}\n'; }

# Search as a persona. $1 = jar, $2 = raw query string (URL-encode yourself:
# %20 for spaces — needed for the trailing-space prefix opt-out checks).
search() { curl -s -b "/tmp/$1.jar" -H "$VER" "$BASE/search?$2"; }

for p in casey robin jordan morgan alex sam pat quinn; do
  login "$p" "$p@search.test" password
done
```

### 1.2 SQL fixture

Builds the entire persona/sentinel corpus from section 1 on top of a seeded
local database (`./scripts/rebuild_db.sh`, migrations, `cargo run --bin
seed_db` — the seed must run first: every persona's password hash is copied
from a seeded user, so they all log in with `password`). Every id is fixed, so
the requests in the scenarios can be written once; the script deletes and
recreates its own rows, so it is safe to rerun.

```sh
psql postgres://refactor:password@localhost:5432/refactor <<'SQL'
BEGIN;
SET search_path TO refactor_platform;

-- Cleanup (children first; the optional 1.3 volume rows are caught via parent ids).
DELETE FROM transcript_suggestions  WHERE coaching_session_id::text LIKE '0d000000-%';
DELETE FROM transcript_analyses     WHERE id::text LIKE '1f000000-%';
DELETE FROM transcript_segments     WHERE id::text LIKE '1e000000-%';
DELETE FROM transcriptions          WHERE id::text LIKE '1d000000-%';
DELETE FROM meeting_recordings      WHERE id::text LIKE '1c000000-%';
DELETE FROM actions_users           WHERE action_id IN (SELECT id FROM actions WHERE coaching_session_id::text LIKE '0d000000-%');
DELETE FROM coaching_session_topics WHERE coaching_session_id::text LIKE '0d000000-%';
DELETE FROM agreements              WHERE coaching_session_id::text LIKE '0d000000-%';
DELETE FROM actions                 WHERE coaching_session_id::text LIKE '0d000000-%';
DELETE FROM goals                   WHERE coaching_relationship_id::text LIKE '0c000000-%';
DELETE FROM coaching_sessions       WHERE coaching_relationship_id::text LIKE '0c000000-%';
DELETE FROM coaching_relationships  WHERE id::text LIKE '0c000000-%';
DELETE FROM user_roles              WHERE user_id::text LIKE '0b000000-%';
DELETE FROM users                   WHERE id::text LIKE '0b000000-%';
DELETE FROM organizations           WHERE id::text LIKE '0a000000-%';

-- Organizations. Initech is archived (Scenario E / PR 3+).
INSERT INTO organizations (id, name, slug, created_at, updated_at, archived_at) VALUES
  ('0a000000-0000-4000-a000-000000000001', 'Search Acme',    'search-acme',    now(), now(), NULL),
  ('0a000000-0000-4000-a000-000000000002', 'Search Globex',  'search-globex',  now(), now(), NULL),
  ('0a000000-0000-4000-a000-000000000003', 'Search Initech', 'search-initech', now(), now(), now());

-- Personas. Gale is G1's coachee (Robin must stay a non-participant in Globex);
-- Quinn is the Acme member with no relationship (Scenario J).
INSERT INTO users (id, email, first_name, last_name, display_name, password, created_at, updated_at)
SELECT v.id::uuid, v.email, v.fn, v.ln, v.fn, s.password, now(), now()
FROM (VALUES
  ('0b000000-0000-4000-a000-000000000001', 'casey@search.test',  'Casey',  'Searcher'),
  ('0b000000-0000-4000-a000-000000000002', 'robin@search.test',  'Robin',  'Multiorg'),
  ('0b000000-0000-4000-a000-000000000003', 'jordan@search.test', 'Jordan', 'Leaktarget'),
  ('0b000000-0000-4000-a000-000000000004', 'morgan@search.test', 'Morgan', 'Leaktarget'),
  ('0b000000-0000-4000-a000-000000000005', 'alex@search.test',   'Alex',   'Orgadmin'),
  ('0b000000-0000-4000-a000-000000000006', 'sam@search.test',    'Sam',    'Superadmin'),
  ('0b000000-0000-4000-a000-000000000007', 'pat@search.test',    'Pat',    'Crossorg'),
  ('0b000000-0000-4000-a000-000000000008', 'gale@search.test',   'Gale',   'Crossorg'),
  ('0b000000-0000-4000-a000-000000000009', 'quinn@search.test',  'Quinn',  'Norelationship')
) AS v(id, email, fn, ln)
CROSS JOIN (SELECT password FROM users WHERE email = 'james.hodapp@gmail.com') s;

INSERT INTO user_roles (id, role, organization_id, user_id, created_at, updated_at) VALUES
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000001', now(), now()), -- Casey @ Acme
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002', now(), now()), -- Robin @ Acme
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000002', now(), now()), -- Robin @ Globex
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000003', now(), now()), -- Jordan @ Acme
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000004', now(), now()), -- Morgan @ Acme
  (gen_random_uuid(), 'admin', '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000005', now(), now()), -- Alex admin @ Acme
  (gen_random_uuid(), 'super_admin', NULL,                             '0b000000-0000-4000-a000-000000000006', now(), now()), -- Sam
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000007', now(), now()), -- Pat @ Globex
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000008', now(), now()), -- Gale @ Globex
  (gen_random_uuid(), 'user',  '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000009', now(), now()); -- Quinn @ Acme

-- Relationships: R1 (Casey→Robin, Acme), R2 (Jordan→Morgan, Acme), G1 (Pat→Gale, Globex).
INSERT INTO coaching_relationships (id, organization_id, coach_id, coachee_id, slug, created_at, updated_at) VALUES
  ('0c000000-0000-4000-a000-000000000001', '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002', 'search-r1', now(), now()),
  ('0c000000-0000-4000-a000-000000000002', '0a000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000003', '0b000000-0000-4000-a000-000000000004', 'search-r2', now(), now()),
  ('0c000000-0000-4000-a000-000000000003', '0a000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000007', '0b000000-0000-4000-a000-000000000008', 'search-g1', now(), now());

-- Sessions: S1 (R1, titled), SB (R1, the bare titleless session), S2 (R2), SG (G1).
-- S1's title has "harvest kumquat" in that order, so q="kumquat harvest" proves phrase order-sensitivity.
INSERT INTO coaching_sessions (id, coaching_relationship_id, date, duration_minutes, title, scheduled_by_user_id, created_at, updated_at) VALUES
  ('0d000000-0000-4000-a000-000000000001', '0c000000-0000-4000-a000-000000000001', now()::timestamp, 60, 'Planning the harvest kumquat review', '0b000000-0000-4000-a000-000000000001', now(), now()),
  ('0d000000-0000-4000-a000-000000000002', '0c000000-0000-4000-a000-000000000002', now()::timestamp, 60, 'Tamarind tasting session', '0b000000-0000-4000-a000-000000000003', now(), now()),
  ('0d000000-0000-4000-a000-000000000003', '0c000000-0000-4000-a000-000000000003', now()::timestamp, 60, 'Yuzu strategy session', '0b000000-0000-4000-a000-000000000007', now(), now()),
  ('0d000000-0000-4000-a000-000000000004', '0c000000-0000-4000-a000-000000000001', now()::timestamp, 60, NULL, '0b000000-0000-4000-a000-000000000001', now(), now());

-- Each participant's notice, as the app stamps it at create (a session without one is reminded).
INSERT INTO coaching_session_notices (coaching_session_id, user_id, notice_given_at)
SELECT cs.id, participant.user_id, now()
FROM coaching_sessions cs
JOIN coaching_relationships cr ON cr.id = cs.coaching_relationship_id
CROSS JOIN LATERAL (VALUES (cr.coach_id), (cr.coachee_id)) AS participant(user_id)
WHERE cs.id::text LIKE '0d000000-%';

-- Goals. R1's body contains the word "goal" (Scenario B's negation check).
INSERT INTO goals (id, coaching_relationship_id, user_id, title, body, status, created_at, updated_at) VALUES
  ('0e000000-0000-4000-a000-000000000001', '0c000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002', 'Kumquat orchard', 'Grow a kumquat orchard as this year''s stretch goal.', 'in_progress', now(), now()),
  ('0e000000-0000-4000-a000-000000000002', '0c000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000004', 'Tamarind supply', 'Secure a reliable tamarind supply chain.', 'in_progress', now(), now()),
  ('0e000000-0000-4000-a000-000000000003', '0c000000-0000-4000-a000-000000000003', '0b000000-0000-4000-a000-000000000008', 'Yuzu expansion', 'Expand yuzu production to a second grove.', 'in_progress', now(), now());

-- Actions. One R1 action linked to the goal, the bare session's unlinked one
-- created a day earlier (Scenario C's date-window discriminator).
INSERT INTO actions (id, coaching_session_id, goal_id, user_id, body, status, status_changed_at, created_at, updated_at) VALUES
  ('0f000000-0000-4000-a000-000000000001', '0d000000-0000-4000-a000-000000000001', '0e000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002', 'Water the kumquat seedlings weekly.', 'not_started', now(), now(), now()),
  ('0f000000-0000-4000-a000-000000000002', '0d000000-0000-4000-a000-000000000004', NULL, '0b000000-0000-4000-a000-000000000002', 'Order kumquat fertilizer for the new beds.', 'not_started', now(), now() - interval '1 day', now() - interval '1 day'),
  ('0f000000-0000-4000-a000-000000000003', '0d000000-0000-4000-a000-000000000002', '0e000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000004', 'Sample three tamarind paste suppliers.', 'not_started', now(), now(), now()),
  ('0f000000-0000-4000-a000-000000000004', '0d000000-0000-4000-a000-000000000003', NULL, '0b000000-0000-4000-a000-000000000008', 'Press the first yuzu batch.', 'not_started', now(), now(), now());

-- Agreements (one per session — the column is unique).
INSERT INTO agreements (id, coaching_session_id, user_id, body, created_at, updated_at) VALUES
  ('1a000000-0000-4000-a000-000000000001', '0d000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000001', 'We agree to review kumquat progress weekly.', now(), now()),
  ('1a000000-0000-4000-a000-000000000002', '0d000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000003', 'Tamarind sourcing details stay confidential.', now(), now()),
  ('1a000000-0000-4000-a000-000000000003', '0d000000-0000-4000-a000-000000000003', '0b000000-0000-4000-a000-000000000007', 'Yuzu pricing is agreed quarterly.', now(), now());

-- Topics: one live and one soft-deleted kumquat topic in S1 (Scenario E), and
-- a hyphenated `check-in` topic in S1 (Scenario B's punctuated final word).
INSERT INTO coaching_session_topics (id, coaching_session_id, user_id, body, display_order, status, deleted_at, created_at, updated_at) VALUES
  ('1b000000-0000-4000-a000-000000000001', '0d000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002', 'Discuss kumquat grafting techniques.', 1, 'open', NULL,  now(), now()),
  ('1b000000-0000-4000-a000-000000000002', '0d000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002', 'Old kumquat pruning notes.',          2, 'open', now(), now(), now()),
  ('1b000000-0000-4000-a000-000000000003', '0d000000-0000-4000-a000-000000000002', '0b000000-0000-4000-a000-000000000004', 'Tamarind fermentation timing.',       1, 'open', NULL,  now(), now()),
  ('1b000000-0000-4000-a000-000000000004', '0d000000-0000-4000-a000-000000000003', '0b000000-0000-4000-a000-000000000008', 'Yuzu harvest window.',                1, 'open', NULL,  now(), now()),
  ('1b000000-0000-4000-a000-000000000005', '0d000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002', 'Monthly check-in cadence.',           3, 'open', NULL,  now(), now());

-- Transcript suggestions (Scenario M / PR 1b+). Each of S1/S2/SG gets the
-- recording → transcription → segment → analysis chain a suggestion hangs off.
INSERT INTO meeting_recordings (id, coaching_session_id, bot_id, status, created_at, updated_at) VALUES
  ('1c000000-0000-4000-a000-000000000001', '0d000000-0000-4000-a000-000000000001', 'search-bot-s1', 'completed', now(), now()),
  ('1c000000-0000-4000-a000-000000000002', '0d000000-0000-4000-a000-000000000002', 'search-bot-s2', 'completed', now(), now()),
  ('1c000000-0000-4000-a000-000000000003', '0d000000-0000-4000-a000-000000000003', 'search-bot-sg', 'completed', now(), now());

INSERT INTO transcriptions (id, coaching_session_id, meeting_recording_id, external_id, status, created_at, updated_at) VALUES
  ('1d000000-0000-4000-a000-000000000001', '0d000000-0000-4000-a000-000000000001', '1c000000-0000-4000-a000-000000000001', 'search-tx-s1', 'completed', now(), now()),
  ('1d000000-0000-4000-a000-000000000002', '0d000000-0000-4000-a000-000000000002', '1c000000-0000-4000-a000-000000000002', 'search-tx-s2', 'completed', now(), now()),
  ('1d000000-0000-4000-a000-000000000003', '0d000000-0000-4000-a000-000000000003', '1c000000-0000-4000-a000-000000000003', 'search-tx-sg', 'completed', now(), now());

-- The S1 segment says "loquat", which no proposal body does: Scenario M's
-- proof that only the body is searched, never the quote. S1 has five kumquat
-- segments across two speakers, so Scenario I can see the three-per-transcription cap.
INSERT INTO transcript_segments (id, transcription_id, speaker_label, text, start_ms, end_ms, created_at) VALUES
  ('1e000000-0000-4000-a000-000000000001', '1d000000-0000-4000-a000-000000000001', 'Speaker A', 'Before spring I will trim that kumquat hedge, and the loquat too.', 60000, 64000, now()),
  ('1e000000-0000-4000-a000-000000000002', '1d000000-0000-4000-a000-000000000002', 'Speaker A', 'Let us try a few tamarind chutney recipes.',                         60000, 63000, now()),
  ('1e000000-0000-4000-a000-000000000003', '1d000000-0000-4000-a000-000000000003', 'Speaker A', 'We should ship yuzu samples to the buyers.',                         60000, 63000, now()),
  ('1e000000-0000-4000-a000-000000000004', '1d000000-0000-4000-a000-000000000001', 'Speaker B', 'Which kumquat variety did you settle on?',                           65000, 68000, now()),
  ('1e000000-0000-4000-a000-000000000005', '1d000000-0000-4000-a000-000000000001', 'Speaker A', 'The kumquat nursery suggested the round one.',                       69000, 72000, now()),
  ('1e000000-0000-4000-a000-000000000006', '1d000000-0000-4000-a000-000000000001', 'Speaker B', 'Kumquat marmalade could be a good first product.',                   73000, 77000, now()),
  ('1e000000-0000-4000-a000-000000000007', '1d000000-0000-4000-a000-000000000001', 'Speaker A', 'Agreed, kumquat marmalade first, then the kumquat syrup.',           78000, 83000, now());

INSERT INTO transcript_analyses (id, transcription_id, target, status, created_at, updated_at) VALUES
  ('1f000000-0000-4000-a000-000000000001', '1d000000-0000-4000-a000-000000000001', 'action', 'completed', now(), now()),
  ('1f000000-0000-4000-a000-000000000002', '1d000000-0000-4000-a000-000000000002', 'action', 'completed', now(), now()),
  ('1f000000-0000-4000-a000-000000000003', '1d000000-0000-4000-a000-000000000003', 'action', 'completed', now(), now());

-- R1 has one suggestion per lifecycle state; only 001 is searchable. 002 was
-- accepted into the "Water the kumquat seedlings" action, 003 dismissed, and
-- 004 is pending but already carries a created entity, which the review list
-- hides too. Proposals mirror the extractor's stored ActionProposal JSON.
INSERT INTO transcript_suggestions (id, coaching_session_id, transcript_analysis_id, target, proposal, segment_id, quote, status, resolved_by, resolved_at, created_entity_id, created_entity_type, created_at, updated_at)
SELECT v.id::uuid, v.session::uuid, v.analysis::uuid, 'action',
       jsonb_build_object(
         'id', '00000000-0000-0000-0000-000000000000', 'coaching_session_id', v.session,
         'goal_id', NULL, 'user_id', '00000000-0000-0000-0000-000000000000', 'body', v.body,
         'due_by', NULL, 'status', 'NotStarted', 'status_changed_at', '1970-01-01T00:00:00+00:00',
         'created_at', '1970-01-01T00:00:00+00:00', 'updated_at', '1970-01-01T00:00:00+00:00',
         'assignee_ids', '[]'::jsonb, 'due_phrase', NULL),
       v.segment::uuid, v.quote, v.status::transcript_suggestion_status, v.resolved_by::uuid,
       CASE WHEN v.status <> 'pending' THEN now() END, v.created_entity::uuid,
       CASE WHEN v.created_entity IS NOT NULL THEN 'action' END, now(), now()
FROM (VALUES
  ('2a000000-0000-4000-a000-000000000001', '0d000000-0000-4000-a000-000000000001', '1f000000-0000-4000-a000-000000000001', '1e000000-0000-4000-a000-000000000001', 'Trim the kumquat hedge before spring.',        'trim that kumquat hedge, and the loquat too', 'pending',   NULL,                                   NULL),
  ('2a000000-0000-4000-a000-000000000002', '0d000000-0000-4000-a000-000000000001', '1f000000-0000-4000-a000-000000000001', '1e000000-0000-4000-a000-000000000001', 'Accepted kumquat suggestion, now an action.', 'trim that kumquat hedge',                     'accepted',  '0b000000-0000-4000-a000-000000000001', '0f000000-0000-4000-a000-000000000001'),
  ('2a000000-0000-4000-a000-000000000003', '0d000000-0000-4000-a000-000000000001', '1f000000-0000-4000-a000-000000000001', '1e000000-0000-4000-a000-000000000001', 'Dismissed kumquat suggestion.',              'trim that kumquat hedge',                     'dismissed', '0b000000-0000-4000-a000-000000000001', NULL),
  ('2a000000-0000-4000-a000-000000000004', '0d000000-0000-4000-a000-000000000001', '1f000000-0000-4000-a000-000000000001', '1e000000-0000-4000-a000-000000000001', 'Orphaned kumquat suggestion.',               'trim that kumquat hedge',                     'pending',   NULL,                                   '0f000000-0000-4000-a000-000000000002'),
  ('2a000000-0000-4000-a000-000000000005', '0d000000-0000-4000-a000-000000000002', '1f000000-0000-4000-a000-000000000002', '1e000000-0000-4000-a000-000000000002', 'Try three tamarind chutney recipes.',        'a few tamarind chutney recipes',              'pending',   NULL,                                   NULL),
  ('2a000000-0000-4000-a000-000000000006', '0d000000-0000-4000-a000-000000000003', '1f000000-0000-4000-a000-000000000003', '1e000000-0000-4000-a000-000000000003', 'Ship yuzu samples to the buyers.',           'ship yuzu samples to the buyers',             'pending',   NULL,                                   NULL)
) AS v(id, session, analysis, segment, body, quote, status, resolved_by, created_entity);

COMMIT;
SQL
```

### 1.3 Volume fixture (optional — Scenario B's pagination regressions)

Run after 1.2 when executing the cap-vs-cursor and tie-breaker rows of
Scenario B; 1.2's cleanup removes these too (they hang off the fixed session).

```sh
psql postgres://refactor:password@localhost:5432/refactor <<'SQL'
BEGIN;
SET search_path TO refactor_platform;

-- 30+ kumquat actions: one type with more matches than the page size.
INSERT INTO actions (id, coaching_session_id, user_id, body, status, status_changed_at, created_at, updated_at)
SELECT gen_random_uuid(), '0d000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002',
       'Overflow kumquat chore number ' || n, 'not_started', now(), now(), now()
FROM generate_series(1, 30) n;

-- Tie group: identical text (identical scores) across two types.
INSERT INTO actions (id, coaching_session_id, user_id, body, status, status_changed_at, created_at, updated_at)
SELECT gen_random_uuid(), '0d000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002',
       'Identical kumquat tie sentence.', 'not_started', now(), now(), now()
FROM generate_series(1, 6);

INSERT INTO coaching_session_topics (id, coaching_session_id, user_id, body, display_order, status, created_at, updated_at)
SELECT gen_random_uuid(), '0d000000-0000-4000-a000-000000000001', '0b000000-0000-4000-a000-000000000002',
       'Identical kumquat tie sentence.', 10 + n, 'open', now(), now()
FROM generate_series(1, 6) n;

COMMIT;
SQL
```

### 1.4 Fixed ids

The fixture pins every id the scenarios reference:

| Thing | Fixed fixture id |
|---|---|
| Acme / Globex / Initech `organization_id` | `0a000000-0000-4000-a000-00000000000{1,2,3}` |
| R1 / R2 / G1 `coaching_relationship_id` | `0c000000-0000-4000-a000-00000000000{1,2,3}` |
| S1 (R1) / S2 (R2) / SG (G1) / bare SB (R1) `coaching_session_id` | `0d000000-0000-4000-a000-00000000000{1,2,3,4}` |
| R1 / R2 / G1 goal ids | `0e000000-0000-4000-a000-00000000000{1,2,3}` |
| Casey…Quinn `user_id` | `0b000000-0000-4000-a000-000000000001` … `…009` (fixture order) |
| R1 suggestions: pending / accepted / dismissed / pending-with-entity; R2 / G1 pending | `2a000000-0000-4000-a000-00000000000{1,2,3,4}`; `…005` / `…006` |

All example requests below elide the host and auth; append params to
`GET /search` (or use the `search` helper from 1.1).

## 2. Scenario A: response contract and envelope

Logged in as Casey. `GET /search?q=kumquat`.

| Check | Expected |
|---|---|
| HTTP status | 200 (transport), `"status_code": 200` in the body — the `ApiResponse` convention |
| Body shape | `data.query`, `data.limit`, `data.hits[]`, `data.next_cursor` |
| Every hit | has `type`, `id`, `score`, `title` (never empty), `created_at`, `organization_id` |
| Hit ordering | non-increasing `score` |
| Snippets | HTML-escaped text whose only tags are `<mark>…</mark>` around matched terms — check the raw JSON, and confirm the FE renders them as highlights, **not** as injected HTML |
| Forged highlights | edit a matching goal's title to `Kumquat <mark=>forged & a<b` plus `\x02fake\x03` (via SQL `E'…'`), search `q=forged`: only `forged` is wrapped in `<mark>`; `&`/`<` come back as `&amp;`/`&lt;`; `fake` is not highlighted; the FE shows the literal `&` and `<`. Restore the title afterwards |
| Session-anchored hits | carry `coaching_session_id` and `coaching_relationship_id`; action, agreement and transcript-suggestion hits also carry `session_title` (non-empty even where the session's `title` column is NULL); topic hits do not |
| The bare session's action hit | `session_title` is exactly `Coaching session — YYYY-MM-DD` (the session's date) — not empty, not an improvised placeholder |

## 3. Scenario B: keyword semantics (feature requirements)

Still Casey. All against R1 content.

| Request | Expected |
|---|---|
| `q=kumquats` (plural) | same hits as `q=kumquat` — stemming works |
| `q=kumq` (partial final word) | same hits as `q=kumquat` — the final token is prefix-matched for as-you-type |
| `q=kumq ` (same, trailing space) | zero hits — trailing whitespace marks the word finished, prefixing off |
| `q="kumquat harvest"` where only "harvest kumquat" exists | no phrase match (quoted phrases are order-sensitive) |
| `q=kumquat -goal` (word `goal` present in the goal body) | goal hit disappears, others remain |
| `q=kumquat or tamarind` | identical to `q=kumquat` — the `or` arm matches nothing *visible*; see D |
| `q=kumquat or tamarind weekly` (an `or` earlier in the query) | identical to `q=kumquat` — the query keeps its precedence, `kumquat \| (tamarind & weekly)`. A regression splits off the final word and regroups it as `(kumquat \| tamarind) & weekly:*`, returning only the two "weekly" kumquat rows |
| `q=check-in&types=topics` (punctuated final word) | exactly the "Monthly check-in cadence" topic — the word is matched as typed. A regression strips the hyphen into `checkin:*`, which matches neither indexed lexeme (`check-in`, `check`), and returns zero hits |
| `q=` or `q=k` | 400 (min length 2 after trim) |
| `q=` + 300 chars | 200; `data.query` shows the truncated (≤256) string |
| `types=goals,actions` | only those hit types |
| `types=gaols` (typo) | **400** — lexically unknown token |
| `limit=3` | ≤3 hits, `next_cursor` non-null if more exist |
| `limit=5000` | clamped: `data.limit` is 100 |
| follow `next_cursor` until null | no duplicate `(type,id)` pairs across pages, no gaps |
| cap-vs-cursor regression: seed **one type with more matches than `limit`** (e.g. 30+ `kumquat` actions) alongside a handful of higher-scoring hits of other types, then walk all pages with a small `limit` | every seeded row eventually appears exactly once — the dominated type's overflow must not vanish after page 1, and `next_cursor` must not go null while matches remain |
| tie-breaker regression: seed rows with **identical text** (identical bodies produce identical scores), ideally in two different types (e.g. the same sentence in several actions *and* agreements), then walk pages with a `limit` that splits the tie group across a page boundary | each tied row appears exactly once — duplicates mean the continuation predicate re-selects rows from before the cursor; missing rows mean the tie-breakers run backwards |
| tampered/garbage `cursor` | 400 |
| `mode=keyword` | same as omitted |
| `mode=semantic` (before PR 6) | 400 |

## 4. Scenario C: date, user, session, and goal filters

Still Casey. R1 needs content created on at least two distinct dates for this,
plus one `kumquat` action **linked to the R1 goal** and one **unlinked**
(the bare session's action from the prerequisites is already unlinked).

| Request | Expected |
|---|---|
| `created_from=<yesterday>&created_to=<yesterday>&tz=America/New_York` | only rows whose `created_at` falls on that New-York calendar day; the window is inclusive of the whole day |
| `tz=Not/AZone` | 400 with `"error": "invalid_timezone"` |
| `user_id=<Robin>` | only R1 content Robin authored (notes/goals/actions/agreements/topics) or participates in (sessions/transcripts/transcript suggestions) |
| `coaching_relationship_id=<R1>` | identical to the unfiltered search — Casey's scope is exactly R1, so this only proves the filter doesn't drop in-scope content; the discriminating narrowing check runs as Alex in F, and the foreign-id probe as Casey in D |
| `coaching_session_id=<R1 session>` | session-anchored types narrowed to that session's content, plus the session itself; goal hits are unaffected (goals are relationship-anchored — the filter is ignored for them, like `goal_id` for non-linkable types) |
| `organization_id=<Acme>` | unchanged (Casey's scope is already Acme-only) |
| `q=kumquat&types=actions&goal_id=<R1 goal>` | only the linked action; the unlinked one absent; each hit's `goal_id` equals the filter |
| `q=kumquat&types=actions&goal_filter=unlinked` | only the unlinked action (`goal_id` null on every hit) |
| `q=kumquat&types=actions&goal_filter=linked` | only the linked action |
| `q=kumquat&goal_id=<R1 goal>` (no `types`) | sessions/agreements/topics still present (filter ignored for them); actions narrowed to the linked one; goals narrowed to that goal |
| `goal_filter=unlinked&goal_id=<R1 goal>` | 400 — contradictory combination |
| `q=kumquat&types=actions&goal_id=<G1 goal>` (Casey, foreign goal) | 200, zero hits — a foreign `goal_id` must not error or leak |

## 5. Scenario D: regular-user access leaks (the core of this plan)

Everything here runs as **Casey**. Every row's expectation is **200 with zero
matching hits** unless stated otherwise. Any hit, any error status, and any
response-shape difference from an ordinary empty result is a leak.

| Probe | Request | Leak being ruled out |
|---|---|---|
| Same-org, other relationship | `q=tamarind` | R2 content visible to a non-participant |
| Cross-org | `q=yuzu` | cross-organization visibility |
| Restricted types are dropped silently | `q=kumquat&types=users,organizations` | 200, zero hits, **not 403** — role boundary is not confirmed to the caller |
| Filter as a widening device | `q=tamarind&user_id=<Morgan>` | `user_id` must intersect scope, never expand it |
| Foreign org id | `q=yuzu&organization_id=<Globex>` | Robin *is* a Globex member but **Casey is not**; zero hits |
| Foreign session probe | `q=tamarind&coaching_session_id=<R2 session>` | existence of the session is not confirmed (empty result, not 404/403) |
| Foreign relationship probe | `q=tamarind&coaching_relationship_id=<R2>` | existence of the relationship is not confirmed (empty result, not 404/403) — the filter intersects scope, never widens it |
| Snippet leak via `or` | `q=kumquat or tamarind` | hit list identical to plain `q=kumquat`; no snippet contains `tamarind` |
| Timing sanity (coarse) | compare `q=tamarind` vs `q=xyzzynonsense` | both empty; grossly different latency would hint the scoped query still scanned foreign rows — note it if observed |

Then the **multi-org member**: log in as Robin (member of Acme and Globex,
participant only in R1).

| Probe | Expected |
|---|---|
| `q=kumquat` | R1 hits (Robin is a participant) |
| `q=yuzu` | zero hits — org *membership* without relationship *participation* grants nothing |
| `q=kumquat&organization_id=<Globex>` | zero hits — org filter intersects, R1 is in Acme |

## 6. Scenario E: soft-delete and archive exclusions

| Probe | Request (as the broadest user who could see it) | Expected |
|---|---|---|
| Deleted topic | Casey: `q=kumquat&types=topics` | only the **live** topic; the soft-deleted one absent |
| Archived org (PR 3+) | Sam: `q=Initech&types=organizations` | zero hits (`archived_at IS NULL` filter) |

## 7. Scenario F: org admins get no relationship visibility

Logged in as **Alex** (Acme admin, participant in nothing). Search mirrors
direct access (`is_participant_and_member`): the `Admin` role grants no relationship
visibility, so search never surfaces a session Alex would get a 403 opening.

| Probe | Expected |
|---|---|
| `q=kumquat` | **zero hits** — admin of the org, but not a participant of R1 |
| `q=tamarind` | **zero hits** — same for R2 |
| `q=yuzu` | **zero hits** — not even a member of Globex |
| `q=kumquat&types=organizations` | zero hits, silently dropped — organizations remain super-admin-only |

Every empty result is an ordinary 200, indistinguishable from a no-match
search. (Members search, PR 3+, is the membership-based exception — Scenario J
still expects Alex to find Acme members.)

## 8. Scenario G: removal revokes search access

Companion to
[remove_org_member_revokes_access_manual_testing.md](./remove_org_member_revokes_access_manual_testing.md) —
search must honor the same rule: participation without *current* membership
grants nothing.

1. As an Acme admin, remove **Robin** from Acme (`DELETE
   /organizations/{acme}/users/{robin}/role`).
2. As Robin (existing session cookie): `GET /search?q=kumquat`.

| Check | Expected |
|---|---|
| Hits | **zero** — Robin was a participant of R1, but is no longer an Acme member |
| Response | ordinary empty 200, indistinguishable from a no-match search |
| As Casey afterward | `q=kumquat` still returns the full R1 set — the data survived |

Re-add Robin and confirm `q=kumquat` returns hits again.

## 9. Scenario H: super-admin tier

Logged in as **Sam**.

| Probe | Expected |
|---|---|
| `q=kumquat`, `q=tamarind`, `q=yuzu` | all return their full hit sets |
| `q=kumquat&coaching_relationship_id=<R1>` | full R1 hit set; `q=tamarind&coaching_relationship_id=<R1>` → zero hits — Sam sees every relationship, so this is the discriminating narrowing check for the relationship filter (Scenario C's version is degenerate) |
| `q=<org name>&types=organizations` (PR 3+) | active organizations only |
| Sanity | Sam's hits for `q=kumquat` are a superset of Casey's, and each individual hit is identical in shape/fields to what a participant sees |

## 10. Scenario I: transcripts (PR 2+)

The 1.2 fixture seeds S1's transcript with `kumquat` in five segments across
two speakers, and `tamarind` in an R2 transcript.

| Check | Expected |
|---|---|
| Casey: `q=kumquat&types=transcripts` | exactly **3** hits, all with S1's `transcription_id` (five segments match; a transcription contributes at most three), each with `start_ms`, `end_ms`, `speaker_label`, and `updated_at` null |
| Grouping | the three hits share one `score` (the transcription's best segment), and `…007`, which says kumquat twice, is among them |
| Title and snippet | every hit's `title` is the session's title, `Planning the harvest kumquat review`, with no prefix (the client labels the hit from `type`); `snippet` marks `kumquat` |
| Casey: `q=loquat&types=transcripts` | one hit, segment `…001` — the same word Scenario M proves is *not* found through suggestions |
| Casey: `q=kumquat&types=transcripts&limit=2`, then follow `next_cursor` | 2 hits then 1, no repeats, then `next_cursor` null |
| Casey: `q=kumquat&types=transcripts&user_id=<Jordan>` | zero hits — `user_id` means session participant, and Jordan is in neither of Casey's sessions |
| Deep link | opening the session at `start_ms` lands playback at the matched utterance |
| Casey: `q=tamarind&types=transcripts` | zero hits — transcripts are the richest corpus and the most damaging leak |
| Alex: `q=kumquat&types=transcripts` | zero hits — the Admin role grants no relationship visibility (Scenario F) |

**Index use.** The searcher matches the stored `tsv` column, never a
`to_tsvector(...)` expression. On a production-sized table this must be a
bitmap scan of `idx_transcript_segments_tsv`; on the fixture's handful of rows
the planner may prefer a sequential scan, which is fine:

```sql
EXPLAIN SELECT id FROM refactor_platform.transcript_segments
  WHERE tsv @@ websearch_to_tsquery('english', 'kumquat');
```

## 11. Scenario J: members and organizations search (PR 3+)

People and organizations are matched by name prefix (`LOWER(field) LIKE LOWER('term%')`), not
full text: each word of `q` must start a word of the full name, display name or email
(for organizations, the name or slug). A word starts after a space, hyphen or apostrophe,
but not after `.` or `@`, and in an email only before the `@`, so an email's domain never
matches (`corp` does not find `jane@acme-corp.com`). An email that starts with the whole
query also matches, so an address typed past its `@` is found. `or` between words separates
alternatives and a `-word` exclusion is ignored; inside quotes both are ordinary words
(`"jane or bob"` requires all three). They score by tier, which normally lists them above
content (a one-word query ranks content at about `0.1` at most; text repeating every word
of a longer query many times can score higher than the prefix tiers):
`1.0` exact name, display name or email; `0.95` the name starts with the whole query;
`0.9` every word starts a word of a name; `0.85` a word matched only the email. Neither
type carries a snippet, and neither carries `organization_id`: a user hit has
`organization_ids`, and an organization hit is the organization.

| Probe | Expected |
|---|---|
| Casey: `q=morgan&types=users` | zero hits, silently dropped (Casey administers nothing) |
| Alex: `q=morgan&types=users` | Morgan, `score` `1.0` (the seeded display name is the first name) |
| Alex: `q=pat&types=users` | zero hits — Pat is in Globex only |
| Alex: `q=quinn` (no `types`) | Quinn found — membership, not participation, is the criterion; Alex's empty relationship set does not empty the page |
| Alex: `q=robin&types=users` | Robin, `organization_ids` exactly `[Acme]` — the Globex membership must not leak |
| Alex: `q=robin&types=users&organization_id=<Globex>` | zero hits — the filter narrows Alex's scope to organizations Alex administers, so Robin's Globex membership stays hidden |
| Sam: `q=robin&types=users` | Robin, `organization_ids` `[Acme, Globex]` (sorted by id) |
| Alex: `q=leak jor&types=users` | Jordan only, `0.9`: each word starts a word of "Jordan Leaktarget", but the name doesn't start with the whole query |
| Alex: `q=quinn&coaching_session_id=<S1>` (no `types`), then `q=quinn&types=users&coaching_relationship_id=<R1>` | zero hits both times — a session, relationship, goal, creator or status filter drops people and organizations, which it cannot narrow |
| Sam: `q=acme&types=organizations`, then Alex: `q=test&types=users` | Search Acme is among the hits (`acme` starts a word of its name and of its slug `search-acme`; the seed data has other Acme organizations); zero people — `test` is only in the personas' email domain, which starts no word |
| Alex: `q=morgan or quinn&types=users`, then `q=morgan -leaktarget&types=users` | Morgan and Quinn, each `score` `1.0`; then Morgan alone, still `1.0` — the exclusion is ignored, not turned into a required word |
| Alex: `q=search&types=organizations` | zero hits — organizations are super admin only |
| Sam: `q=search&types=organizations` | Search Acme and Search Globex (`0.95`), never Search Initech (archived) |
| Sam: `q=search-acme&types=organizations` | Search Acme, `score` `1.0` (exact slug) |
| Sam: `q=50%&types=users` | zero hits — `%` and `_` match literally, never as wildcards |

## 12. Scenario K: MCP `search` tool parity (PR 4+)

The MCP tool calls the same domain function, so the leak surface should be
identical — verify it is, because the identity arrives via PAT instead of a
cookie.

Using Casey's PAT against `POST /mcp` (`search` tool):

| Probe | Expected |
|---|---|
| `keyword: "kumquat"` | R1 hits; no `score` field, no `<mark>` markers, each session-anchored hit carries a `session_url` |
| A matching row whose text contains `&` or `<` | its snippet shows the literal `&` / `<`, never `&amp;` / `&lt;` |
| `keyword: "tamarind"` | zero hits |
| `types: ["users"]` | dropped/absent — users and organizations are not MCP-searchable in MVP |
| limit | default 10, values above 25 clamped |
| Robin's PAT after the Scenario G removal | `kumquat` → zero hits — PAT identity honors membership revocation too |

## 13. Scenario L: semantic recall under selective scope (PR 6+)

Leak testing asks "does search return what it must not"; this scenario asks
the opposite — **does semantic search still return what it must**. An HNSW
scan finds the approximate nearest neighbors of the *whole* index and the
visibility scope is applied to those candidates afterward, so a regular
user's tiny visible slice can be filtered out entirely: an empty result
despite visible matches. The failure only manifests at scale, which is why
it gets a manual scenario against a realistically-sized corpus and not just
the automated fixture.

Additional seeding on top of the prerequisites:

- Bulk-seed a **large invisible corpus** relative to Casey: several thousand
  chunks' worth of content across R2 and G1 (long transcripts and notes are
  the cheapest way to get volume).
- Seed a handful of R1 items that are **semantically related to a probe
  phrase without sharing its keywords** — e.g. content about "postponing the
  quarterly review because of scheduling conflicts", probed with
  `q=meeting delayed due to calendar clash`. Keyword overlap would let FTS
  mask a semantic miss, so verify first that `mode=keyword` with the probe
  phrase returns **zero** hits for it.
- Make one of those R1 items a **long note** — several chunks' worth of
  content, all on the probe topic — so chunk-to-entity collapse is
  exercised by the same probe.

| Check | Expected |
|---|---|
| Casey: probe phrase, `mode=semantic` | the seeded R1 items appear — a **false empty is the failure** this scenario exists to catch |
| Casey: same query, `mode=hybrid` | the R1 items appear (the semantic arm contributes them) |
| Sam: same query, `mode=semantic` | a superset of Casey's hits — confirms the content is findable at all, isolating recall from relevance |
| The long multi-chunk note, `mode=semantic` and `mode=hybrid` | appears **exactly once** — the failure signature is the same note repeated with adjacent, near-identical snippets; in hybrid, duplicates also crowding out other entities on page 1 means collapse is running *after* fusion instead of before |
| Scenario D probes re-run with `mode=semantic` and `mode=hybrid` | all still zero hits — the recall mitigation (iterative scans / exact-scan fallback) must widen the *candidate walk*, never the *visibility scope* |
| Delete (or soft-delete) one of the seeded R1 items, re-run the probe in `mode=semantic` | the item is gone **immediately** — chunk removal is transactional with the source delete, so there is no async lag window; a hit here means its chunks linger in `search_chunks` (Scenario E's leak framing, extended to the projection) |
| Latency sanity | Casey's scoped semantic query completes in interactive time — if the exact-scan fallback engaged, it should be fast at tier-1 corpus sizes |
| Same semantic query twice, back-to-back | the second call is noticeably faster (query-embedding cache hit); roughly equal latency means the cache isn't wired |
| Same query, `mode=hybrid` vs `mode=semantic` | latencies roughly equal — the embed call dominates both; hybrid landing near semantic-plus-keyword *summed* suggests the arms run sequentially instead of in parallel |
| Simulated provider outage (if feasible): a query embedded moments earlier, then a novel query | the recent query may still succeed from the embedding cache — that is legitimate, not a fail-loud violation; the **novel** query must return the 502-style upstream error, never keyword results labeled as semantic |

## 14. Scenario M: transcript suggestions (PR 1b+)

AI-suggested actions are searchable only while **pending**: dismissed ones
were rejected, and accepted ones are found as the actions they became. The
1.2 fixture gives R1 one suggestion in each lifecycle state, and R2 and G1 a
pending one each. Run the read checks first. The lifecycle rows change state,
and accept cannot be undone, so rerun 1.2 to reset afterwards.

Logged in as Casey unless stated. `T=types=transcript_suggestions`.

| Check | Request | Expected |
|---|---|---|
| Only pending rows match | `q=kumquat&$T` | exactly one hit, `2a…001`. Accepted `…002`, dismissed `…003` and pending-with-entity `…004` are all absent |
| Hit shape | same | `type` is `transcript_suggestion`, `target` is `action`; `coaching_session_id` S1, `coaching_relationship_id` R1, `session_date`, `session_title` `Planning the harvest kumquat review`; `title` is the proposal body; snippet marks `kumquat`; **no** `status` field |
| Body only, never the quote | `q=loquat&$T` | zero hits. `loquat` is only in the quote and the source segment |
| Prefix as-you-type | `q=hed&$T` | `…001` (from `hedge`) |
| Session filter | `q=kumquat&$T&coaching_session_id=<S1>` / `=<SB>` | `…001` / zero hits |
| `user_id` means participant | `q=kumquat&$T&user_id=<Robin>` / `=<Jordan>` | `…001` (Robin is R1's coachee, though the suggestion has no author) / zero hits |
| `status` is ignored | `q=kumquat&$T&status=Completed` | still `…001`. Action status is not a suggestion filter (the param takes the enum's PascalCase values) |
| In the default type set | `q=kumquat` (no `types`) | includes the `transcript_suggestion` hit next to the other types |
| Cursor | `q=kumquat&limit=1`, walk `next_cursor` to the end | the suggestion hit appears exactly once; a cursor issued on it decodes on the next page |
| Same-org leak | `q=tamarind&$T` | zero hits (R2's pending suggestion) |
| Cross-org leak | `q=yuzu&$T` | zero hits (G1's) |
| Admin has no relationship visibility | Alex: `q=kumquat&$T` | zero hits (Scenario F) |
| Super admin | Sam: `q=kumquat&$T`, `q=tamarind&$T`, `q=yuzu&$T` | one pending hit each, never `…002`–`…004` |
| Removal revokes | Robin after the Scenario G removal: `q=kumquat&$T` | zero hits |

**Lifecycle**, as Casey, against `…001` in S1
(`POST /coaching_sessions/<S1>/transcript_suggestions/2a000000-0000-4000-a000-000000000001/<verb>`):

| Step | Then search | Expected |
|---|---|---|
| `dismiss` | `q=hedge&$T` | zero hits, immediately |
| `restore` | `q=hedge&$T` | `…001` is back, immediately |
| `accept` (no body) | `q=hedge&$T`, then `q=hedge&types=actions` | zero suggestion hits; one new action hit, `Trim the kumquat hedge before spring.` |

**Index use under a generic plan.** On the fixture's handful of rows, the
planner prefers the existing `(coaching_session_id, target, status)` btree
whatever the predicate looks like, so this check adds 20k throwaway pending
rows in a transaction and rolls them back:

```sql
BEGIN;
SET search_path TO refactor_platform;
INSERT INTO transcript_suggestions (coaching_session_id, transcript_analysis_id, target, proposal, segment_id, quote, status)
SELECT '0d000000-0000-4000-a000-000000000001', '1f000000-0000-4000-a000-000000000001', 'action',
       jsonb_build_object('body', 'Volume filler suggestion number ' || n), '1e000000-0000-4000-a000-000000000001', 'filler', 'pending'
FROM generate_series(1, 20000) n;
ANALYZE transcript_suggestions;
SET LOCAL plan_cache_mode = force_generic_plan;
PREPARE lit(text) AS SELECT id FROM transcript_suggestions
  WHERE to_tsvector('english', coalesce(proposal ->> 'body', '')) @@ websearch_to_tsquery('english', $1)
    AND status = 'pending' AND created_entity_id IS NULL;
EXPLAIN EXECUTE lit('kumquat');
PREPARE bound(text, transcript_suggestion_status) AS SELECT id FROM transcript_suggestions
  WHERE to_tsvector('english', coalesce(proposal ->> 'body', '')) @@ websearch_to_tsquery('english', $1)
    AND status = $2 AND created_entity_id IS NULL;
EXPLAIN EXECUTE bound('kumquat', 'pending');
ROLLBACK;
```

| Plan | Expected |
|---|---|
| `lit` (the searcher's literal predicate) | `Bitmap Index Scan on idx_transcript_suggestions_pending_fts` |
| `bound` (the predicate as a parameter) | no `idx_transcript_suggestions_pending_fts`; it falls back to the status btree and filters every pending row through `to_tsvector`. This is the regression the literal predicate prevents |

## 15. Notes caveat (until PR 5)

Notes are **not searched at all** before PR 5: note content lives only in
Tiptap (the backend never reads it back), so there is no note corpus to
index yet. Until the `docs-collab-server` projection lands:

| Check | Expected |
|---|---|
| `types=notes` alone | 200, zero hits — `notes` is a known token, never a 400 |
| `q=kumquat` (any types) | **no** hit of `"type": "note"` anywhere |
| Text typed into an R1 note in the collaborative editor | never matches |

Any `note`-typed hit before PR 5 means a searcher is reading the legacy
`notes` table — pre-Tiptap stale data that must not surface. Once PR 5
lands, re-run the leak scenarios (D, F, G, H) with note content included:
a hit on another relationship's note content is a leak like any other.

## 16. Failure triage

| Symptom | Likely cause |
|---|---|
| Foreign sentinel returns hits | the resolved visible-relationship id set is wrong, or a searcher isn't applying the `= ANY($visible_relationship_ids)` bind — treat as a release blocker |
| 403 instead of silent drop | type gating implemented at the wrong layer (middleware/handler instead of searcher selection) |
| Hits but empty/garbled snippets | `ts_headline` running over a different expression than the index/query |
| Correct hits but sequential-scan slowness | query expression drifted from the index expression (see the shared-constants rule in the implementation plan) |
| Soft-deleted topic or archived org appears | searcher missing its `deleted_at`/`archived_at` predicate |
| Accepted, dismissed or pending-with-entity suggestion appears | the suggestion searcher lost part of its pending predicate (`status = 'pending' AND created_entity_id IS NULL`) |
| Suggestion search correct but sequential-scan slow at volume | the pending predicate was turned into a bound parameter; a generic plan can no longer prove it matches the partial index (Scenario M's `EXPLAIN` check) |
| Semantic search empty for a tier-1 user but fine for a super admin | HNSW post-filter recall — check `hnsw.iterative_scan` is enabled and the scoped exact-scan threshold (see the ANN recall bullet in the implementation plan) |
| Same note or session appears several times in semantic/hybrid results | chunk-to-entity collapse missing, or running after fusion instead of within each retrieval arm (see the collapse bullet in the implementation plan) |
| Repeated queries return garbage relevance right after an embedding-model swap, novel queries are fine | embedding cache key is missing `embedding_model` — cached old-model vectors are being compared against the new-model index |
| Hybrid latency ≈ semantic + keyword latencies summed | the hybrid arms run sequentially — the keyword retrieval should fire in parallel with the embedding call (see the latency-budget bullet in the implementation plan) |
| As-you-type feels dead — zero hits until a word is fully typed | final-token prefix matching missing, or the server trims the query before inspecting the raw tail for the trailing-whitespace opt-out |
