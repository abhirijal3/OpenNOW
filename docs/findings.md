# Findings

Bugs noticed, failure scenarios that deserve a test, and improvements worth making, written by any agent working here (core value in AGENTS.md). Newest at the bottom under a dated heading. Delete an entry once it is fixed or turned into a decision, and say where it went.

### 2026-10-15

- `docs/session-management-future.md` says to keep `session.claim` out of customer flows. Abhi chose on 2026-10-15 to use seat claim to rescue a session whose Mumbai POP died (rasbari-platform `docs/notes/decisions.md`, round 1), so that line needs correcting.

### 2026-10-19 (Codex, explicit clipboard text)

- The existing native Unicode submit_text queue was not exported to C, so protocol production paste could not reach it. Added text/text_available ABI and bounded modifier-release-before-text submission (PLAYER-13), tested without GFN. A real host may disable Unicode input via CustomImeConfig; readiness is not capability proof. The private clipboard custom-message route and reliable multi-POP paste remain open.


### 2026-10-20: D2 actual negotiated packet size

Fixed the measured-size path so an explicit invalid measurement errors rather than falling back to an oversized default. ANNOUNCE uses the advertised tag size; an additive C ABI returns the actual whole GCM8 video datagram for the POP's key message. Raw encrypted relay now rejects profiles the existing player wire cannot represent, while ordinary receivers retain support. Rust workspace 548 tests and release GFN library build pass; no live NVIDIA negotiation occurred in this chat. Details: `protocol-integration.md`, D2 section.

### October 23, 2026: negotiated metadata cleared during successful start

The POP's video-size getter returned zero after successful start because start assigned native_video_datagram_bytes/profile/timing before stop_media_resources cleared them. Metadata is now assigned after cleanup. A local UDP regression with the session 14 route budget (1195 bytes) proves the 1192-byte negotiated size, profile and timing survive start and clear on stop. Mac and Linux regressions pass; no NVIDIA access is needed. Protocol's controller also isolates pruning permission failures that previously suppressed start_failed.

### October 24, 2026: the discovery fallback on the Mumbai POP is the designed one

Platform fix list item 18 read the line `provider: <code> discovery endpoint is unreachable; using fallback https://latam-west.dig.geforcenow.nvidiagrid.net/` on the Mumbai staging POP as a failed lookup. It is `effective_provider_url_with` in `native/opennow-core/src/gfn.rs` doing what it was written for: the account's login provider is the Digevo alliance partner (idp `IsvVBA3Aj8KZ7gwwuRUhB6-tOF2o2F1wncD-XjYv100`), whose discovery advertises only `prod.dig.geforcenow.nvidiagrid.net`, a geo-steered name that does not resolve from outside the partner's footprint, so the core uses the LATAM West endpoint (routing test `routing_tests.rs` around line 1485 covers it). The later region lookup still found the India region and a Mumbai rig, so nothing was lost; only the first discovery host differs. No code change. What stays worth doing, not done: the line goes to stderr as free text, so a POP sees it only by reading the log. If the controller ever needs to know which provider endpoint a session used, make it a named event next to the other `provider:` lines; and check at the next live session that the fallback does not move a Mumbai account to a LATAM rig (it did not on 2026-10-23: serverId and region were India).

### 2026-11-05 (Codex, receive-path optimization and memory accounting review)
- Main f5b186cc, initially clean. nvst.rs bundle receive (~7715) and video receive (~7968) use one socket.recv_from per datagram. Raw-video callback (~8024) occurs before header-only bookkeeping, so a batching experiment must preserve peer checks, packet order, packet arrival measurements, feedback and timer deadlines. The header-only normal path returns an empty Vec without allocation; do not assume Vec::new allocates each packet or remove already-skipped full payload work. Candidate work: bounded nonblocking Linux receive batches and one queue handoff/wake per received batch. Protocol gfnrelay.c currently locks/copies each packet on push and pop; the same-pass GSO send queue adds a copy. Savings for these additional changes remain unmeasured. No runtime/source change made here.
- Corrected integration-measured.md: historical 1.3-MB heap and under-1%-Linux prediction came from a low-rate October 8 menu test, not the current full-rate stream. Saved November 4 process RSS24.4MiB/PSS19.3MiB includes OpenNOW plus all nine threads but omits opennow-core and kernel socket buffers. Complete per-session memory remains unmeasured; no currently running OVH v2pop/core was found, and no new GFN session was started.

### 2026-11-05 (Codex, quick receive candidate measurement)
- User requested measuring receive/handoff savings. Sibling protocol isolated ten-flow Linux UDP prototype with real queue/wake primitives shows receive batching11.8% lower CPU for measured receive+consumer path, not complete OpenNOW (1.59845 to1.41060% of one core/flow). Extra queue batching did not beat RX-only. All651000 packets checked, ASan+UBSan validation passes. No OpenNOW protocol/timer/feedback integration or real NIC; no live savings claim. See ../../protocol/docs/v2/receive-batch-experiment-2026-11-05.md for exact bounds/artifacts. No OpenNOW source changes.

### 2026-11-05 (Codex, live receive-batch follow-up)
- User-started OVH session45 confirms Linux video/bundle batching active; whole v2pop9.665%core, receive threads4.366% in30s. Different workload baseline total9.03% is lower, so no measured whole-process win yet. Receive calls/packet totals log only on drop: collect at natural stream end, consider periodic observability before further tuning. Full cross-repo evidence in protocol/docs/v2/ovh-gso-receive-release-2026-11-05.md.

- Natural session45 exit retrieved from uploaded staging log: video1987264 packets/408195 attempts (4.868), bundle321335/356342 (0.902, includes timeouts); no receive fallback logged. Video batching works, bundle has no demonstrated net syscall advantage; whole-process saving still unproven. Preserve this distinction in further tuning.

### 2026-11-05 (Codex, live47 CPU roles corrected)
- Worker name opennow-nvst-video actually runs run_nvst_webrtc_bundle for current nativeRtcOnBundlePort configuration (audio/control); rawvideo is opennow-nvst-mjolnir/run_nvst_udp_receiver. Earlier function-role CPU attribution by name was reversed; totalCPUunchanged. Controls wholev2pop9.548%/9.348%, bundle2.80–2.95%, raw1.55%. Bundle RTCpoll_output41/159sample stacks, SCTP26/159 overlap: supported investigation target, not exactcost/removalproof. Source and rawprofile in sibling protocol/docs/v2/cpu-debug-2026-11-05.md. No code/kernelchanges, all profilersexited, userstreamstillrunning.

### 2026-11-05 (Codex, WebRTC optimization review)
- Reviewed bundle commands/RTC output, feedback/recovery, microphone/HID, raw-audio tap and logging. Existing command sender wakes blocked socket, but feedback/microphone/HID do not share a complete wake/deadline mechanism. str0m do_handle_timeout advances last_now and ICE/SCTP/channel/media state; naive early-timeout removal risks output clock/retransmission behavior.5ms cap also bounds protocol work; no larger sleep or RTC call bypass applied. Raw tap can coexist with encoded media delivery; presence alone is not an exclusive forwarding mode. Logging enablement already cached/formatting gated. Full source-level review and protocol wake-clear candidate results: sibling protocol/docs/v2/cpu-debug-2026-11-05.md. OpenNOW source unchanged; no whole-process saving demonstrated.

### November 3, 2026: the receive thread's cost to the POP, and what the library could hand over in batches (POP CPU tuning round, protocol `docs/v2/pop-tuning-round.md`)

Nothing in this repo was changed in the round. The POP's per stream CPU profile (protocol `docs/notes/findings.md`, 2026-11-03) has the two GFN receive threads at 4.2 percent of a core a stream (`opennow-nvst-mjolnir` 1.5 percent and `opennow-nvst-video` 2.7 percent): one `recvfrom` a packet (19,643 and 3,793 calls in 10 s) and one `on_video_packet` call a packet, each of which takes the POP's relay queue lock and, while the POP's loop is asleep, writes its wake descriptor (250 times a second). Two things the library could do, both ideas for the OpenNOW side and neither measured here: read the video socket with `recvmmsg` and hand the POP the packets of one read in one callback (one lock and one wake for up to eight packets, so the POP's pass count would follow the reads, not the packets; this needs a batch variant of `OpennowGfnBytesFn` in `native/opennow-streamer/crates/opennow-gfn/include/opennow_gfn.h`, a version check on the C ABI and a matching change in the POP's `on_video_packet`), and keep the receive thread's per packet work to the tap call (nothing else moved off it was found). The POP box (`ovh-us-east`) has no Rust toolchain, so a library change cannot be built there; the module build uses the prebuilt `libopennow_gfn.a`. Calls the POP's loop makes into the library every pass (`opennow_gfn_microphone_available` takes `engine.try_lock()` and `text_available` reads the input queue) are cheap, but they mean the loop touches the engine mutex 800 times a second; the POP-side design note `docs/v2/relay-forward-path.md` explains why that is one reason not to put the loop's work under a lock the receive thread takes.

### November 28, 2026: GFN's idle warning was dropped before the POP (Claude, Opus subagent)

`incoming_commands` passed only 0x0101, 0x0102, 0x0109 and 0x0112 to the embedder, so GFN's 0x0103 termination timers, including the type 4 idle warning, never left the library. Production session 4 ended about 250 s after the last real input with no warning in any log. Fixed (`POPSW-39`): 0x0103 is forwarded. 0x0104 and 0x0105 (the implied-type timers) are still dropped; the host was never seen sending them, but if it ever does the POP will be blind again, so a capture that shows them is worth a one-line follow-up.

### 2026-12-09 (Claude, player feedback counters)

- `send_failed` in `nvst_player.rs` counts attempts, not commands: a reliable command that cannot be sent stays queued and is retried every flush (up to 8 per flush), which is why session 30's counter climbed by about 93 a second. It also hides which SCTP error it was. Worth keeping the last send error text per channel and counting errors by kind. Not done.
- `opennow_gfn_set_audio_callback`, `set_control_callback` and `set_player_feedback` still use a blocking `lock()` on the engine, while every send and the new stats call use `try_lock`. A long `handle()` call (session start) can therefore stall those three and make the sends count as `send_busy`. Not measured.
