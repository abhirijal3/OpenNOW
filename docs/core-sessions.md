# Core: sessions

Part of the `opennow-core` interface; the handshake, envelopes and method list are in `core-protocol.md`.

## Seats

`session.create` allocates a fresh CloudMatch seat. The caller supplies everything CloudMatch
needs; the core performs no catalog lookup. Parameters:

- `appId` (required): the numeric launch ID.
- `variantId` (required): the selected variant, numeric and equal to `appId`. Anything else is
  `invalid_params`, before any network request.
- `scope` (required): the current `{generation, userId, providerIdpId}`. A mismatch is
  `stale_account`.
- `title` (optional string): sent as `internalTitle`.
- `accountLinked` (optional boolean, default false): sent as `accountLinked`.
- `supportsInGameSettingsPersistence` (optional boolean): accepted and ignored. Create always sends
  `enablePersistingInGameSettings: false` so no seat inherits the previous user's in-game state.
- `zone`, `streamingBaseUrl` (optional): an explicit dynamic NVIDIA queue route. The pair must
  agree and match `NP-<id>-<nn>`; otherwise the saved provider region is used.
- `appLaunchMode`, `networkTest`, `maxEntitledFps` (optional): forwarded to the CloudMatch body.
- `runtimeCapabilities` (optional): the streamer's decode capabilities. When present the core
  resolves Auto codec and color against them and rejects profiles the streamer cannot decode
  before allocating a seat. Without it HDR is rejected and the saved settings are used as is.

An active seat blocks another create with `session_update_busy`. A create whose outcome cannot
be read (the request was sent and the connection dropped or timed out, a 2xx body that is not
JSON, or success without a session ID) fails with `session_create_outcome_unknown`: a seat may
exist. Every further create then fails with the same code until the account is checked.
`session.remote.list` clears the block only when every region answered, including the create's
own base, and no seat for that app was found; a timed-out region or a malformed session entry
keeps it. A `session.stop` of the seat it found also clears it. A refused connection never reached CloudMatch and stays
`network_error`. The block is held in memory only. An HTTP 500 or status 4 carrying
`8A960000` (CloudMatch capacity exhausted or the VM still deprovisioning) fails with
`session_capacity_unavailable`, which means no seat was created and a later retry is safe. The code is
read in every form CloudMatch sends it (unsigned, negative signed, decimal or hex string), and
CloudMatch error messages end in the code as `(Error code: 0x8A960000)`. A `network_error` message
ends in the stage that failed: `(dns)`, `(connect)`, `(tls)` or `(timeout)`. The result is
`{session, scope}`. A successful create must be acknowledged with `{"type":"ack","id":"<id>"}`
within ten seconds; an unacknowledged fresh allocation is deleted by the CloudMatch owner. A
create response is not also broadcast as `session.changed`. Cleanup failure retains the seat
and reports `session_cleanup_pending` (also as the `session.cleanup.pending` event); the failed
cleanup record in `pending-session-cleanup.json` contains no tokens.
A retained cleanup is retried, not refused forever: list sessions with the seat's original
account, and if that finds the seat (`allocation_cleanup_rediscovered`) the next `session.stop`
GETs it, checks its id and DELETEs it (`allocation_cleanup_retry`); a GET answered 404 clears it.
If a complete list no longer finds the seat, the record is cleared (`allocation_cleanup_absent`).
Without that list first, `session.stop` still answers `session_cleanup_pending`.

`session.poll`, `session.stop`, `session.claim`, `session.ad.report`, `session.active.get` and
`session.remote.list` operate on the seat owned by the current account and provider. Another
seat or owner fails with `session_owner_mismatch`. `session.poll` with `recoveryMode: true`
does not broadcast `session.changed`. A poll answered with a different session id fails
(`session_poll_mismatch`) instead of storing that seat. `session.claim` checks for cancel before
it installs the seat, and sets the keyboard layout only when RESUME was accepted (log
`session_claim_completed layout_applied=`). Raw CloudMatch status 7 is `phase: "finished"` with a
`termination` object (`source: "cloudmatch-session-status"`, `resumable: false`); an exact-seat
GET that returns 404 yields `session: null` with a top-level termination
(`source: "cloudmatch-http"`, `httpStatus: 404`).

`session.active.get` without hints is a local lookup. After a core restart a caller can pass
`{sessionId, ownerScope: {userId, providerIdpId}}` to rediscover the exact seat through
authenticated, core-owned routes and restore control without RESUME, allocation or transport
changes. The session ID must be 1 to 256 ASCII letters, digits, hyphens or underscores. A
missing match fails with `session_discovery_failed`; local absence is never termination.

`session.remote.list` checks the selected endpoint and the regions CloudMatch advertises, at
most four concurrent requests, three seconds each, 12 seconds in total and 32 regional
endpoints. If nothing is found but a region failed or could not be checked, it fails with
`session_discovery_failed` instead of returning an empty list. Callers must not create a new
session after a discovery failure.

Negotiated profiles keep normalized `bitDepth` (8 or 10), `chromaFormat` (0 or 1) and
per-component `*Source` fields (`request`, `finalized`, `server`, `unreported`). Same-seat
partial updates keep previously known components.

## Seat setup steps

The core passes the server's `seatSetupInfo.seatSetupStep` through as `seatSetupStep` next to `queuePosition`.
Steps do not form a fixed sequence and give no percentage; unknown values mean neither done nor failed.

| Step | Meaning |
| --- | --- |
| 0 | Connecting |
| 1 | Waiting for an available rig (`queuePosition` when supplied) |
| 2, 3, 4 | Configuring the rig |
| 5 | Cleaning up the previous session |
| 6 | Waiting for cloud storage |
| missing or other | Preparing the game |

`queuePosition` is the first positive value of `seatSetupInfo.queuePosition`, then the top-level,
`sessionProgress` and `progressInfo` ones (2026-12-09, `upstream-sync-2026-12-09.md`).
A positive `queuePosition` keeps the queue meaning unless the server reports step 5 or 6. These numbers are
not the streamer's own session-setup states; do not mix the two.

## Streamer preparation

`streamer.prepare({session, runtimeCapabilities?})` validates that the owned session is ready
(status 2 or 3, an `rtsps://` endpoint present), checks the accepted profile against the
runtime capabilities and returns `{protocolVersion: 7, context, session}`. `context` carries
`session`, the normalized `settings` (codec resolved to a concrete name, `transportMode` fixed
to `nvst`, HDR and color taken from the accepted profile), an empty `shortcuts` object and
`surface: null`. Incomplete or unsupported accepted color is rejected before attachment, and an
accepted HDR session needs 10-bit HEVC (4:2:0 or 4:4:4) or AV1 4:2:0 and current runtime
capabilities.

## What CloudMatch said at the end, in the log (POPCTL-7, 2026-11-02)

The staging audit of 2026-11-02 found four streams that GFN ended and a `session.stop` that then answered `session_owner_mismatch` (a poll had already dropped the finished seat from the core's active list), with nothing on the POP saying what CloudMatch itself had answered. Two info lines on the core's stderr (`core.log`) now keep it as received. `nvidia_session_status: http=200 status=7 error_code=<json> request_status=<json>` is written by `session.poll` whenever CloudMatch's session status is anything but 1, 2 or 3 (paused, resuming, finished or failed), with the session's `errorCode` and CloudMatch's `requestStatus` as JSON, so a finished seat's reason is on record before the core maps it to `phase: finished`. `nvidia_session_stop_response: http=<status> bytes=<n> body=<text>` is written for every answer to the DELETE of a stop or a cleanup (the 404 and 204 that count as already gone too), with the body whole up to 1000 characters; the error a failed stop returns is built from the same bytes as before. The POP controller ships both under the `nvidia` log group. Tests: `stop_response_text` and `session_status_text` in `cloudmatch.rs`.
