#![allow(clippy::missing_safety_doc)]

use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc::{self, Receiver};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use opennow_streamer_core::{CapturedInput, CapturedInputQueue, EncodedMediaFrame, Engine, NO_ACTIVE_NVST_SESSION};
use opennow_streamer_protocol::Command;
use serde_json::{Value, json};

const MEDIA_QUEUE_FRAMES: usize = 256;

pub const OPENNOW_GFN_MEDIA_VIDEO: u32 = 0;
pub const OPENNOW_GFN_MEDIA_AUDIO: u32 = 1;

#[repr(C)]
pub struct OpennowGfnMedia {
    pub kind: u32,
    pub data: *const u8,
    pub len: usize,
    pub codec: *const u8,
    pub codec_len: usize,
    pub frame_index: u32,
    pub has_frame_index: u8,
    pub keyframe: u8,
    pub rtp_timestamp: u64,
    pub clock_rate_hz: u32,
    pub received_at_us: u64,
}

#[repr(C)]
pub struct OpennowGfnGamepad {
    pub controller_id: u8,
    pub bitmap: u16,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    pub left_stick_x: i16,
    pub left_stick_y: i16,
    pub right_stick_x: i16,
    pub right_stick_y: i16,
}

pub type OpennowGfnBytesFn = Option<unsafe extern "C" fn(*mut c_void, *const u8, usize)>;
pub type OpennowGfnMediaFn = Option<unsafe extern "C" fn(*mut c_void, *const OpennowGfnMedia)>;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OpennowGfnCallbacks {
    pub user: *mut c_void,
    pub on_video_packet: OpennowGfnBytesFn,
    pub on_media: OpennowGfnMediaFn,
    pub on_event: OpennowGfnBytesFn,
}

#[derive(Clone, Copy)]
struct Callbacks(OpennowGfnCallbacks);

unsafe impl Send for Callbacks {}
unsafe impl Sync for Callbacks {}

impl Callbacks {
    fn video_packet(&self, bytes: &[u8]) {
        if let Some(callback) = self.0.on_video_packet {
            unsafe { callback(self.0.user, bytes.as_ptr(), bytes.len()) };
        }
    }

    fn media(&self, frame: &EncodedMediaFrame) {
        let Some(callback) = self.0.on_media else {
            return;
        };
        let media = OpennowGfnMedia {
            kind: if frame.codec == "opus" {
                OPENNOW_GFN_MEDIA_AUDIO
            } else {
                OPENNOW_GFN_MEDIA_VIDEO
            },
            data: frame.payload.as_ptr(),
            len: frame.payload.len(),
            codec: frame.codec.as_ptr(),
            codec_len: frame.codec.len(),
            frame_index: frame.frame_index.unwrap_or(0),
            has_frame_index: u8::from(frame.frame_index.is_some()),
            keyframe: u8::from(frame.keyframe),
            rtp_timestamp: frame.rtp_timestamp,
            clock_rate_hz: frame.clock_rate_hz,
            received_at_us: frame.received_at_us,
        };
        unsafe { callback(self.0.user, &media) };
    }

    fn event(&self, value: &Value) {
        if let Some(callback) = self.0.on_event {
            let text = value.to_string();
            unsafe { callback(self.0.user, text.as_ptr(), text.len()) };
        }
    }
}

/// What happened to every player command handed to `opennow_gfn_send_control` and
/// `opennow_gfn_send_control_deadline`, counted before the engine is reached so that a busy engine or a
/// missing session shows up too.
/// @rule POPSW-50
#[derive(Default)]
struct SendCounters {
    calls: AtomicU64,
    ok: AtomicU64,
    bad_args: AtomicU64,
    busy: AtomicU64,
    no_engine: AtomicU64,
    no_session: AtomicU64,
    refused: AtomicU64,
}

/// The counters `opennow_gfn_player_feedback_stats` fills in. Every field is cumulative since the handle was created
/// (the queue fields are the values at the moment of the call), so a reader takes differences between two calls.
/// @rule POPSW-50
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OpennowGfnFeedbackStats {
    pub send_calls: u64,
    pub send_ok: u64,
    pub send_bad_args: u64,
    pub send_busy: u64,
    pub send_no_engine: u64,
    pub send_no_session: u64,
    pub send_refused: u64,
    pub player_valid: u64,
    pub player_active: u64,
    pub player_generation: u64,
    pub accepted: u64,
    pub rejected_invalid: u64,
    pub rejected_inactive: u64,
    pub rejected_full: u64,
    pub sent_reliable: u64,
    pub sent_partial: u64,
    pub expired: u64,
    pub send_failed: u64,
    pub queue_depth: u64,
    pub queue_reliable: u64,
}

pub struct OpennowGfn {
    engine: Mutex<Option<Engine>>,
    sends: SendCounters,
    input: Arc<CapturedInputQueue>,
    callbacks: Callbacks,
    workers: Vec<JoinHandle<()>>,
}

impl OpennowGfn {
    /// Runs one player command through the engine and counts how the call ended.
    /// @rule POPSW-50
    fn send_counted(
        &self,
        bytes: *const u8,
        len: usize,
        send: impl FnOnce(&Engine, &[u8]) -> Result<(), String>,
    ) -> i32 {
        let c = &self.sends;
        c.calls.fetch_add(1, Ordering::Relaxed);
        if bytes.is_null() || !(4..=768).contains(&len) {
            c.bad_args.fetch_add(1, Ordering::Relaxed);
            return -1;
        }
        let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
        let Ok(guard) = self.engine.try_lock() else {
            c.busy.fetch_add(1, Ordering::Relaxed);
            return -1;
        };
        let Some(engine) = guard.as_ref() else {
            c.no_engine.fetch_add(1, Ordering::Relaxed);
            return -1;
        };
        match send(engine, bytes) {
            Ok(()) => {
                c.ok.fetch_add(1, Ordering::Relaxed);
                0
            }
            Err(message) => {
                let counter = if message == NO_ACTIVE_NVST_SESSION { &c.no_session } else { &c.refused };
                counter.fetch_add(1, Ordering::Relaxed);
                -1
            }
        }
    }

    /// The counters as `opennow_gfn_player_feedback_stats` reports them.
    /// @rule POPSW-50
    fn feedback_stats(&self) -> OpennowGfnFeedbackStats {
        let c = &self.sends;
        let mut stats = OpennowGfnFeedbackStats {
            send_calls: c.calls.load(Ordering::Relaxed),
            send_ok: c.ok.load(Ordering::Relaxed),
            send_bad_args: c.bad_args.load(Ordering::Relaxed),
            send_busy: c.busy.load(Ordering::Relaxed),
            send_no_engine: c.no_engine.load(Ordering::Relaxed),
            send_no_session: c.no_session.load(Ordering::Relaxed),
            send_refused: c.refused.load(Ordering::Relaxed),
            ..OpennowGfnFeedbackStats::default()
        };
        let Ok(guard) = self.engine.try_lock() else { return stats; };
        let Some(p) = guard.as_ref().and_then(Engine::player_feedback_counts) else { return stats; };
        stats.player_valid = 1;
        stats.player_active = p.active;
        stats.player_generation = p.generation;
        stats.accepted = p.accepted;
        stats.rejected_invalid = p.rejected_invalid;
        stats.rejected_inactive = p.rejected_inactive;
        stats.rejected_full = p.rejected_full;
        stats.sent_reliable = p.sent_reliable;
        stats.sent_partial = p.sent_partial;
        stats.expired = p.expired;
        stats.send_failed = p.send_failed;
        stats.queue_depth = p.queue_depth;
        stats.queue_reliable = p.queue_reliable;
        stats
    }
}

fn spawn_media_worker(frames: Receiver<EncodedMediaFrame>, callbacks: Callbacks) -> JoinHandle<()> {
    thread::Builder::new()
        .name("opennow-gfn-media".to_owned())
        .spawn(move || {
            for frame in frames {
                callbacks.media(&frame);
            }
        })
        .expect("spawn opennow-gfn-media")
}

fn spawn_event_worker(events: Receiver<Value>, callbacks: Callbacks) -> JoinHandle<()> {
    thread::Builder::new()
        .name("opennow-gfn-events".to_owned())
        .spawn(move || {
            for event in events {
                callbacks.event(&event);
            }
        })
        .expect("spawn opennow-gfn-events")
}

fn push_input(gfn: *mut OpennowGfn, input: CapturedInput) -> i32 {
    match unsafe { gfn.as_ref() } {
        Some(gfn) => {
            gfn.input.push(input);
            0
        }
        None => -1,
    }
}

/// @rule PLAYER-13: Clipboard text uses the existing bounded native Unicode queue; no host paste key.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_text(
    gfn: *mut OpennowGfn, bytes: *const u8, len: usize,
) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    if bytes.is_null() || len == 0 || len > opennow_streamer_protocol::text_input::MAX_TEXT_BYTES {
        return -1;
    }
    let bytes = unsafe { std::slice::from_raw_parts(bytes, len) };
    if gfn.input.submit_text(bytes).is_ok() { 0 } else { -1 }
}

/// @rule PLAYER-13: Reports input-channel readiness, not acknowledgement by a game's text box.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_text_available(gfn: *mut OpennowGfn) -> i32 {
    match unsafe { gfn.as_ref() } {
        Some(gfn) => i32::from(gfn.input.text_available()),
        None => -1,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_create(
    callbacks: *const OpennowGfnCallbacks,
) -> *mut OpennowGfn {
    let Some(callbacks) = (unsafe { callbacks.as_ref() }) else {
        return ptr::null_mut();
    };
    let callbacks = Callbacks(*callbacks);
    let (media_sender, media_receiver) = mpsc::sync_channel(MEDIA_QUEUE_FRAMES);
    let (event_sender, event_receiver) = mpsc::channel();
    let mut engine = Engine::with_media_consumer(event_sender, media_sender);
    if callbacks.0.on_video_packet.is_some() {
        let tap = callbacks;
        engine = engine.with_raw_video_tap(Arc::new(move |bytes: &[u8]| tap.video_packet(bytes)));
    }
    let input = engine.captured_input();
    let workers = vec![
        spawn_media_worker(media_receiver, callbacks),
        spawn_event_worker(event_receiver, callbacks),
    ];
    Box::into_raw(Box::new(OpennowGfn {
        engine: Mutex::new(Some(engine)),
        sends: SendCounters::default(),
        input,
        callbacks,
        workers,
    }))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_command(
    gfn: *mut OpennowGfn,
    json: *const u8,
    len: usize,
) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else {
        return -1;
    };
    if json.is_null() {
        return -1;
    }
    let bytes = unsafe { std::slice::from_raw_parts(json, len) };
    let Ok(command) = serde_json::from_slice::<Command>(bytes) else {
        return -1;
    };
    let responses = {
        let mut engine = gfn
            .engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match engine.as_mut() {
            Some(engine) => engine.handle(command).0,
            None => return -1,
        }
    };
    for response in &responses {
        gfn.callbacks.event(response);
    }
    0
}

pub type OpennowGfnAudioFn = Option<unsafe extern "C" fn(*mut c_void, *const u8, usize, *const u8, *const u8, u8)>;
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_set_audio_callback(gfn: *mut OpennowGfn,
    callback: OpennowGfnAudioFn, user: *mut c_void) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    let mut guard = gfn.engine.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(engine) = guard.as_mut() else { return -1; };
    let cookie = user as usize;
    engine.set_raw_audio_tap(callback.map(|cb| -> opennow_streamer_core::RawAudioTap {
        Arc::new(move |bytes, keys| unsafe { cb(cookie as *mut c_void, bytes.as_ptr(), bytes.len(), keys.key.as_ptr(), keys.salt.as_ptr(), keys.profile) })
    }));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_set_control_callback(
    gfn: *mut OpennowGfn, callback: OpennowGfnBytesFn, user: *mut c_void,
) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    let mut guard = gfn.engine.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(engine) = guard.as_mut() else { return -1; };
    let cookie = user as usize;
    engine.set_raw_control_tap(callback.map(|cb| -> opennow_streamer_core::RawPacketTap {
        Arc::new(move |bytes| unsafe { cb(cookie as *mut c_void, bytes.as_ptr(), bytes.len()) })
    }));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_set_player_feedback(gfn: *mut OpennowGfn, enabled: u8) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    let guard = gfn.engine.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match guard.as_ref().and_then(|e| e.set_player_feedback(enabled != 0).ok()) {
        Some(()) => 0, None => -1,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_send_control(gfn: *mut OpennowGfn, bytes: *const u8, len: usize) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    gfn.send_counted(bytes, len, |e, b| e.send_native_control(b))
}

/// Returns the negotiated whole video UDP size, or zero until a supported relay session is prepared.
/// @rule POPCTL-9
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_video_datagram_bytes(gfn: *mut OpennowGfn) -> u16 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return 0; };
    let guard = gfn.engine.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.as_ref().and_then(|engine| engine.native_video_datagram_bytes()).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_player_profile(gfn:*mut OpennowGfn, out:*mut u8, cap:usize)->i32 {
    let Some(gfn) = (unsafe {gfn.as_ref()}) else {return -1};
    if out.is_null() || cap<40 {return -1}
    let Ok(guard) = gfn.engine.try_lock() else {return -1};
    let Some(profile) = guard.as_ref().and_then(|e|e.native_player_profile()) else {return -1};
    unsafe {std::ptr::copy_nonoverlapping(profile.as_ptr(),out,40)};40
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_player_timing(gfn:*mut OpennowGfn, out:*mut u8, cap:usize)->i32 {
    let Some(gfn) = (unsafe {gfn.as_ref()}) else {return -1};
    if out.is_null() || cap<12 {return -1}
    let Ok(guard) = gfn.engine.try_lock() else {return -1};
    let Some(bytes) = guard.as_ref().and_then(|e|e.native_player_timing()) else {return -1};
    unsafe {std::ptr::copy_nonoverlapping(bytes.as_ptr(),out,12)};12
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_upstream_rtt_us(gfn: *mut OpennowGfn) -> u32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return 0; };
    let Ok(guard) = gfn.engine.try_lock() else { return 0; };
    guard.as_ref().and_then(|e| e.upstream_rtt_us()).unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_send_control_deadline(gfn: *mut OpennowGfn,
    bytes: *const u8, len: usize, lifetime_us: u32) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    gfn.send_counted(bytes, len, |e, b| e.send_native_control_deadline(b, lifetime_us))
}

/// Fills `out` with the player feedback counters: what the POP handed to `opennow_gfn_send_control` and
/// `opennow_gfn_send_control_deadline` and how each call ended, then what the player's queue did with the accepted
/// commands. The send counters never need the engine. The player counters need it for an instant and are read with a
/// try-lock, so `player_valid` is 0 when the engine was busy or has no session yet, and those fields are then zero.
/// Returns 0 when `out` was filled, -1 for a NULL handle or NULL `out`.
/// @rule POPSW-50
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_player_feedback_stats(gfn: *mut OpennowGfn, out: *mut OpennowGfnFeedbackStats) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    let Some(out) = (unsafe { out.as_mut() }) else { return -1; };
    *out = gfn.feedback_stats();
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_microphone_available(gfn: *mut OpennowGfn) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    let Ok(guard) = gfn.engine.try_lock() else { return -1; };
    i32::from(guard.as_ref().is_some_and(|engine| engine.microphone_available()))
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_microphone_enable(gfn: *mut OpennowGfn, enabled: u8) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    let Ok(guard) = gfn.engine.try_lock() else { return -1; };
    match guard.as_ref().and_then(|engine| engine.set_microphone_enabled(enabled != 0).ok()) {
        Some(()) => 0, None => -1,
    }
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_microphone_opus(gfn: *mut OpennowGfn, opus: *const u8,
    len: usize, rtp_timestamp: u32) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    if opus.is_null() || !(1..=1275).contains(&len) { return -1; }
    let Ok(guard) = gfn.engine.try_lock() else { return -1; };
    let payload = unsafe { std::slice::from_raw_parts(opus, len) }.to_vec();
    match guard.as_ref().and_then(|engine| engine.send_microphone_opus(payload, rtp_timestamp).ok()) {
        Some(()) => 0, None => -1,
    }
}

fn push_input_at(gfn: *mut OpennowGfn, input: CapturedInput, timestamp_us: u64) -> i32 {
    let Some(gfn) = (unsafe { gfn.as_ref() }) else { return -1; };
    gfn.input.push_sample(opennow_streamer_core::CapturedInputSample {
        input, captured_at: std::time::Instant::now(), source_timestamp_us: Some(timestamp_us),
    });
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_key_at(gfn: *mut OpennowGfn, virtual_key: u16, modifiers: u16,
    pressed: u8, timestamp_us: u64) -> i32 {
    push_input_at(gfn, CapturedInput::Key { virtual_key, modifiers, pressed: pressed != 0 }, timestamp_us)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_move_at(gfn: *mut OpennowGfn, delta_x: i16, delta_y: i16,
    timestamp_us: u64) -> i32 {
    push_input_at(gfn, CapturedInput::MouseMove { delta_x, delta_y }, timestamp_us)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_abs_at(gfn: *mut OpennowGfn, x: u16, y: u16,
    width: u16, height: u16, timestamp_us: u64) -> i32 {
    push_input_at(gfn, CapturedInput::MouseAbsolute { x, y, width, height }, timestamp_us)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_button_at(gfn: *mut OpennowGfn, button: u8,
    pressed: u8, timestamp_us: u64) -> i32 {
    push_input_at(gfn, CapturedInput::MouseButton { button, pressed: pressed != 0 }, timestamp_us)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_wheel_at(gfn: *mut OpennowGfn, delta_x: i16,
    delta_y: i16, timestamp_us: u64) -> i32 {
    push_input_at(gfn, CapturedInput::MouseWheel { delta_x, delta_y }, timestamp_us)
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_gamepad_at(gfn: *mut OpennowGfn, pad: *const OpennowGfnGamepad,
    timestamp_us: u64) -> i32 {
    let Some(pad) = (unsafe { pad.as_ref() }) else { return -1; };
    push_input_at(gfn, CapturedInput::Gamepad { controller_id: pad.controller_id, bitmap: pad.bitmap,
        buttons: pad.buttons, left_trigger: pad.left_trigger, right_trigger: pad.right_trigger,
        left_stick_x: pad.left_stick_x, left_stick_y: pad.left_stick_y,
        right_stick_x: pad.right_stick_x, right_stick_y: pad.right_stick_y }, timestamp_us)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_key(
    gfn: *mut OpennowGfn,
    virtual_key: u16,
    modifiers: u16,
    pressed: u8,
) -> i32 {
    push_input(
        gfn,
        CapturedInput::Key {
            virtual_key,
            modifiers,
            pressed: pressed != 0,
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_move(
    gfn: *mut OpennowGfn,
    delta_x: i16,
    delta_y: i16,
) -> i32 {
    push_input(gfn, CapturedInput::MouseMove { delta_x, delta_y })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_abs(
    gfn: *mut OpennowGfn,
    x: u16,
    y: u16,
    width: u16,
    height: u16,
) -> i32 {
    push_input(
        gfn,
        CapturedInput::MouseAbsolute {
            x,
            y,
            width,
            height,
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_button(
    gfn: *mut OpennowGfn,
    button: u8,
    pressed: u8,
) -> i32 {
    push_input(
        gfn,
        CapturedInput::MouseButton {
            button,
            pressed: pressed != 0,
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_mouse_wheel(
    gfn: *mut OpennowGfn,
    delta_x: i16,
    delta_y: i16,
) -> i32 {
    push_input(gfn, CapturedInput::MouseWheel { delta_x, delta_y })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_gamepad(
    gfn: *mut OpennowGfn,
    pad: *const OpennowGfnGamepad,
) -> i32 {
    let Some(pad) = (unsafe { pad.as_ref() }) else {
        return -1;
    };
    push_input(
        gfn,
        CapturedInput::Gamepad {
            controller_id: pad.controller_id,
            bitmap: pad.bitmap,
            buttons: pad.buttons,
            left_trigger: pad.left_trigger,
            right_trigger: pad.right_trigger,
            left_stick_x: pad.left_stick_x,
            left_stick_y: pad.left_stick_y,
            right_stick_x: pad.right_stick_x,
            right_stick_y: pad.right_stick_y,
        },
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn opennow_gfn_destroy(gfn: *mut OpennowGfn) {
    if gfn.is_null() {
        return;
    }
    let gfn = unsafe { Box::from_raw(gfn) };
    let engine = gfn
        .engine
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(mut engine) = engine {
        if let Ok(command) =
            serde_json::from_value::<Command>(json!({"id":"destroy","type":"shutdown"}))
        {
            engine.handle(command);
        }
        drop(engine);
    }
    for worker in gfn.workers {
        let _ = worker.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct Seen {
        events: StdMutex<Vec<Value>>,
    }

    unsafe extern "C" fn record_event(user: *mut c_void, bytes: *const u8, len: usize) {
        let seen = unsafe { &*(user as *const Seen) };
        let text = unsafe { std::slice::from_raw_parts(bytes, len) };
        seen.events
            .lock()
            .unwrap()
            .push(serde_json::from_slice(text).unwrap());
    }

    fn callbacks(seen: &Seen) -> OpennowGfnCallbacks {
        OpennowGfnCallbacks {
            user: seen as *const Seen as *mut c_void,
            on_video_packet: None,
            on_media: None,
            on_event: Some(record_event),
        }
    }

    #[test]
    // @rule PLAYER-13
    fn clipboard_text_abi_checks_bounds_readiness_and_busy_without_partial_enqueue() {
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        let input = unsafe { &*gfn }.input.clone();
        unsafe {
            assert_eq!(opennow_gfn_text_available(ptr::null_mut()), -1);
            assert_eq!(opennow_gfn_text_available(gfn), 0);
            assert_eq!(opennow_gfn_text(gfn, b"paste".as_ptr(), 5), -1);
            input.set_text_ready(1, true);
            assert_eq!(opennow_gfn_text_available(gfn), 1);
            assert_eq!(opennow_gfn_text(ptr::null_mut(), b"x".as_ptr(), 1), -1);
            assert_eq!(opennow_gfn_text(gfn, ptr::null(), 1), -1);
            for len in [0, 65537, usize::MAX] {
                assert_eq!(opennow_gfn_text(gfn, b"x".as_ptr(), len), -1);
            }
            for bytes in [&b"a\0b"[..], &[0xff][..]] {
                assert_eq!(opennow_gfn_text(gfn, bytes.as_ptr(), bytes.len()), -1);
            }
            assert!(input.take_sample().is_none());
            let bytes = "café 世界 🦫\n".as_bytes();
            assert_eq!(opennow_gfn_text(gfn, bytes.as_ptr(), bytes.len()), 0);
            assert_eq!(opennow_gfn_text(gfn, b"other".as_ptr(), 5), -1);
            for vk in [0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0x5b, 0x5c] {
                assert_eq!(input.take_sample().unwrap().input,
                    CapturedInput::Key { virtual_key: vk, modifiers: 0, pressed: false });
            }
            let CapturedInput::Text(text) = input.take_sample().unwrap().input else { panic!("text missing"); };
            assert_eq!(text.as_str().as_bytes(), bytes);
            assert!(input.take_sample().is_none());
            input.set_text_ready(2, false);
            assert!(text.is_cancelled());
            assert_eq!(opennow_gfn_text(gfn, bytes.as_ptr(), bytes.len()), -1);
            drop(text);
            input.set_text_ready(3, true);
            let max = vec![b'x'; 65536];
            assert_eq!(opennow_gfn_text(gfn, max.as_ptr(), max.len()), 0);
            input.set_text_ready(4, false);
            assert!(input.take_sample().is_some()); // harmless releases may remain
            input.clear();
            input.set_text_ready(5, true);
            for vk in 0..248 {
                input.push(CapturedInput::Key { virtual_key: vk, modifiers: 0, pressed: true });
            }
            assert_eq!(opennow_gfn_text(gfn, b"full".as_ptr(), 4), -1);
            for vk in 0..248 {
                assert_eq!(input.take_sample().unwrap().input,
                    CapturedInput::Key { virtual_key: vk, modifiers: 0, pressed: true });
            }
            assert!(input.take_sample().is_none());
            assert_eq!(opennow_gfn_text(gfn, b"retry".as_ptr(), 5), 0);
            opennow_gfn_destroy(gfn);
        }
    }

    #[test]
    fn player_timing_abi_rejects_missing_session_and_small_output_without_writes() {
        let seen=Seen::default();let gfn=unsafe {opennow_gfn_create(&callbacks(&seen))};assert!(!gfn.is_null());
        let mut out=[0xa5u8;12];
        unsafe {
            assert_eq!(opennow_gfn_player_timing(ptr::null_mut(),out.as_mut_ptr(),12),-1);
            assert_eq!(opennow_gfn_player_timing(gfn,ptr::null_mut(),12),-1);
            assert_eq!(opennow_gfn_player_timing(gfn,out.as_mut_ptr(),11),-1);
            assert_eq!(opennow_gfn_player_timing(gfn,out.as_mut_ptr(),12),-1);
            opennow_gfn_destroy(gfn);
        }
        assert_eq!(out,[0xa5u8;12]);
    }

    #[test]
    fn timed_input_abi_keeps_each_producer_timestamp_and_null_is_rejected() {
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        assert!(!gfn.is_null());
        let pad = OpennowGfnGamepad { controller_id: 0, bitmap: 1, buttons: 0,
            left_trigger: 10, right_trigger: 20, left_stick_x: 1, left_stick_y: 2,
            right_stick_x: 3, right_stick_y: 4 };
        unsafe {
            assert_eq!(opennow_gfn_key_at(gfn, 0x41, 0, 1, 1001), 0);
            assert_eq!(opennow_gfn_mouse_move_at(gfn, 2, -3, 1002), 0);
            assert_eq!(opennow_gfn_mouse_abs_at(gfn, 10, 20, 100, 100, 1003), 0);
            assert_eq!(opennow_gfn_mouse_button_at(gfn, 1, 1, 1004), 0);
            assert_eq!(opennow_gfn_mouse_wheel_at(gfn, 0, 120, 1005), 0);
            assert_eq!(opennow_gfn_gamepad_at(gfn, &pad, 1006), 0);
            assert_eq!(opennow_gfn_key_at(ptr::null_mut(), 0x41, 0, 1, 1), -1);
            assert_eq!(opennow_gfn_mouse_move_at(ptr::null_mut(), 1, 1, 1), -1);
            assert_eq!(opennow_gfn_mouse_abs_at(ptr::null_mut(), 1, 1, 10, 10, 1), -1);
            assert_eq!(opennow_gfn_mouse_button_at(ptr::null_mut(), 1, 1, 1), -1);
            assert_eq!(opennow_gfn_mouse_wheel_at(ptr::null_mut(), 0, 1, 1), -1);
            assert_eq!(opennow_gfn_gamepad_at(gfn, ptr::null(), 1), -1);
        }
        let input = unsafe { &*gfn }.input.clone();
        for ts in 1001..=1006 { assert_eq!(input.take_sample().unwrap().source_timestamp_us, Some(ts)); }
        unsafe { opennow_gfn_destroy(gfn) };
    }

    #[test]
    fn hello_answers_through_the_event_callback() {
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        assert!(!gfn.is_null());
        let hello = br#"{"id":"1","type":"hello","protocolVersion":7}"#;
        assert_eq!(
            unsafe { opennow_gfn_command(gfn, hello.as_ptr(), hello.len()) },
            0
        );
        unsafe { opennow_gfn_destroy(gfn) };
        let events = seen.events.lock().unwrap();
        let reply = events
            .iter()
            .find(|event| event["id"] == "1")
            .expect("hello reply");
        assert_eq!(reply["type"], "ready");
    }

    #[test]
    fn malformed_commands_and_null_handles_are_rejected() {
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        let broken = b"{not json";
        assert_eq!(
            unsafe { opennow_gfn_command(gfn, broken.as_ptr(), broken.len()) },
            -1
        );
        assert_eq!(unsafe { opennow_gfn_command(gfn, ptr::null(), 0) }, -1);
        assert_eq!(unsafe { opennow_gfn_key(ptr::null_mut(), 0x41, 0, 1) }, -1);
        assert_eq!(unsafe { opennow_gfn_gamepad(gfn, ptr::null()) }, -1);
        assert!(unsafe { opennow_gfn_create(ptr::null()) }.is_null());
        unsafe { opennow_gfn_destroy(gfn) };
        unsafe { opennow_gfn_destroy(ptr::null_mut()) };
    }

    #[test]
    fn microphone_abi_rejects_invalid_and_unnegotiated_source() {
        let seen=Seen::default();
        let gfn=unsafe {opennow_gfn_create(&callbacks(&seen))};
        let opus=[0xf8,0xff,0xfe];
        assert_eq!(unsafe {opennow_gfn_microphone_available(std::ptr::null_mut())},-1);
        assert_eq!(unsafe {opennow_gfn_microphone_enable(std::ptr::null_mut(),1)},-1);
        assert_eq!(unsafe {opennow_gfn_microphone_opus(std::ptr::null_mut(),opus.as_ptr(),3,0)},-1);
        assert_eq!(unsafe {opennow_gfn_microphone_available(gfn)},0);
        assert_eq!(unsafe {opennow_gfn_microphone_enable(gfn,1)},-1);
        for len in [0,1276,usize::MAX] { assert_eq!(unsafe {opennow_gfn_microphone_opus(gfn,opus.as_ptr(),len,0)},-1); }
        assert_eq!(unsafe {opennow_gfn_microphone_opus(gfn,std::ptr::null(),3,0)},-1);
        assert_eq!(unsafe {opennow_gfn_microphone_opus(gfn,opus.as_ptr(),3,960)},-1);
        unsafe {opennow_gfn_destroy(gfn)};
    }

    #[test]
    fn input_calls_reach_the_engine_queue() {
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        let input = Arc::clone(&unsafe { &*gfn }.input);
        assert_eq!(unsafe { opennow_gfn_key(gfn, 0x41, 0, 1) }, 0);
        assert_eq!(unsafe { opennow_gfn_mouse_move(gfn, 24, -24) }, 0);
        assert_eq!(
            input.take(),
            Some(CapturedInput::Key {
                virtual_key: 0x41,
                modifiers: 0,
                pressed: true
            })
        );
        assert_eq!(
            input.take(),
            Some(CapturedInput::MouseMove {
                delta_x: 24,
                delta_y: -24
            })
        );
        unsafe { opennow_gfn_destroy(gfn) };
    }
    #[test]
    fn d2_opennow_gfn_video_datagram_bytes_is_unavailable_before_negotiation() {
        assert_eq!(unsafe { opennow_gfn_video_datagram_bytes(ptr::null_mut()) }, 0);
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        assert_eq!(unsafe { opennow_gfn_video_datagram_bytes(gfn) }, 0);
        unsafe { opennow_gfn_destroy(gfn) };
    }

    fn invalidation() -> Vec<u8> {
        [vec![0x01, 0x03, 24, 0], vec![0; 24]].concat()
    }

    fn stats_of(gfn: *mut OpennowGfn) -> OpennowGfnFeedbackStats {
        let mut stats = OpennowGfnFeedbackStats::default();
        assert_eq!(unsafe { opennow_gfn_player_feedback_stats(gfn, &mut stats) }, 0);
        stats
    }

    /// POPSW-50: the protocol POP reads the struct with the header's layout, 20 packed u64 fields with the first player
    /// field at index 7 and the last at index 19, and checks the same numbers when it compiles.
    #[test]
    fn popsw_50_the_stats_struct_is_twenty_packed_u64_fields() {
        assert_eq!(std::mem::size_of::<OpennowGfnFeedbackStats>(), 20 * 8);
        assert_eq!(std::mem::offset_of!(OpennowGfnFeedbackStats, player_valid), 7 * 8);
        assert_eq!(std::mem::offset_of!(OpennowGfnFeedbackStats, queue_reliable), 19 * 8);
    }

    /// POPSW-50: a NULL handle or a NULL output is refused, and a fresh handle reports all zero.
    #[test]
    fn popsw_50_stats_refuse_null_and_start_at_zero() {
        let mut stats = OpennowGfnFeedbackStats::default();
        assert_eq!(unsafe { opennow_gfn_player_feedback_stats(ptr::null_mut(), &mut stats) }, -1);
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        assert_eq!(unsafe { opennow_gfn_player_feedback_stats(gfn, ptr::null_mut()) }, -1);
        assert_eq!(stats_of(gfn), OpennowGfnFeedbackStats::default());
        unsafe { opennow_gfn_destroy(gfn) };
    }

    /// POPSW-50: a send before any session, with bad arguments, or while the engine lock is held is counted under
    /// its own reason, on both send functions, and the player fields stay invalid while the engine is out of reach.
    #[test]
    fn popsw_50_sends_that_never_reach_the_queue_are_counted_by_reason() {
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        let bytes = invalidation();
        unsafe {
            assert_eq!(opennow_gfn_send_control(gfn, bytes.as_ptr(), bytes.len()), -1);
            assert_eq!(opennow_gfn_send_control_deadline(gfn, bytes.as_ptr(), bytes.len(), 1000), -1);
            assert_eq!(opennow_gfn_send_control(gfn, ptr::null(), 24), -1);
            assert_eq!(opennow_gfn_send_control(gfn, bytes.as_ptr(), 3), -1);
            assert_eq!(opennow_gfn_send_control(gfn, bytes.as_ptr(), 769), -1);
        }
        let held = unsafe { &*gfn }.engine.lock().unwrap();
        unsafe { assert_eq!(opennow_gfn_send_control(gfn, bytes.as_ptr(), bytes.len()), -1) };
        let busy = stats_of(gfn);
        drop(held);
        assert_eq!(busy.player_valid, 0);
        let stats = stats_of(gfn);
        assert_eq!(stats.player_valid, 0);
        assert_eq!(
            (stats.send_calls, stats.send_ok, stats.send_bad_args, stats.send_busy, stats.send_no_engine, stats.send_no_session, stats.send_refused),
            (6, 0, 3, 1, 0, 2, 0)
        );
        unsafe { opennow_gfn_destroy(gfn) };
    }

    /// POPSW-50: session 30 (2026-12-09, vultr-bom-1) had Mumbai's sends to GFN fail at about 93 a second for a long
    /// stretch with no reason logged. With the reliable channel stuck the queue fills to 64 and every later send is
    /// refused. Through the C interface the stats must show 64 accepted, the refusals counted as full, the queue depth
    /// at 64, and sends ok fewer than sends attempted, which is what the POP will put in `relay_counters`.
    #[test]
    fn popsw_50_stuck_channel_through_the_c_interface_shows_full_queue_and_refusals() {
        let seen = Seen::default();
        let gfn = unsafe { opennow_gfn_create(&callbacks(&seen)) };
        unsafe { &*gfn }.engine.lock().unwrap().as_mut().unwrap().attach_idle_player_feedback();
        let bytes = invalidation();
        unsafe {
            assert_eq!(opennow_gfn_send_control(gfn, bytes.as_ptr(), bytes.len()), -1);
            assert_eq!(opennow_gfn_set_player_feedback(gfn, 1), 0);
            for _ in 0..64 {
                assert_eq!(opennow_gfn_send_control(gfn, bytes.as_ptr(), bytes.len()), 0);
            }
            for _ in 0..30 {
                assert_eq!(opennow_gfn_send_control(gfn, bytes.as_ptr(), bytes.len()), -1);
            }
        }
        let stats = stats_of(gfn);
        assert_eq!(stats.player_valid, 1);
        assert_eq!((stats.player_active, stats.queue_depth, stats.queue_reliable), (1, 64, 64));
        assert_eq!((stats.send_calls, stats.send_ok, stats.send_refused), (95, 64, 31));
        assert_eq!((stats.accepted, stats.rejected_full, stats.rejected_inactive, stats.rejected_invalid), (64, 30, 1, 0));
        assert_eq!((stats.sent_reliable, stats.sent_partial, stats.send_failed, stats.expired), (0, 0, 0, 0));
        assert!(stats.send_ok < stats.send_calls);
        unsafe { opennow_gfn_destroy(gfn) };
    }
}
