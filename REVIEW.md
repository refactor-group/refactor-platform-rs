# Review Instructions

What to weigh when reviewing a change to this repository. Conventions live in `AGENTS.md` and `.claude/coding-standards.md`; this file does not repeat them.

## What failure looks like here

This backend holds private coaching notes, transcripts, and goals. In order of cost:

1. **The wrong user reads or writes.** A route with no `*_access` extractor, an extractor that loads a different resource than the handler acts on, or a query not scoped to the caller's relationship or organization. Check by route, not by diff: for every route added or changed in `web/src/router.rs`, name the check that guards it. A route with no check is a finding even when nothing in the diff looks wrong.
2. **Data is corrupted or stranded.** A migration that fails as the `refactor` user (a `create_type()` with no `ALTER TYPE ... OWNER TO refactor`), a migration whose `down` does not undo its `up`, several writes that must succeed together outside a transaction, or a query whose correctness depends on which rows it selects but is covered only by `MockDatabase` tests.
3. **Something is sent that cannot be unsent.** Emails, calendar invites, and recording bots reach real people. Look for a wrong recipient, a duplicate send on retry, or a send that happens before the write it announces has committed.
4. **It works locally and fails deployed.** A new env var missing from any passthrough layer listed in `.claude/CLAUDE.md`, or a `reqwest` client not built from `tls::http_client_builder()`.
5. **The API contract changes silently.** A changed request or response shape, enum casing, or status code with no matching `utoipa` annotation and no mention in the PR description. The consumer is a separate repository and will not fail this repo's CI.
6. **A change happens and connected clients never hear of it.** Other writes to the same entity publish a `DomainEvent` and this one does not. Look hardest at writes that happen as a side effect: auto-linking, webhooks, background jobs. An event whose recipients are not derived from who may read the entity belongs under failure 1.
7. **Suggestion behavior changes with no new baseline.** A change to `actions_prompt.md`, the model, or the verification or due-date code under `domain/src/transcript_suggestion/` needs the eval rerun and an updated `baseline.json` in the same PR. Its absence is the finding.
8. **It is slow at real size.** A query per row inside a loop where one batched query would do, a list read with no bound, or a pooled connection held across a call to an external service. Name the loop and what makes it grow.
9. **Time is computed in the wrong zone.** Recurrence expansion, reminders, and due dates that mix a user's wall-clock time with UTC, or that break across a DST transition or on days 29 to 31. A change to date math with no test that crosses a DST boundary is a finding.
10. **A handler is not safe to run twice.** Webhooks are redelivered and jobs are retried. A second run must not create a second row, send a second email, or dispatch a second bot.

## Evidence

- Every finding cites `file:line` and a concrete scenario: this input or state produces this wrong result. No scenario, no finding. The exceptions are a `Design` finding (below), which cites the existing code the change should have followed or reused, and the two Important kinds the dry-check skill names, which cite the home and every caller that bypasses it.
- On a bug fix, confirm the change addresses the root cause and that a test fails without it.
- Compare the diff against the PR's stated intent. Code that is correct but does something the description does not mention is a finding.

## Checks that reach past the diff

Each is an Important finding when it comes with a scenario.

- **Every place that needs it.** When a change adds a guard, an error mapping, an event, or an audit record to some of the places that need it (the writes that name one entity, the routes that load it, the handlers of one webhook), list those places from the code, not from the diff, and name each one it missed.
- **Record what the write did, not what was planned.** An audit row, event, or email built from rows read before the write, instead of from what the write reports (`RETURNING`, rows affected), contradicts the data when a concurrent change lands in between.
- **Fail closed.** A check that refuses only on the error it expects and treats any other result as a pass lets a transient failure through. A safety check refuses on every error.
- **Document every value.** A response field described in `utoipa` without the values it can take, or a value that is fixed for one resource without saying so, leaves the consumer guessing.

## Design: fit, reuse, and shape

Past failure, judge whether the new code belongs. A `Design` finding needs no failing scenario; it needs a pointer to existing code at `file:line` that the change should have followed or reused. No pointer, no finding.

1. **Fit.** Find the closest exemplar for each layer the change touches (listed in `.claude/coding-standards.md`) and compare layout, naming, error routing, and test style. A new pattern where an existing one serves is a finding; name the existing one.
2. **Reuse.** Before accepting a new helper, type, extractor, or error variant, search the workspace for one that already does the job. Name it.
3. **Repetition.** Logic that appears twice in the diff, or once in the diff and once elsewhere, differing only by a type, a field, or a function name. Suggest the smallest shared form: a function first, then a generic or trait, a macro last. Flag the pattern once and list every instance. Two shapes are easy to miss because the code around them differs. A decision made at several call sites, such as which status a caller gets or which error a failure becomes, belongs in one function they share. Cleanup repeated in error branches, such as releasing a resource and then mapping the error, belongs in a helper that owns the resource. Tests count too: the same fixed arguments at many call sites call for a local helper.
4. **Shape.** Prefer expressions to statements. A `for` loop feeding a `mut` accumulator, a `let mut` that a combinator, `let-else`, or `matches!` would remove, or an `if let` ladder that `?` would flatten. The chain must still read like a sentence; when it does not, the loop stands and is not a finding.
5. **Weight.** Wrappers that only forward a call, one-use bindings, needless clones and annotations, dead code, comments that restate the code. Smaller counts only when it is no harder to read.

Rank Design findings by how much code they remove. Never raise one that `cargo fmt` or `cargo clippy` already enforces, and never trade a correctness or authorization check for brevity.

`.claude/skills/dry-check/SKILL.md` is the search for Reuse and Repetition. Two of its findings are Important and need no other scenario: a second path for security logic, and a step that one of several parallel flows skips.

## Severity

- **Important**: one of the failures above, or a correctness bug. Blocks merge until fixed or answered with a reason.
- **Nit**: at most three per review. Skip anything `cargo fmt` or `cargo clippy` already enforces.
- **Design**: a fit, reuse, repetition, shape, or weight finding. Reuse and repetition findings block merge like Important ones, until fixed or answered with a reason, and every one is reported. Fit, shape and weight never block; at most three of those per review, counted apart from nits.
- **Pre-existing**: not introduced by this change. Report once, never blocking.

## Skip

- `Cargo.lock`
- `docs/release-notes/`, `docs/implementation-plans/`
- The contents of `domain/src/transcript_suggestion/eval/fixtures/baseline.json` (whether it was updated still matters, see failure 7)

## Summary

Open with a count: "2 important, 1 design, 1 nit." When there is nothing to fix, say "Nothing to fix." and stop. Don't add a note on what the review didn't run or check, such as tests, builds, or behavior against a live Postgres or the frontend, and don't call the description's test results the author's: CI builds and tests every PR in its own workflow (`build-test-push.yml`).

## Rounds

- After the first pass, review only the new diff.
- Flag a kind of bug once and list every instance, so one fix round covers all of them.
- Never repeat a finding that was fixed or answered.
- After three rounds with an Important finding on one PR, ask the author once to reconsider the approach, and keep reviewing new diffs.
