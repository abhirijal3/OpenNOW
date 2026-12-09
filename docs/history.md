# History: decisions, numbers and lessons

Compacted from retired checkpoints, plans and fixed findings (2026-10-08 to 2026-11-28). Current state is in `where-we-left-off.md`. Raw detail for the later entries lives in the protocol repo docs each one names.

## 2026-10-08: desktop app removed

The Qt app (739 files), the Playnite plugin, translations, seven Qt CI workflows, the `opennow-streamer-ffi`
crate and two release tools were deleted: 868 files and 144,924 lines. Tests before and after: core 712 to 705
(the 7 gone were the deleted acceptance verifier and license tools), streamer 844 to 809 (the 35 gone were the
ffi crate's tests); no failures either side. The cut was done in stages on purpose: the decode crates could not be
deleted first because `opennow-streamer-core` imported `MediaRuntime` from them to start every session.

## 2026-10-10: one shared rule file

`AGENTS.md` is the single source of rules for Claude Code, Codex, Gemini and Antigravity; `CLAUDE.md` and
`GEMINI.md` import it, and one shared checkpoint lives in `where-we-left-off.md`.

## 2026-10-11: live runs through an OVH POP

- Virginia, HEVC, 1920x1200, 75 Mbps cap. The host hid the cursor in Dota 2 while the client drew its own,
  giving two cursors. `v2pop` now reads GFN's cursor-update events and tells the client when the host hides it.
  Presentation reached 60 fps with 0 dropped frames.
- India booking failed with HTTP 500 `INTERNAL_ERROR_STATUS 8A960000` and worked on retry (17:17:11 UTC, L40S).
  The cause was CloudMatch capacity exhaustion plus VM deprovisioning cooldown in Mumbai at the Sunday evening
  peak (about 21:40 to 21:55 IST). The core now reports it as `session_capacity_unavailable`. The good run
  delivered 2,282 frames at 60 fps (2.66 ms decode) and 7,600+ audio packets in 40 s; the seat was released
  cleanly and the client exited on disconnect.
- Lesson: after an AFK idle warning the India source stopped video at 15:58:18 UTC and the library emitted
  `nvst-recovery-exhausted` after 8.004 s of silence. Transport silence alone does not prove why the provider
  ended the session; do not hide it by pinning timeouts.
- `request-idr` was added as an engine command. Live driver and handover: `same-seat-handover.md`.
- Tests then: streamer 521 passed, core 135 on the OVH box.

## 2026-10-12: loss, cursor and keys

- During Wi-Fi channel hops over 54k frames, FEC rebuilt 532 frames and retransmission recovered 2,457 packets.
- VideoToolbox error -12909 on a lost reference tripped Moonlight's 20-frame decoder watchdog. The client must
  send 0x0301 (invalidate) and hold dependent P-frames instead of resetting.
- Remote cursor tracking now asks for confine level 2 (`0x030d` payload 2), and a 6-byte cached bitmap cursor
  (count 0, no position) is forwarded instead of dropped.
- The POP detects the SRTP rollover counter mid-stream, so a reconnect no longer fails with a key mismatch.

## 2026-10-13: player timing, timed input and microphone (v2.1 work)

- The library caches GFN's server-authoritative 0x0112 frame-pacing config, exposes `opennow_gfn_player_timing`, forwards reliable and partial control, and routes the player's 0x0203 v3 report on the partial channel. No invented payloads: the latest server enable or disable overrides startup seeds and survives a player takeover; a new session clears it.
- Six timed input calls keep the producer's microseconds through to NVST. Microphone availability, enable and opaque Opus use the bounded RTP/SRTP queue; a new player generation clears it before the POP acknowledges.
- A 6-byte cached bitmap cursor reference is accepted. Contracts: `protocol-integration.md`, `integration-input-timing-mic.md`, protocol `docs/v2/opennow-library.md`. Tests then: streamer workspace 541.

## 2026-10-14 and 15: v2.1 closed

- Create always sends `enablePersistingInGameSettings: false` (fresh seat every time). An unreadable create fails `session_create_outcome_unknown` and blocks further creates until discovery or stop settles it. `8A960000` is `session_capacity_unavailable`. Contract: `core-sessions.md`.
- v2.1 was tagged after a live run on OVH Illinois on 2026-10-15: three sessions, the longest 825 s with 49,502 of 49,508 frames shown and no timeout (protocol `v2/out/live-ovh-20261015-illinois/`). Tests then: core 284, streamer 542.

## 2026-10-19: clipboard text (PLAYER-13)

The existing Unicode text queue got a C ABI (`text`, `text_available`) that releases all eight modifiers before queueing text, so a paste never types with a held Ctrl. A host may disable Unicode input; readiness is not proof the host accepts it.

## 2026-10-20: D1/D2 measured packet size

The player's measured UDP budget reaches ANNOUNCE (tag-aware), an explicit invalid measurement errors instead of falling back to an oversized default, and `opennow_gfn_video_datagram_bytes` reports the real negotiated GCM8 video datagram for the POP. The raw encrypted relay needs the GCM8 profile. Detail: protocol `docs/v2/mtu-packet-sizing.md`.

## 2026-10-23: start cleared its own metadata

Staging session 14 reached a ready seat, then `v2pop` exited: start set the negotiated size, profile and timing, then `stop_media_resources` cleared them. Metadata is now set after cleanup, with a real local UDP regression (1195-byte route budget, 1192-byte datagram). Deployed as `v2pop` 2026.10.23.1.

## 2026-10-24: the Digevo discovery fallback

A Mumbai POP log line about the Digevo provider's discovery host being unreachable was the designed fallback, not a failure. It was later made an accurate named warning written only when a fallback is really used (`POPSW-45`, 2026-12-09).

## 2026-11-03 to 05: POP CPU, receive batching and GSO

- Measured on OVH with a 20 Mbps stream: whole `v2pop` 9.0 to 9.9% of one core, RSS 24.4 MiB / PSS 19.3 MiB (excludes `opennow-core` and kernel socket buffers). See `integration-measured.md`.
- Linux `recvmmsg` receive batching (up to 16 datagrams, `OPENNOW_RECV_BATCH=0` to turn off) and protocol-side GSO shipped as `v2pop` 2026.11.05.1; a pair-aware eventfd clear followed as 2026.11.05.2 (rollback to .1 kept). Video reads averaged 4.87 packets a call; the bundle socket gained nothing (0.90). No whole-process CPU saving was proven: the matched baseline was 9.03%, the live run 9.67%.
- Thread names mislead: `opennow-nvst-video` runs the WebRTC bundle (audio and control), and `opennow-nvst-mjolnir` runs raw video.
- Do not lengthen the bundle's 5 ms cap or skip str0m timeouts to save CPU: `handle_timeout` drives ICE, SCTP and retransmission clocks, and the cap also bounds protocol work.
- Still open then and now: the full native suite's lossy two-box smoke assertion failed in that round. Receipts: protocol `docs/v2/ovh-gso-receive-release-2026-11-05.md` and `docs/v2/cpu-debug-2026-11-05.md`.

## 2026-11-28: GFN's idle warning reaches the POP (POPSW-39)

`incoming_commands` dropped 0x0103, so production session 4 ended idle with no warning in any log. 0x0103 is now forwarded; 0x0104 and 0x0105 are still not (see `findings.md`).

