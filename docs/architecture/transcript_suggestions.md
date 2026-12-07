# Transcript Suggestions Architecture

When a session transcript completes, the backend asks a language model which actions the two participants (a coach and coachee, or two colleagues) committed to, and shows the answers as suggestions they review. Nothing becomes an Action until one of them accepts it, and a reviewer may accept a suggestion as an Agreement instead. Only suggested Actions exist today; the design leaves room for other targets such as agreements and topics.

The work runs as a periodic sweep (see [background_jobs.md](background_jobs.md) for why), and it is off unless `ASSEMBLY_AI_API_KEY` is set. The key is trimmed when the config loads; one that still holds characters an HTTP header cannot carry logs a warning and reads as unset, so transcript completion, the scan status and the sweep always agree on whether suggestions are on.

## Flow

```mermaid
flowchart TD
    C["Transcript completes\n(domain::transcription)"] -->|"same transaction as the segments,\nonly when ASSEMBLY_AI_API_KEY is set"| P[("transcript_analyses\nstatus = pending")]
    P --> S["transcript-suggestions sweep\n(every 30s)"]
    S -->|"conditional UPDATE claims one row\nstatus = processing, attempts + 1"| K["Build the prompt\n(transcript, 60-day calendar,\nexisting session actions)"]
    K --> G["AssemblyAI LLM Gateway\n(strict JSON schema answer)"]
    G --> V["Verify each item\n(segment, quote, assignees,\ndates, duplicates)"]
    V -->|"one transaction:\ncomplete the claim + insert rows"| T[("transcript_suggestions\nstatus = pending")]
    T --> E["SSE: transcript_suggestions_changed"]
    G -.->|"error"| R{"Retry or fail"}
    R -.->|"release_for_retry"| P
    R -.->|"fail"| F[("status = failed")]
```

1. **Completion.** `persist_completion_with` stores the segments, marks the transcription completed, and inserts a pending analysis for each target, all in one transaction. A completed transcript therefore never lacks its analysis, and an analysis never exists for a transcript that did not complete. Transcripts that complete while no key is configured are never analyzed.
2. **Claim.** The sweep (`domain/src/jobs/transcript_suggestions.rs`) finds up to 5 claimable analyses, oldest first, and claims each with a single conditional `UPDATE`.
3. **Prompt.** `transcript_suggestion::prompt` renders the coach and coachee names, the session date, the next session date, a 60-day calendar, the session's existing actions (as `a1..aN`) and the transcript lines (as `s1..sN`, each with a timestamp and a coach, coachee or raw speaker label). The model refers to lines and actions by these short refs, never by id. The instructions are in `actions_prompt.md`.

   When the relationship kind's `names_people_in_prompt` rule holds (colleagues), the seats are arbitrary, so the prompt names the two people instead. The header is one line, `Colleagues: <A>, <B>` (coach seat first), and a line spoken by either person is labelled with that person's name; any other line keeps its raw label. The names are the preferred names, or the full names when the preferred names match, or the preferred names numbered `(1)` and `(2)` when those match too. The system prompt is `actions_prompt.md` with six passages that mention the coach and coachee rewritten to name the two people (`COLLEAGUE_PASSAGES` in `actions.rs`); a coaching session gets the file unchanged.
4. **Model call.** `gateway::assembly_ai::llm_gateway` posts to `{base_url}/chat/completions` with a strict `json_schema` response format, a 10 second connect timeout and a 180 second request timeout. The model defaults to `claude-sonnet-4-6`.
5. **Verification.** See [Verification](#verification).
6. **Store.** One transaction completes the claim (recording model and token counts) and inserts the suggestion rows. Token cost is recorded afterwards when a pricing row exists.
7. **Notify.** When an analysis ends, completed (with or without suggestions) or failed for good, `DomainEvent::TranscriptSuggestionsChanged` goes to the session's coach and coachee, so an open page refetches its suggestions and scan state. `extract::run` sends it for every completed run, including one with no suggestions or no transcript lines; the sweep sends it only when it fails an analysis for good, which a run cannot know. Delivery is ephemeral like every SSE event, so the page also re-reads a running scan's state on a timer. Durable work owed after a completed scan, such as the suggested actions email, is recorded in the store transaction and run later; see [Effects](#effects).

A transcript with no segments completes its analysis with model `none` and no suggestions, without calling the model.

## Data model

Two tables; see `docs/db/refactor_platform_rs.dbml`.

**`transcript_analyses`** is one model run per `(transcription_id, target)` (unique). It holds the run state: `status` (`pending`, `processing`, `completed`, `failed`), `attempts`, `claimed_at`, `error_message`, and on success the `model` and `input_tokens` / `output_tokens`. It cascades with the transcription.

**`transcript_suggestions`** is one row per proposed item. It cascades with the session, the analysis and the source segment.

| Column | Meaning |
|---|---|
| `proposal` (JSONB) | What accept will create. For actions: the action fields (`body`, `due_by`, `status`), `assignee_ids`, and `due_phrase`, the spoken deadline kept so the reviewer can see it. Editing rewrites this value. |
| `segment_id`, `quote` | The transcript line it came from and words from that line. |
| `duplicate_of_id` | An existing item of the same target the model judged to be the same commitment. |
| `status` | `pending`, `accepted`, `dismissed`. |
| `resolved_by`, `resolved_at` | Who accepted or dismissed it, and when. `resolved_by` is set null if the user is deleted. |
| `created_entity_id` | The entity created on accept. |
| `created_entity_type` | What `created_entity_id` names: `action` or `agreement`. Text with a `CHECK`, set together with `created_entity_id`. Accept never changes `target`, which stays what the model proposed. |

`duplicate_of_id` and `created_entity_id` have no foreign key. `duplicate_of_id` points at the target's own table (`actions` today). `created_entity_id` points at the table `created_entity_type` names, which need not be the target's: an action suggestion accepted as an agreement names an agreement. A foreign key to a single table would fit neither, and a deleted entity should leave the suggestion readable: a missing duplicate is simply not shown.

### Extension point

`Target` (`transcript_suggestion_target`, currently only `action`) names the kind of suggestion. The `Suggestible` trait is what a new kind implements:

- `TARGET`, the `Candidate` type the model returns and the `Proposal` type stored;
- `instructions(session)`, `schema_name()` and `output_schema(session)` for the prompt and the strict answer schema, which may differ by relationship kind;
- `verify`, which turns a candidate into a stored proposal or drops it;
- `assignees` and `check`, which the review layer uses for permission and edit validation.

`Actions` is the one implementation. `extract::run::<S>` and `verify_output::<S>` are generic over it, so adding agreements or topics means a new `Target` variant (with a migration for the enum value) and a new `Suggestible` implementation, with the sweep dispatching on `analysis.target`.

## Effects

Work owed after a completed scan is an effect (`transcript_suggestion::effect`). Like a React effect it runs after the commit, kept out of the commit itself, with `wants` as its dependency check; unlike one it is durable and retried.

- **Enqueue.** In the store transaction, after the suggestion rows, `Effects::enqueue` inserts one `transcript_analysis_effects` row for each registered `Effect` whose `wants` holds. A scan that rolls back owes nothing; one that commits always owes it. The row is unique per `(transcript_analysis_id, effect)`.
- **Wake.** After the commit, `Effects::wake` calls `Notify::notify_one`, which runs the `transcript-analysis-effects` job at once. The job also runs at startup and every 60 seconds, for retries, lapsed leases and rows another replica wrote.
- **Run.** The job claims due rows under a lease (`entity_api::lease`) and runs each `Effect::run` in a transaction that also deletes the row, only while its claim holds. An error rolls back and releases the row with backoff; the fifth attempt fails it with an ERROR line, and `transcript-analysis-effects-purge` deletes it 90 days later. `last_error` holds the error's kind only. A row naming an effect this build does not know is released without spending an attempt, waiting as long as it has been owed (30 seconds to 30 minutes), and failed once it is over a day old.
- **Cancel.** Deleting a session cascades to its transcription, analysis, suggestions and pending effects, so nothing owed for it runs; a run that finds the session already gone completes with nothing owed.

`SuggestedActions` (`transcript_suggestion::suggested_actions`) is the one effect. It wants an action scan that stored at least one suggestion. Its run claims the session once ever in `coaching_session_suggested_actions_emails`, then writes the suggested actions email to the email outbox for each participant still in the organization whose `suggested_actions_email_enabled` setting is on, each in their own `user/{id}` conversation. The claim is taken even when nobody receives a copy, so a later recording of the same session never emails. Each suggestion's due date is the one the review panel shows: its own date, else the [default due date](#due-dates) computed when the email is written. It is left out, with one startup warning, when `FRONTEND_BASE_URL` is unset.

```mermaid
flowchart TD
    subgraph scan["transcript-suggestions job: extract::store"]
        direction TB
        V["Verified suggestions"] --> T1
        subgraph t1["scan transaction"]
            T1["complete the analysis\n+ insert suggestions"] --> EQ["Effects::enqueue\none pending effect per Effect\nwhose wants() is true"]
        end
        EQ --> C["commit"]
        C -->|"effects enqueued"| W["Effects::wake\n(Notify::notify_one)"]
        C --> SSE["SSE notify\n(unchanged)"]
    end

    TO[("transcript_analysis_effects\npending rows")]
    EQ -.->|insert| TO

    subgraph job["transcript-analysis-effects job"]
        direction TB
        R{{"runs on: wake, startup,\n60 s tick"}} --> CL["claim due rows\n(SKIP LOCKED, lease)\nuntil a batch is short"]
        subgraph t2["job transaction, per row"]
            CL --> H["Effect::run(&txn, &pending)"]
            H --> CP["complete the row\n(only while the claim holds)"]
        end
        H -.->|error| RL["roll back; release\nwith backoff"]
        RL -.->|"5th failure"| F["state = failed\nERROR log"]
    end

    W -.->|"wakes"| R
    TO -.->|claim| CL

    subgraph sa["SuggestedActions effect"]
        CS["claim the session once\n(coaching_session_suggested_actions_emails)"] --> EN["email_outbox::enqueue\nper member with the setting on\n(Subject::User)"]
    end
    H --> CS
    EN --> OB[("email_outbox")]
    OB --> ES["email-outbox job\nsends via Resend"]
```

## Reliability

Constants live in `domain/src/jobs/transcript_suggestions.rs`.

| Setting | Value |
|---|---|
| Tick | 30 seconds, first run immediately |
| Analyses per tick | 5 |
| Stale claim cutoff | 10 minutes |
| Attempts before failing | 3 |

- **Claim.** An analysis is claimable when it is `pending`, or `processing` with a `claimed_at` older than 10 minutes, and has fewer than 3 attempts. The claim sets `processing`, stamps `claimed_at` with the time of that claim (not the start of the tick, so earlier model calls in the same tick never make it look stale) and increments `attempts` in one `UPDATE ... RETURNING`, so replicas divide the work and a crashed worker's claim is retaken once stale. A worker that stops on the last attempt leaves a claim nothing may retake, so each tick first fails those stale, out-of-attempt analyses (and announces each); the user can then start the scan again.
- **Superseded workers.** Completing, releasing and failing a run are all conditional on the row still being `processing` with the same `attempts` and `claimed_at` the worker was given, so not even a scan restarted since (whose attempts start over) can be mistaken for the old claim. A worker whose claim went stale and was retaken sees a different count and changes nothing: a completion stores nothing, rolls back and reports `Superseded`, and a late failure is logged and dropped, so it can never return another worker's completed analysis to `pending` or `failed`.
- **Which errors retry.** Network, timeout, rate limit, provider (including a truncated answer), deserialization, and a model answer with no suggestions list all release the row back to `pending` with the error kind, until the third attempt. Authentication and configuration errors from the gateway (401, 403, 400, 422) fail immediately, as does a transcription that no longer exists, since retrying cannot help. A database error while loading or storing is retried.
- **Failure record.** `error_message` holds only the error's kind (for example `provider error: Network`), never provider or model text.
- **Cost.** `cost::record_llm_tokens` writes a `platform_cost_metrics` row from the current `cost_pricing_config` rate for provider `llm_gateway`, metric `llm_tokens`: input tokens at the rate's low (input) price and output tokens at its high (output) price, so low, high and avg all hold the exact cost. With no pricing row it logs a warning and skips; a failure to record cost never fails the analysis.

## Verification

The model's answer is untrusted. Each item is checked independently by `Actions::verify`; one bad item never discards the others. At most 50 verified suggestions are kept from one answer, as a backstop against a runaway answer; when more arrive, the first 50 in answer order are kept and a warning logs how many were dropped (counts only, no text).

| Condition | Result |
|---|---|
| Item does not match the answer schema | Dropped |
| Body empty, or longer than 2000 characters | Dropped |
| `source_segment` is not a ref of a real transcript line | Dropped |
| Quote is not found in the source line (ignoring case and whitespace) | Kept; the quote falls back to the line's own text, first 200 characters |
| Assignees | Each must be one of the schema's two values: `coach` and `coachee` for coaching, the two people's names for colleagues. They map to the session's two people, repeats removed; an empty list is kept. An unknown value drops the item |
| Due phrase empty or over 200 characters | Cleared (no phrase) |
| Due date not a valid `YYYY-MM-DD` | Cleared |
| Due date outside the session date through 365 days after it | Cleared |
| `duplicate_of` is not a ref of an existing action | Cleared (not flagged) |

### Due dates

The model is asked for a date, but dates are settled by `due_date::reconcile`, which resolves the spoken `due_phrase` deterministically against the session date and the next session date, both in the schedule owner's timezone (the coach for coaching, whoever scheduled the session for colleagues):

- A **recognized** phrase overrides the model's date. Recognized forms include today, tonight, EOD, tomorrow, weekday names (the first such day after the session), `next <weekday>` when it is unambiguous, end of the week and "this week" (the last day of the schedule owner's week, Friday by default; the session details tell the model that day too), the weekend (that Sunday), end of the month, `in N days|weeks`, `N weeks from <anchor>`, `<month> <day>`, `M/D`, and "next session" or "next time" when a next session exists. Filler such as "by", "before" or "no later than" is ignored.
- An **ambiguous** phrase blanks the date: "soon", "ASAP", "next week", "at some point", `next <weekday>` said earlier in the same week, and "next time" when no next session exists.
- An **unrecognized** phrase keeps the model's date, if it is within bounds.

A resolved date is stored as noon so the day holds for viewers elsewhere. Coaching deadlines use the coach's timezone. A colleague deadline for one person uses that person's timezone, and one for both or nobody uses the scheduler's. Two exceptions keep a deadline from landing mid-meeting: a date that is the session's own day in that timezone is due at 23:59 that day, so "after our call" never falls before the session; and a phrase naming the next session is due when that session starts.

## Review

Routes are under `/coaching_sessions/:id/transcript_suggestions`: list (pending by default, or dismissed; oldest first; at most 200, with a warning logged when the cap is reached), and `POST` accept, dismiss and restore. Access first goes through `CoachingSessionAccess`, and `TranscriptSuggestionAccess` also requires the suggestion to belong to the path session (otherwise 404).

- **Who may act.** Only the session's coach and coachee. The coach may act on anything. The coachee may not act on a coach-only suggestion, and may not add or remove the coach from the assignees in an edited accept. Violations are 403. The rule is the same whether a suggestion is accepted as an Action or as an Agreement.
- **Accept.** Creates one Action owned by the accepting user, with the stored body, due date, goal and assignees, or with the edits sent in the request body. Edits replace `body`, `due_by`, `goal_id` and `assignee_ids`; assignees must be the coach or coachee, the body 1 to 2000 characters, and the goal in the session's relationship (422 otherwise). The stored suggestion itself is never edited. The action insert and the `pending` to `accepted` transition commit in one transaction; a second accept finds the row no longer pending, rolls back and returns 409. The transition also refuses a row whose `created_entity_id` is already set, so one suggestion never creates two actions, even after its status is changed by hand.
- **Accept as an Agreement.** A body of `{"as": "agreement"}` creates one Agreement owned by the accepting user instead, from the suggestion's text or an edited `body` (trimmed, 1 to 2000 characters, else 422). Assignees, due date and goal are dropped and no email is sent. It shares the action path's transaction and guard, so a suggestion creates one entity of either kind. A request body, when sent, must carry `as` (`action` or `agreement`), and a field the chosen kind does not take is a 400. The response is tagged by `type` with the created entity's fields beside it.
- **Linked rows count as accepted.** A row with `created_entity_id` set is never listed as pending or dismissed, whatever its status says. Assignment emails and the action SSE event follow the normal Action path.
- **Dismiss and restore** move between `pending` and `dismissed`; the wrong starting state is a 409.
- **Default due date.** A suggestion with no due date shows, and on accept receives, the start of the next session if it is still in the future. Otherwise it is 7 days after the session when the session has not started yet (source `week_after_session`), or 7 days from now (`seven_days`), so it never falls before the session or in the past. The list response carries it as `default_due` with its source.
- **Why a spoken deadline has no date.** When a suggestion has a `due_phrase` but no `due_by`, the list says why in `undated_reason`: `no_next_session` for a phrase naming the next session while none is scheduled, `not_a_date` for a vague or ambiguous one ("soon", "next week"). Once a next session is scheduled, a next-session phrase has no reason, since the default is then that session. It is computed at read and at accept, not stored, so it follows the schedule.
- **Duplicates.** A suggestion flagged as a duplicate is still listed, with the existing action's text, for the reviewer to dismiss or accept.

## Privacy

- **Sent to AssemblyAI and the model vendor:** the coach and coachee names, session and next-session dates, a calendar, the text of the session's existing actions (truncated to 300 characters each), and the full speaker-labelled transcript.
- **Logged:** analysis ids, attempt counts, request id, model, token counts, HTTP status codes, and error kinds. Transcript text, prompts, model output and provider error bodies are never logged or stored in `error_message`.
- **Stored:** the verified suggestions and, for each, a quote from the transcript.

The account-side controls (training opt-out, retention TTL, provider choice) are in the "Suggested Actions: private AssemblyAI setup" checklist in [docs/setup.md](../setup.md).
