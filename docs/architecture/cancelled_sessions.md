# Cancelled sessions and series

A session or series that was cancelled answers **410 Gone**; one that never existed answers
**404**; one that moved keeps its id and answers 200. The 410 rests on a record kept for each
cancellation, so a missing row is never taken as proof of a cancel.

## The records

- `cancelled_coaching_sessions`: session id, relationship, series (nullable, no foreign key),
  `reason` and `cancelled_at`. The reason is `cancelled`, `series_cancelled` or
  `rescheduled_away` (a "reschedule from here" left the session no slot).
- `cancelled_coaching_session_series`: series id, relationship and `cancelled_at`.

Each record holds ids and a time only, never who cancelled; the audit log records that
(`session_cancelled`, `series_cancelled`). Records are kept for good and go with their
relationship (`ON DELETE CASCADE`).

## Where they are written

The three `entity_api` deletes write the record in the transaction that deletes the row, from
what `DELETE ... RETURNING` removed, so no caller can delete without one:

- `coaching_session::delete`: a session cancel (`cancelled`).
- `coaching_session::bulk_delete_by_ids`: a series cancel (`series_cancelled`) or a reschedule's
  leftovers (`rescheduled_away`).
- `coaching_session_series::delete`: the series itself.

A row deleted outside these, by hand or by a migration, leaves no record and answers 404.

Deleting the session cascades to its transcription, transcript analyses, suggestions and the
effects they still owe, so a session cancelled before its suggested actions email goes out
gets no email; see [transcript_suggestions.md](transcript_suggestions.md#effects).

## Who is told

The access extractors look the id up live first, then in the records
(`coaching_session::find_live_or_cancelled`, `coaching_session_series::find_live_or_cancelled`).
A participant still in the organization gets the 410; anyone else gets the same 403 a live
session gives, so the status never reveals a cancellation. Every route that loads the session
through them answers the 410, including sub-routes and the collab token. Goals belong to the
relationship and stay readable. A write under the session that races the cancel (an action,
agreement, topic, goal, goal link, image, recording, accepted suggestion or view marker) and fails
on the session's foreign key answers the 410 too (`coaching_session::unless_cancelled`, or
`unless_cancelled_in` for a write inside a transaction).

The 410 body:

```json
{
  "status_code": 410,
  "error": "coaching_session_cancelled",
  "message": "This session was cancelled.",
  "details": {
    "reason": "series_cancelled",
    "cancelled_at": "2026-12-01T15:04:05Z",
    "coaching_session_series_id": "…"
  }
}
```

`error` names what was asked for (`coaching_session_cancelled` or
`coaching_session_series_cancelled`); `reason` names why. `coaching_session_series_id` is always
present, null for a one-off session.

## Cancellation notices

Separate from these records, a cancel leaves the other participant a notice in
`coaching_session_cancellations` (`domain::coaching_session_cancellation`), written in the
delete's transaction from the rows the delete removed: one per cancel, only when the session
(for a series, its earliest removed session) was still ahead, the same rule the cancellation
email uses, and only when that participant is still in the organization. A reschedule that
drops sessions writes none. They read their unseen notices at
`GET /users/{user_id}/coaching_session_cancellations` until they mark one seen or its session
start passes; notices in an archived organization are hidden. The 410's `reason` for a cancelled
series' session is `cancelled`, while the notice for the same act says `series_cancelled`.

## The notes document

A cancel deletes the session's collab document. The collab server keeps the row, emptied, as a
mark that refuses later loads and ignores saves, and disconnects any editor still holding it
open; see [docs_collab_server_components.md](docs_collab_server_components.md).
