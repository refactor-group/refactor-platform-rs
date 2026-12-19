# Meeting Recording & Transcription Sequence

Full lifecycle from coach starting a recording through transcript segments being rendered in the UI.

**Webhook delivery note:** All events (`bot.*`, `recording.*`, `transcript.*`) are delivered via the account-level subscription configured in the Recall.ai dashboard to `POST /webhooks/recall_ai`. Each request is verified using Svix HMAC-SHA256 signature validation with a 5-minute replay window.

**Real-time updates:** Status changes are pushed to connected clients via SSE (`meeting_recording_updated`, `transcription_updated` events). Each SSE event carries `coaching_session_id` and is routed to the coach and coachee. The frontend uses these events to invalidate SWR cache and refetch. SWR `revalidateOnFocus` / `revalidateOnReconnect` serve as the offline fallback — no polling.

```mermaid
sequenceDiagram
    participant FE as Next.js (FE)
    participant BE as Axum Backend
    participant DB as PostgreSQL
    participant Recall as Recall.ai
    participant Google as Google Meet API

    rect rgb(220, 235, 255)
        Note over FE,Recall: Phase 1 — Start Recording
        FE->>BE: POST /coaching_sessions/:id/meeting_recording<br/>{ meeting_url }
        BE->>DB: find_latest_by_coaching_session (conflict check)
        DB-->>BE: None (or Completed/Failed — safe to proceed)
        BE->>Recall: POST /api/v1/bot/<br/>{ meeting_url, bot_name,<br/>metadata: { coaching_session_id } }
        Recall-->>BE: { id: bot_id }
        BE->>DB: INSERT meeting_recordings (status: Pending, bot_id)
        DB-->>BE: recording row
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }
        BE-->>FE: 201 { status: "pending", bot_id, ... }
        Note over BE,FE: A refused bot dispatch marks the claim Failed,<br/>emits meeting_recording_updated, then returns the error
        FE->>FE: mutate SWR cache, begin polling every 5s
    end

    rect rgb(220, 255, 220)
        Note over FE,Recall: Phase 2 — Bot Joins Meeting
        Recall->>BE: POST /webhooks/recall_ai<br/>{ event: "bot.joining_call", data: { bot: { id } } }
        BE->>DB: update_status → Joining
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }
        FE->>BE: GET /coaching_sessions/:id/meeting_recording (SWR revalidate)
        Recall->>BE: POST /webhooks/recall_ai { event: "bot.in_waiting_room" }
        BE->>DB: update_status → WaitingRoom
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }
        Recall->>BE: POST /webhooks/recall_ai { event: "bot.in_call_not_recording" }
        BE->>DB: update_status → InMeeting
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }
        Recall->>BE: POST /webhooks/recall_ai { event: "bot.in_call_recording" }
        BE->>DB: update_status → Recording
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }
    end

    rect rgb(255, 255, 220)
        Note over FE,BE: Phase 3 — FE Receives SSE Push (replaces polling)
        Note over FE: SSE connection open at /sse (authenticated)<br/>Each bot.* webhook emits meeting_recording_updated<br/>FE invalidates SWR cache → refetches current status<br/>Fallback: SWR revalidateOnFocus / revalidateOnReconnect
    end

    rect rgb(255, 235, 220)
        Note over FE,Recall: Phase 4 — Stop Recording (user-initiated)
        FE->>BE: DELETE /coaching_sessions/:id/meeting_recording
        BE->>Recall: POST /api/v1/bot/:bot_id/leave_call/
        Recall-->>BE: 200 (4xx also treated as success — bot may have already left)
        BE->>DB: cancel → Cancelled, end_reason stopped, set ended_at unless already set
        DB-->>BE: recording
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }
        BE-->>FE: 200 { status: "cancelled" }
        FE->>FE: mutate SWR cache
        Note over BE,FE: A latest recording already Completed, Failed or Cancelled<br/>is returned unchanged: no Recall call, no write, no SSE event
    end

    rect rgb(225, 235, 255)
        Note over BE,Recall: Phase 4b — Bot Leaves the Call
        Recall->>BE: POST /webhooks/recall_ai { event: "bot.call_ended",<br/>data: { data: { sub_code, updated_at }, bot: { id } } }
        BE->>DB: record_call_end, one locked write: not ended → Processing,<br/>ended_at = updated_at (minus the 3 min wait for timeout_exceeded_everyone_left),<br/>replacing our own clock; end_reason filled if null.<br/>Completed → end_reason only. Failed or Cancelled → nothing.
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }, only on a change
        Note over BE: Bots are created with automatic_leave.everyone_left_timeout = 180 s.<br/>bot_received_leave_call is the host ending the meeting for everyone:<br/>our own stop has already cancelled the recording.<br/>Phase 5's GET /bot/{id}/ records the same end when this webhook never came.
    end

    rect rgb(235, 220, 255)
        Note over BE,Recall: Phase 5 — Bot Shutdown
        Recall->>BE: POST /webhooks/recall_ai { event: "bot.done",<br/>data: { bot: { id } } }
        BE->>DB: update_status → Processing (skipped if already Processing or terminal;<br/>no write and no SSE event on a redelivery)
        Note over BE: A later webhook for an earlier bot status never moves<br/>a Processing recording back
        BE->>Recall: GET /api/v1/bot/{id}/ (5s limit)
        Note over BE,Recall: No recording → Failed (call_ended sub_code as error_message)<br/>Finished recording → same path as recording.done<br/>Lookup fails → stays Processing for the stall sweep
    end

    rect rgb(240, 220, 255)
        Note over FE,Recall: Phase 6 — Recording Artifact Ready
        Recall->>BE: POST /webhooks/recall_ai<br/>{ event: "recording.done",<br/>data: { bot: { id, metadata: { coaching_session_id } },<br/>recording: { id: recall_recording_id } } }
        BE->>DB: find_by_bot_id
        DB-->>BE: recording
        BE->>DB: find_by_coaching_session (idempotency: transcription exists?)
        DB-->>BE: None
        BE->>DB: update_status → Completed, set ended_at
        BE-->>FE: SSE event: meeting_recording_updated { coaching_session_id }
        Note over BE: Async task spawned (tokio::spawn) — 200 returned immediately
        BE-->>Recall: 200 (webhook acknowledged)
        BE->>Recall: POST /api/v1/recording/:recall_recording_id/create_transcript/<br/>{ provider: { assembly_ai_async: { language_detection: true,<br/>sentiment_analysis: true, speaker_labels: true } },<br/>diarization: { use_separate_streams_when_available: true } }
        Recall-->>BE: { id: transcript_id }
        BE->>DB: INSERT transcriptions (status: Queued, external_id: transcript_id,<br/>recall_recording_id)
        BE-->>FE: SSE event: transcription_updated { coaching_session_id }
    end

    rect rgb(255, 220, 235)
        Note over FE,Recall: Phase 7 — Transcription Processing (SSE-driven)
        FE->>BE: GET /coaching_sessions/:id/transcriptions (SWR revalidate on SSE event)
        BE->>DB: find_by_coaching_session
        DB-->>BE: transcription (status: Queued)
        BE-->>FE: { status: "queued" }
        Note over FE: No polling — FE waits for next SSE push

        Note over Recall: Recall.ai/AssemblyAI processes audio

        Recall->>BE: POST /webhooks/recall_ai<br/>{ event: "transcript.processing",<br/>data: { transcript: { id } } }
        BE-->>Recall: 200 (acknowledged — debug log only)

        Recall->>BE: POST /webhooks/recall_ai<br/>{ event: "transcript.done",<br/>data: { transcript: { id } } }
        BE->>DB: find_by_external_id (→ 500/Svix retry if not found)
        DB-->>BE: transcription (status: Queued)
        BE->>DB: try_claim_for_processing (atomic UPDATE WHERE status = queued)
        DB-->>BE: claimed = true
        Note over BE: Async task spawned (tokio::spawn) — 200 returned immediately
        BE-->>Recall: 200 (webhook acknowledged)
        BE->>Recall: GET /api/v1/transcript/:transcript_id/
        Recall-->>BE: { id, status, data: { download_url } }
        BE->>Recall: GET {download_url} (pre-signed S3 URL, no auth)
        Recall-->>BE: transcript JSON [{ participant: { name, id },<br/>words: [{ text, start_timestamp: { relative },<br/>end_timestamp: { relative } }] }]
        Note over BE: Flatten words by participant, sort chronologically,<br/>coalesce (same participant + gap under 1.5s = same segment)
        BE->>Recall: GET /api/v1/bot/:bot_id/ (meeting_url.meeting_id)
        Note over BE: Attribute speakers (never fails the transcript):<br/>anchor = the coach (coaching), or the meeting-link maker when a participant<br/>(colleague; nobody attributed without one);<br/>only if the bot recorded the session's own Meet space,<br/>anchor = Recall host and/or Google attendee with the anchor's account<br/>(must agree when both answer; a colleague needs the account answer),<br/>the other participant by elimination
        BE->>Google: GET conferenceRecords + participants (link maker's token, else the anchor's, when available)
        BE->>DB: one transaction: INSERT transcript_participants (with user_id, match_source),<br/>INSERT transcript_segments (participant_id)
        BE->>DB: update_status → Completed, set word_count
        BE-->>FE: SSE event: transcription_updated { coaching_session_id }
    end

    rect rgb(220, 255, 245)
        Note over FE,BE: Phase 8 — FE Renders Transcript (SSE-triggered)
        FE->>BE: GET /coaching_sessions/:id/transcriptions (SWR revalidate on SSE event)
        BE->>DB: find_by_coaching_session
        DB-->>BE: transcription (status: Completed)
        BE-->>FE: { status: "completed", id }
        Note over FE: SWR also invalidates transcription_segments cache
        FE->>BE: GET /coaching_sessions/:id/transcriptions/:id/transcription_segments
        BE->>DB: list segments + participants, label speakers (profile name / typed name / Guest N)
        DB-->>BE: [{ speaker_label, speaker_user_id, speaker_role, text, start_ms, end_ms }]
        BE-->>FE: segments array
        FE->>FE: Render transcript (grouped bubbles, search, speaker filter)
    end

    rect rgb(255, 220, 220)
        Note over FE,Recall: Error Paths
        Note over Recall,BE: bot.fatal → update recording → Failed (data.sub_code as error_message)
        Note over Recall,BE: recording.failed → update recording → Failed (data.sub_code as error_message)
        Note over Recall,BE: transcript.failed → update transcription → Failed (data.sub_code as error_message)
        Note over Recall,BE: transcript.done with no matching DB record → 500 (Svix retries delivery)
        Note over BE,Recall: meeting-recording-stall sweep: a recording unchanged for<br/>MEETING_RECORDING_STALL_TIMEOUT_MINUTES is settled from GET /bot/{id}/ like bot.done
        Note over FE,BE: FE polls until Failed status, then stops and shows error UI
    end
```
