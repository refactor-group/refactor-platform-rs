# `domain::test_utils`

Support code shared by `domain`'s tests: harnesses, fakes and fixtures. It compiles only
under `cfg(test)` or the `test-sqlite` feature, which `web` enables as a dev-dependency
feature only, so none of it reaches the production binary.

This directory holds what several tests share, not the tests themselves. A test lives beside
the code it covers: mock tests in that module's `tests` module or `<module>_tests.rs`, SQLite
tests in `<module>_sqlite_tests.rs`. Living inside the crate is what lets them reach private
items, which `domain/tests/` could not.

| Module | Compiled when | Provides | For |
|---|---|---|---|
| `audit_event` | `domain`'s tests, or `test-sqlite` | `MemoryRecorder` (an audit `Recorder` that keeps events in memory), `stored_event` (an audit event as the append's insert returns it, for mocks) | tests of code that records audit events |
| `coaching_session_move_request` | `domain`'s tests | `pending` (a pending move request of a session, with no notes) | tests that build a move request without a database |
| `coaching_session_cancellation` | `domain`'s tests, or `test-sqlite` | `coach_cancelled` (the unseen notice of a relationship's coach cancelling a one-off session a month ahead) | tests that build a cancellation notice without a database |
| `coaching_session_request` | `domain`'s tests, or `test-sqlite` | `pending` (a relationship's coachee's pending session request a month ahead, with no notes) | tests that build a session request without a database |
| `config` | `domain`'s tests | `composing` (a config that composes emails and has no provider), `composing_with` (that config plus extra flags), `tiptap` (a Tiptap stand-in accepting every document call, and that config pointed at it), `pointing_at_tiptap` and `pointing_at_tiptap_with` (a config with only a Tiptap URL, plus extra flags), `COMPOSING` (the flag that lets a config compose), `sending_to` (a config sending email and reaching Tiptap at one URL), `pointing_at_tiptap_and_meet` (Tiptap and Google Meet at one URL, with `ENCRYPTION_KEY`) | tests that compose or enqueue an email, or create a session |
| `email_composition` | `domain`'s tests | `brand`, `parties`, a sample of each composed email, `every_email`, `copy` (an email's subject, preheader and text, for a snapshot), `bodies`, `shows_a_note` (whether an email's HTML and text each show a note from Alex), `DASHBOARD_URL` (the sample dashboard link a session request's emails open) | composed-email snapshots and layout tests, previews |
| `email_outbox` | `domain`'s tests | `outgoing_email` (a rendered email told apart by its subject), `relationship_emails` / `only_relationship_email` (the recipient and HTML of each outbox row of one kind in a relationship's conversation) | email outbox tests |
| `events` | `domain`'s tests | `recording_publisher` (an event publisher that keeps every event it is handed), `sessions_changed` (the `CoachingSessionsChanged` events it kept) | tests of code that publishes a `DomainEvent` |
| `jobs` | `domain`'s tests | `job_context`, `job_context_with` (a job context over a database), `pending_reschedule_tick` (one tick of the pending reschedule sweep and what it handled) | background job tests |
| `mock` | `domain`'s tests with the `mock` feature | `both_participants_are_members`, `exec_ok` (a one-row write's result), `coaching_relationship` (a coaching relationship of new ids), `organization` (an organization named Acme), `statements` (the SQL a mock database ran, in order), `assert_in_order` (fails unless the SQL holds given needles in a given order, each after the one before), `values_of` (the bound values of the first statement with a given start), `OUTBOX_WRITE` (the start of every outbox write), `NOTICE_WRITE` (the start of every cancellation notice write), `is_membership_check` (whether a statement selects from `user_roles`), `no_pending_move_requests` (a move finding no pending request) | mock database tests (the default) |
| `model` | `domain`'s tests | `session_in` (a scheduled session of a relationship, starting now), `counted` (a rule of a given number of sessions at a frequency), `weekly` (a weekly one), `on` (one on given weekdays) | tests that build a model without a database |
| `proof` | `domain`'s tests | `coach_permit` (a `SchedulingPermit` with no database), `coachee_permit` (an `AskPermit` with no database, with `mock`), `member` (a participant holding a role in the relationship's organization) | tests of the `with_permit` functions, `ensure_permits` and the request asks |
| `recording_bot` | `domain`'s tests | `ReportingBot` (a recording bot provider that answers each bot's lookup with a set `Report`), `report` | tests of settling recordings from the provider |
| `request` | `domain`'s tests | `ended` (every status a request can end in), `SETTLE` (the coach notice tests' settle wait), `PAST_THE_SETTLE` (a request made this long ago is owed its email), `pending` (a request that must be pending, as a `Pending`), generic over the request type: `due` and `due_at` (the requests whose coach is owed an email), `sweep` and `sweep_with` (one tick of the pending reschedule sweep), `notify` (a coach notice as the sweep writes it), `requested_kind` and `requested_emails` (the email asking the coach), `assert_not_emailed` (a coach neither emailed nor recorded emailed), `Scene` (one relationship's requests of one table, as each table's tests arrange them) and the coach notice and decline test bodies both tables run against their own `Scene` | tests of either request table |
| `sqlite` | `domain`'s tests, or `test-sqlite` | `database`, `mirrored_database` (with the migrations' column defaults and unique indexes), `within_time_limit`, `member_of` (a non-SuperAdmin's `Visibility`), `minute` and `a_month_ahead` (fixed and future instants), `seed_user`, `seed_organization`, `seed_coaching_session`, `relationship_of` (a session's relationship row), `seed_action`, `ActionSeed` (an action row to change before inserting: due date, status, creation time), `seed_agreement`, `seed_topic`, `seed_lapsed_membership`, `foreign_key_violation` (with `mock`), `Params` and `set` (edit params from a raw update map), `refusal` (a refused request's status and details), `refusal_reason` (its status and `details.reason`), `assert_coach_busy` (fails unless a result is the 409 `coach_busy` refusal), `assert_organization_archived` (fails unless a result is the archived-organization refusal) | SQLite tier tests |
| `sqlite::fixture` | as `sqlite` | `seed_fixture` (the access matrix's fixture), the per-test seeders and mutators (among them `request_session`, and `change_request`, `set_request_column`, `age_request` and `set_requested_start`, generic over the request table, for request rows with no checks; `remove_requester_roles_on_decline`, a trigger that removes a requester's roles as their request is declined), `delete_leaving_orphans` (a row deleted with foreign keys paused, so the rows naming it stay), `seed_members_session_starting_in` (a session in a new relationship of two new members) and `seed_coachees_session_starting_in` (the same for a given coachee), `move_session_into_the_past` (a session moved a year back), `permit` (a stored member's permit under any rule), `member_relationship` (a relationship whose two people both hold a role in its organization), `mirror_migration_defaults` (in `sqlite`) | `web`'s SQLite route tests (`web/src/test_utils/sqlite.rs`) |
| `sqlite::read_back` | as `sqlite` | reads of the stored rows, for asserting what a request left in the database, `verified_audit_trail`, `relationship_cancellations` (a relationship's cancellation notices, oldest first) and `user` (a user with its roles, as the signed-in user is loaded) among them | `web`'s SQLite route tests |

## Which kind of test

Write a **mock test** by default: control flow, call order, statement order inside a
transaction, error mapping.

Write a **SQLite tier test** when correctness depends on which rows a query selects or what
a write leaves in the table. The mock never executes SQL, so it cannot see either. When to
choose it, what it cannot prove and how to write one:
`docs/test-plans/sqlite_integration_testing.md`.

## Running them

- Mock tests: `cargo test -p entity_api -p domain -p web --features "domain/mock,web/mock"`
- SQLite tier alone: `cargo test -p domain sqlite_tests` (it also runs in plain `cargo test`)
