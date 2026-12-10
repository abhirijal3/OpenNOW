# OpenNOW native streamer

This workspace implements the native GeForce NOW NVST runtime: RTSPS negotiation, the dedicated Mjolnir SRTP video socket, the NVST ICE/DTLS/SCTP bundle used for audio, microphone, RTCP and input, and bounded media queues. It does not implement the browser WebRTC offer/answer or trickle-ICE protocol, and it does not load or redistribute NVIDIA client libraries.

It takes one complete CloudMatch session context from `opennow-core`, reserves its bundle and Mjolnir sockets, and performs OPTIONS, DESCRIBE, SETUP, ANNOUNCE, PLAY, keepalive and TEARDOWN.

## Crates

- `opennow-gfn`: the C interface, built as a static library (`libopennow_gfn.a`, header `crates/opennow-gfn/include/opennow_gfn.h`). It hands every raw GFN video datagram to a C callback before the library processes it, plus access units, Opus audio and engine events, and takes engine commands and input.
- `opennow-streamer-protocol`: session and command DTOs.
- `opennow-streamer-core`: NVST lifecycle, command routing, input submission and event delivery. Encoded video and Opus audio go to an embedder-supplied `MediaConsumer`; input comes in through `Engine::captured_input()`.
- `opennow-streamer-transport`: Mjolnir SRTP plus the NVST-required ICE/DTLS/SCTP, RTCP and input. No platform dependency; it emits whole access units and Opus packets.
- `opennow-streamer-hid`: controller HID encoding.

## Explicit clipboard text (PLAYER-13)

The C ABI exposes `opennow_gfn_text` and `opennow_gfn_text_available` for the
POP's explicit paste operation. Valid 1..65536-byte UTF-8 text is queued through
the existing native Unicode transport after modifier releases; invalid, busy,
and unavailable submissions enqueue nothing. The game needs a focused text
caret. No host clipboard overwrite or automatic Ctrl+V is performed.
See `../../docs/protocol-integration.md` for return values and remaining gaps.
Run `cargo test --manifest-path native/opennow-streamer/Cargo.toml --workspace`
from the repository root; build with `cargo build --release -p opennow-gfn`
using the same manifest. Live GFN acceptance remains unverified.

## Microphone upstream

The native RTSP path requires the server's DESCRIBE to advertise
`x-nv-general.rtcMicOnNativeBundle:1`. Only then, and with microphone opt-in,
ANNOUNCE includes that flag and `x-nv-mic.micSsrcConfig.senderSsrc:1`. The existing
str0m bundle sends Opus payload type 111 on SSRC 1, independently of downlink
audio. This follows the native bundle findings documented in OpenNOW-Mac's
`docs/StreamTransportArchitecture.md` (reference revision `88a09bd68598651b367aa4744e7528da9c074d28`).
Legacy RTSP/UDP microphone carriage is not implemented.

The embedder captures and encodes the microphone itself and hands finished 10 ms Opus frames to `Engine::send_microphone_opus`, after enabling the uplink with `Engine::set_microphone_enabled`. The frame size must match the server's `mic.frameSize:10`: the cloud PC's microphone stays silent when it receives 20 ms frames. The transport queue holds at most five frames and drops old data under load.

## Session liveness and ping

Session liveness follows [OpenNOW-Mac's live-tested keepalive method](https://github.com/OpenCloudGaming/OpenNOW-Mac/blob/90627114383501dd18ef165baa005d9ea603fdf3/GFN/NVST/Rtsp/NvstRtspConnection.swift#L161-L234):
send `GET_PARAMETER` with the RTSP Session header every two seconds over the existing
RTSPS WebSocket, and match the response. A `551 Option Not Supported` response
still completes the keepalive. Some seats do not answer STUN/ICE probes and close the
connection on client WebSocket pings, so those pings are replaced by session-scoped
RTSP keepalives. Server-initiated WebSocket pings are still answered with pongs.

The optional `pingMs` field measures network round-trip time on the active session. It prefers
the nominated ICE candidate pair's measured RTT, then authenticated STUN/NATT replies
on the dedicated video socket or control/audio bundle. RTSPS keepalive response times
are not used: they include application-level request handling and can overstate network latency.
STUN replies must match an outstanding transaction, the peer address, fingerprint, and
message integrity. Each receiver tracks at most 64 probes. ICE statistics only refresh
the sample when the pair's response count changes; rereading old statistics cannot keep
an old measurement alive.

The bundle remembers up to 64 emitted ICE transactions and forwards each authenticated
success response to the ICE library only once. Delayed duplicate replies must not overwrite
the original completion time and turn the age of an old probe into the displayed network RTT.
This does not cap genuine network latency or filter first replies based on their timing.

A keepalive send (video NATT or ping, bundle ICE or NATT) that fails with an interrupted,
would-block or `ENOBUFS` error skips that keepalive instead of stopping the stream; the stream
stops only when sends keep failing for the stream's media timeout, or on any other error
(`nvst_keepalive_send.rs`, logs `keepalive_send_deferred`, `keepalive_send_recovered`,
`keepalive_send_exhausted`, `keepalive_send_failed`; stats lines carry `keepalive_deferred=N`).
Ported from upstream on 2026-12-09, see `../../docs/upstream-sync-2026-12-09.md`.

## Opening RTSPS

`nvst_rtsp_connect.rs` opens the RTSPS WebSocket under one 5 s deadline covering DNS, the TCP connect (500 ms per address) and the TLS and WebSocket handshake, and follows up to 3 redirects. A seat that accepts TCP and then says nothing fails with `nvst-connect-timeout` after 5 s instead of hanging the start. `connect_with_retry` treats that as transient and tries 3 times. Tests are in that file and run on loopback.

## Upstream fixes ported on 2026-12-09

Each is explained with an example and its tests in `../../docs/upstream-sync-2026-12-09.md` (items 13 to 22).

- Video frame header parsed (`parse_gfn_frame_header`): size, extension and TLVs, `MalformedFrameHeader` on a bad header, one-time `frame_header_layout_unexpected` fallback for H.26x. The 0x202 access-unit length only trims zero padding; otherwise the whole frame is kept (`access_unit_length_unused`).
- Discrete input waits in `nvst_input_delivery.rs` (256 messages or 64 KiB) when SCTP is over budget; motion is dropped while it waits; the stream stops only when the queue fills or the channel closes.
- NACKs tracked per packet (at most 2048); overflow asks for a keyframe.
- Reorder and FEC gaps time out from the receive loop's timer (`poll_recovery`), not only on the next packet.
- On the bundle path the video startup timeout and frame watchdog start at PLAY (`video_clock_started at=play`).
- RTSP failures named: `nvst-service-unavailable` (503), `nvst-signaling-forbidden` (401, 403), `nvst-network-failed` (control socket closed or reset), `nvst-signaling-rejected` (other 4xx on upgrade).
- An unsupported `framePacing.feedbackMode` offer is ignored and our mode announced.
- The bundle peer is still `mediaConnectionInfo`; the `bundle-route` log says whether CloudMatch's usage-17 entry differs (`usage17_differs=`).
- GFN's 0x0112 also turns off the library's fallback 0x0203 reports.
- Every bundle exit releases held HID devices and flushes for 50 ms before disconnecting.

## Server features returned in ANNOUNCE

ANNOUNCE hands back `video[0].videoSplitEncodeStripsPerFrame` with the value from DESCRIBE's
signed features section, and nothing when the server did not sign one
(`nvst_rtsp_server_features.rs`, log `rtsp_server_features`). Upstream measured 4K at 120 fps
reaching 120 instead of about 96 with it; not yet seen on our POPs. Details in
`../../docs/upstream-sync-2026-12-09.md`.

## Checks

```sh
cargo fmt --manifest-path native/opennow-streamer/Cargo.toml --all -- --check
cargo clippy --manifest-path native/opennow-streamer/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path native/opennow-streamer/Cargo.toml --workspace
```


## D2 route-MTU negotiation

`POPCTL-9`: the selected player's UDP budget reaches ANNOUNCE via `session.networkTest.measuredDatagramBytes`, with tag-aware alignment and explicit invalid-budget errors. The additive `opennow_gfn_video_datagram_bytes` C ABI reports the actual size for the GCM8 encrypted relay. Run the workspace tests and rebuild `opennow-gfn` before rebuilding the POP. Profile restrictions, results and setup-only getter semantics: `../../docs/protocol-integration.md`, D2 section. No live negotiation proof is implied.
