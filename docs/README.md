# OpenNOW docs: start here

Index of this repo's docs. Read the one line that matches your task, open only that file. Every new or
changed doc gets a line here in the same turn. The protocol side's index is
`~/Documents/Rasbari/protocol/docs/v2/README.md`.

- `../native/opennow-core/README.md` covers conflict categories, delivery and tests. Read on a refused second start. See `findings.md` for evidence gaps and `where-we-left-off.md` for validation.

## Current state

- `where-we-left-off.md`: the current checkpoint only, plus the few items still open from earlier ones. Read first when resuming work.
- `history.md`: decisions, real numbers and lessons from retired checkpoints, plans and fixed findings (2026-10-08 to 2026-11-28): desktop removal, v2.1, clipboard, D2 packet size, the October 23 start fix, receive batching and CPU numbers, the idle warning. Read to learn why something is the way it is.
- `upstream-sync-2026-12-09.md`: what was ported from public upstream OpenNOW on December 9, 2026 in two rounds (CloudMatch codes, cleanup retry, unknown-create search, claim and poll checks, sign-in restore retry, parsed frame header, input queue, per-packet NACK, timer gap recovery, video clock from PLAY, named RTSP failures, bundle peer, HID release on exit, bounded RTSPS connect and more), what was left or skipped and why, and proposed blueprint rules. Read before the next upstream sync or when meeting one of those behaviors.
- `findings.md`: bugs noticed, failure scenarios worth a test and improvements worth making, from any agent (core value in `AGENTS.md`). Read when looking for what to fix or test next.

## The library and the POP

- `../native/opennow-streamer/README.md`: the streamer's crates, clipboard text, microphone, liveness and keepalive sends, server features in ANNOUNCE, D2 route-MTU setup, and how to test. Read when changing the streamer.
- `protocol-integration.md`: how the protocol's POP builds and links `libopennow_gfn.a`, the session steps, what comes out and goes in, threads; then dated sections: October 19 clipboard-text ABI, D2 tag-aware ANNOUNCE and the negotiated datagram-size ABI, October 23 startup metadata lifetime, November 5 Linux receive batching, December 9 upstream sync behavior changes. Read for any C ABI or POP-facing change.
- `integration-input-timing-mic.md`: timed input, microphone, player feedback and control (which server commands reach the control callback, 0x0103 idle warnings included since 2026-11-28), timing and profile calls, raw audio and control taps, key export. Read when touching those C calls and, since 2026-12-09, the player feedback counters call (`opennow_gfn_player_feedback_stats`, `POPSW-50`) that says why sends to GFN were refused. Read when touching those C calls or finding out why GFN stopped hearing the player.
- `integration-measured.md`: November 5 correction with full-process RSS/PSS, receive-thread CPU and missing helper/kernel accounting; historical October 8 low-rate library measurements. Read before quoting per-session CPU or memory.
- `integration-open-work.md`: what is still open on the library and POP side (capacity test, many accounts, batch hand-off, clipboard beyond text) and the open decisions. Read before planning the next step.
- `same-seat-handover.md`: the live driver `tools/run_live_session.py` and reclaiming an official-client seat. Read when running or changing a live session.

## Seat booking (opennow-core)

- `core-protocol.md`: the JSON-over-stdin/stdout interface: handshake, envelopes, method list, diagnostics. Read first for anything in `opennow-core`.
- `core-auth.md`: device login, logout, saved accounts, provider routing and account scope. Read when touching sign-in.
- `core-settings.md`: the settings store, language values and the HDR opt-in. Read when touching settings or HDR.
- `core-sessions.md`: seat create, poll, stop, claim, discovery, error codes (unknown create outcome, capacity, hex CloudMatch codes, network error stages), queue position, seat setup steps, `streamer.prepare`. Read when touching session booking.
- `session-management-future.md`: planned work for seat handling across customers on company GFN accounts, plus review follow-ups. Read before designing session or account changes.

## GFN wire behavior

- `gfn-wire-catalog.md`: every GFN packet on each leg (media, downlink and uplink control) with its wire layout. Read to look up what a message is. Our current gaps are in protocol's `docs/v2/packet-map.md`.
- `mjolnir-nack-v2.md`: how the Mjolnir video route sends retransmission requests (command 0x0317). Read when touching video loss recovery.
- `native-gamepad-input.md`: how controller snapshots become GFN input packets (0x020d). Read for gamepad work.
- NVIDIA's macOS client, reverse engineered (threads, reordering, FEC, NACK engine, decode, rendering, input, congestion): protocol `docs/v2/gfn-macos-native-client.md`, with wire mechanisms in protocol `docs/gfn-protocol.md`. Our shorter copies were removed on 2026-12-09 as duplicates.
- `official-client-baseline.md`: what NVIDIA's Windows client logged in one 2026-08-30 session (NACK numbers, recovery ladder, audio buffer, input types). Read for evidence when tuning against the official client.
