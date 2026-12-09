use serde_json::{Value, json};

const STREAMER_PROTOCOL_VERSION: u64 = 7;

#[derive(Clone, Debug)]
pub struct StreamerError {
    pub code: &'static str,
    pub message: String,
}

pub struct StreamerService;

impl StreamerService {
    pub fn new() -> Self {
        Self
    }

    pub fn validate_codec(&self, settings: &Value) -> Result<(), StreamerError> {
        if settings["enableHdr"].as_bool() == Some(true) {
            return Err(invalid(
                "HDR requires current embedded window output capabilities",
            ));
        }
        let requested = settings["codec"]
            .as_str()
            .unwrap_or("auto")
            .trim()
            .to_ascii_lowercase();
        normalize_codec_name(&requested).ok_or_else(|| invalid("Unknown video codec"))?;
        Ok(())
    }

    /// The in-process Qt streamer, not a separately installed executable, owns the usable
    /// decode/presentation capabilities. Resolve Auto before asking CloudMatch for a seat.
    pub fn embedded_session_settings(
        settings: &Value,
        capabilities: &Value,
    ) -> Result<Value, StreamerError> {
        if capabilities["protocolVersion"].as_u64() != Some(STREAMER_PROTOCOL_VERSION) {
            return Err(invalid(
                "Embedded streamer capabilities are missing or incompatible",
            ));
        }
        let hdr = settings["enableHdr"].as_bool() == Some(true);
        if hdr && capabilities["nativeHdrSupported"].as_bool() != Some(true) {
            return Err(invalid(
                "HDR requires an active HDR-capable window output. Disable HDR or select a supported display.",
            ));
        }
        let requested_backend = requested_embedded_backend(settings);
        let software_requested = matches!(requested_backend.as_str(), "software" | "ffmpeg");
        if hdr && software_requested {
            return Err(invalid(
                "HDR requires a 10-bit hardware decoder; software decoding is not supported",
            ));
        }
        let requested_color = settings["colorQuality"].as_str().unwrap_or("8bit_420");
        if software_requested && requested_color != "8bit_420" {
            return Err(invalid(
                "Software decoding presents 8-bit 4:2:0 SDR only. Select 8-bit 4:2:0 in Stream settings or a hardware backend.",
            ));
        }
        let software_available = capabilities["videoBackends"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|backend| {
                matches!(backend["backend"].as_str(), Some("software" | "ffmpeg"))
                    && backend["available"].as_bool() == Some(true)
            });
        let mut selected = capabilities.clone();
        let backends = selected["videoBackends"]
            .as_array_mut()
            .ok_or_else(|| invalid("Embedded streamer did not report video backends"))?;
        for backend in backends.iter_mut() {
            let name = backend["backend"].as_str().unwrap_or("");
            let matches = if software_requested {
                matches!(name, "software" | "ffmpeg")
            } else {
                !matches!(name, "software" | "ffmpeg")
                    && (requested_backend == "auto"
                        || requested_backend == name
                        || (requested_backend == "nvdec" && name == "cuda"))
            };
            if !matches {
                backend["available"] = json!(false);
            }
        }
        if !backends
            .iter()
            .any(|backend| backend["available"].as_bool() == Some(true))
        {
            let message = if software_requested {
                format!(
                    "The FFmpeg software decoder is unavailable for the requested {requested_color} profile. Select Auto in Stream settings, or export diagnostics for backend probe failures."
                )
            } else if requested_backend != "auto" {
                let mut message = format!(
                    "The {} backend is unavailable for embedded streaming on this device. Select Auto in Stream settings.",
                    crate::diagnostics::runtime_failure_reason(&requested_backend)
                );
                let evidence = crate::diagnostics::native_runtime_evidence(capabilities);
                if let Some(reason) = evidence["videoBackends"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|backend| {
                        backend["backend"] == requested_backend
                            || (requested_backend == "nvdec" && backend["backend"] == "cuda")
                    })
                    .and_then(|backend| backend["reason"].as_str())
                    .filter(|reason| !reason.is_empty())
                {
                    message.push_str(&format!(" {reason}"));
                }
                if let Some(hint) = hybrid_gpu_hint(capabilities) {
                    message.push(' ');
                    message.push_str(&hint);
                }
                message.chars().take(480).collect()
            } else if let Some(message) = hybrid_gpu_message(capabilities) {
                message
            } else if software_available {
                "No hardware video backend is available for embedded streaming on this device. Select Software (CPU) to decode on the CPU, or export diagnostics for probe failures.".to_owned()
            } else {
                "No hardware video backend is available for embedded streaming on this device. Check the hardware drivers and export diagnostics for backend probe failures.".to_owned()
            };
            return Err(StreamerError {
                code: "streamer_backend_unavailable",
                message,
            });
        }
        let videotoolbox = backends.iter().any(|backend| {
            backend["backend"] == "videotoolbox"
                && backend["platform"] == "macos"
                && backend["available"].as_bool() == Some(true)
        });
        let color = match (hdr, settings["colorQuality"].as_str().unwrap_or("8bit_420")) {
            (true, "8bit_444" | "10bit_444") => "10bit_444",
            (true, _) => "10bit_420",
            (false, color) => color,
        };
        if videotoolbox
            && !matches!(color, "8bit_420" | "10bit_420")
            && !backends.iter().any(|backend| {
                backend["backend"] == "videotoolbox"
                    && backend["available"].as_bool() == Some(true)
                    && backend["codecs"].as_array().is_some_and(|codecs| {
                        codecs.iter().any(|codec| {
                            codec["available"].as_bool() == Some(true)
                                && normalize_codec_name(codec["codec"].as_str().unwrap_or(""))
                                    == Some("h265")
                                && codec["colorQualities"].as_array().is_some_and(|qualities| {
                                    qualities
                                        .iter()
                                        .any(|quality| quality.as_str() == Some(color))
                                })
                        })
                    })
            })
        {
            return Err(StreamerError {
                code: "streamer_color_unavailable",
                message: "The macOS hardware decoder does not support the requested 4:4:4 profile. Select 4:2:0 in Stream settings.".to_owned(),
            });
        }
        for backend in backends.iter_mut() {
            let requires_profiles = hdr
                || backend["backend"] == "vulkan"
                || backend["platform"] == "linux"
                || backend["backend"] == "videotoolbox";
            for codec in backend["codecs"].as_array_mut().into_iter().flatten() {
                let hdr_supported = codec
                    .get("hdrSupported")
                    .map(|value| value.as_bool().unwrap_or(false));
                let wire_supported =
                    codec_supports_color_quality(codec["codec"].as_str().unwrap_or(""), color);
                let supported = wire_supported
                    && (!hdr || hdr_supported != Some(false))
                    && (!hdr
                        || match codec.get("hdrColorQualities") {
                            Some(qualities) => qualities.as_array().is_some_and(|qualities| {
                                qualities
                                    .iter()
                                    .any(|quality| quality.as_str() == Some(color))
                            }),
                            None => color == "10bit_420",
                        })
                    && match codec.get("colorQualities") {
                        Some(qualities) => qualities.as_array().is_some_and(|qualities| {
                            qualities
                                .iter()
                                .any(|quality| quality.as_str() == Some(color))
                        }),
                        None => {
                            (hdr && color == "10bit_420" && hdr_supported == Some(true))
                                || !requires_profiles
                                || color == "8bit_420"
                        }
                    };
                if !supported {
                    codec["available"] = json!(false);
                    codec["reason"] = if wire_supported {
                        json!(format!(
                            "The embedded decoder does not support the requested {color} color mode"
                        ))
                    } else {
                        json!(format!(
                            "The selected GFN codec cannot request {color}. Select Auto or H.265 for advanced color."
                        ))
                    };
                }
            }
        }
        let requested = settings["codec"]
            .as_str()
            .unwrap_or("auto")
            .to_ascii_lowercase();
        let mut resolved = settings.clone();
        if hdr && requested != "auto" && normalize_codec_name(&requested) == Some("h264") {
            return Err(invalid(
                "HDR requires HEVC or AV1 with 10-bit hardware decoding; H.264 is SDR-only",
            ));
        }
        let codec = if requested == "auto" {
            let candidates: &[&str] = match color {
                _ if hdr => &["h265", "av1"],
                "8bit_444" | "10bit_444" => &["h265"],
                "10bit_420" if videotoolbox => &["h265", "av1"],
                _ if videotoolbox => macos_auto_codec_candidates(settings),
                "10bit_420" => &["av1", "h265"],
                _ => &["av1", "h265", "h264"],
            };
            let av1_eligible = auto_av1_eligible(settings, &selected, hdr);
            candidates.iter().find(|codec| {
                (**codec != "av1" || av1_eligible) && codec_available(&selected, codec)
            }).copied()
                .ok_or_else(|| StreamerError { code: "streamer_codec_unavailable",
                    message: "No available codec supports the requested color mode. Try 8-bit 4:2:0 in Stream settings.".to_owned() })?
        } else {
            let codec =
                normalize_codec_name(&requested).ok_or_else(|| invalid("Unknown video codec"))?;
            ensure_codec_available(&selected, codec)?;
            codec
        };
        resolved["codec"] = json!(codec);
        resolved["nativeHdrSupported"] = json!(
            capabilities["nativeHdrSupported"]
                .as_bool()
                .unwrap_or(false)
        );
        if let Some(object) = resolved.as_object_mut() {
            object.remove("nativeHdrDisplay");
        }
        if let Some(display) = validated_native_hdr_display(&capabilities["nativeHdrDisplay"]) {
            let mut snapshot = json!({"minimumNits":display.minimum_nits,
                "maximumNits":display.maximum_nits});
            if let Some(metadata) = display.metadata {
                snapshot["maximumFullFrameNits"] = json!(metadata.maximum_full_frame_nits);
                for (key, coordinate) in HDR_CHROMATICITY_KEYS.iter().zip(metadata.coordinates) {
                    snapshot[*key] = json!(coordinate);
                }
            }
            resolved["nativeHdrDisplay"] = snapshot;
        }
        if hdr {
            resolved["colorQuality"] = json!(color);
        }
        Ok(resolved)
    }

    pub fn prepare_embedded(
        &self,
        params: &Value,
        settings: &Value,
    ) -> Result<Value, StreamerError> {
        let session = params["session"]
            .as_object()
            .map(|_| params["session"].clone())
            .ok_or_else(|| invalid("streamer.prepare requires a ready session"))?;
        let status = session["status"].as_i64().unwrap_or_default();
        if !matches!(status, 2 | 3) {
            return Err(invalid(
                "CloudMatch session is not ready for NVST media attachment",
            ));
        }
        let profile = &session["negotiatedStreamProfile"];
        if profile["enableHdrSource"] == "server" && profile["enableHdr"].as_bool().is_none() {
            return Err(invalid("CloudMatch returned an unsupported HDR mode"));
        }
        if ["bitDepthSource", "chromaFormatSource"].iter().any(|key| {
            matches!(
                profile[*key].as_str(),
                Some("request" | "finalized" | "server")
            )
        }) && profile["colorQuality"].as_str().is_none()
        {
            return Err(invalid(
                "CloudMatch returned an incomplete or unsupported color profile",
            ));
        }
        let mut context = streamer_context(session, settings);
        if !params["runtimeCapabilities"].is_null() {
            // Resolve Auto against the runtime capabilities here as well, before the HDR check.
            // CloudMatch usually does not report the codec (`codecSource: unreported`), and
            // `streamer_context` then turned a saved "auto" into H264, so a session that create
            // had resolved to 10-bit or HDR H.265 was rejected here or announced as H.264.
            // An explicit codec is kept and checked. Never reinterpret AV1 bytes as H.264 on a
            // resumed session. Ported from upstream f24700e2.
            let mut negotiated_settings = context["settings"].clone();
            if context["session"]["negotiatedStreamProfile"]["codec"].as_str().is_none() {
                negotiated_settings["codec"] = json!(settings["codec"].as_str().unwrap_or("auto"));
            }
            if let Some(color) =
                context["session"]["negotiatedStreamProfile"]["colorQuality"].as_str()
            {
                negotiated_settings["colorQuality"] = json!(color);
            }
            let resolved = Self::embedded_session_settings(
                &negotiated_settings,
                &params["runtimeCapabilities"],
            )?;
            if let Some(codec) = resolved["codec"].as_str() {
                context["settings"]["codec"] = json!(codec.to_ascii_uppercase());
            }
            context["settings"]["nativeHdrSupported"] = resolved["nativeHdrSupported"].clone();
        }
        // The codec is client-selected (CloudMatch no longer carries it, matching
        // the official client), so validate HDR against the normalized settings
        // codec (negotiated-or-settings) rather than the raw profile, which is
        // only populated when the server explicitly reports one.
        if context["settings"]["enableHdr"].as_bool() == Some(true)
            && !matches!(
                (
                    context["settings"]["codec"].as_str(),
                    context["session"]["negotiatedStreamProfile"]["colorQuality"].as_str(),
                ),
                (Some("H265" | "HEVC"), Some("10bit_420" | "10bit_444"))
                    | (Some("AV1"), Some("10bit_420"))
            )
        {
            return Err(invalid(
                "The accepted HDR session requires 10-bit HEVC 4:2:0/4:4:4 or AV1 4:2:0",
            ));
        }
        if context["settings"]["enableHdr"].as_bool() == Some(true)
            && params["runtimeCapabilities"].is_null()
        {
            return Err(invalid(
                "Resuming HDR requires current embedded window output capabilities",
            ));
        }
        context["surface"] = Value::Null;
        Ok(json!({
            "protocolVersion": STREAMER_PROTOCOL_VERSION,
            "context": context
        }))
    }
}

pub(crate) fn requested_embedded_backend(settings: &Value) -> String {
    let requested = settings["nativeVideoBackend"]
        .as_str()
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase();
    if !requested.is_empty() && requested != "auto" {
        return requested;
    }
    match settings["decoderPreference"]
        .as_str()
        .unwrap_or("auto")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "software" => "software".to_owned(),
        _ => "auto".to_owned(),
    }
}

fn gpu_label(value: &str) -> String {
    let mut cleaned = String::new();
    for character in value.chars().take(80) {
        if character.is_alphanumeric()
            || matches!(
                character,
                ' ' | '(' | ')' | '[' | ']' | '+' | '-' | '.' | '/' | ',' | '&'
            )
        {
            cleaned.push(character);
        } else if character.is_whitespace() {
            cleaned.push(' ');
        }
    }
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return String::new();
    }
    let redacted = crate::diagnostics::runtime_failure_reason(&cleaned);
    if redacted.is_empty() || redacted == "[redacted]" {
        String::new()
    } else {
        redacted
    }
}

fn codec_label(codec: &str) -> Option<&'static str> {
    match codec {
        "h264" => Some("H.264"),
        "h265" => Some("H.265"),
        "av1" => Some("AV1"),
        _ => None,
    }
}

fn alternate_decoding_gpus(capabilities: &Value) -> Vec<String> {
    let Some(adapters) = capabilities
        .get("graphicsAdapters")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    if adapters.len() < 2 {
        return Vec::new();
    }
    let mut capable = Vec::new();
    for adapter in adapters.iter().take(8) {
        if adapter["active"].as_bool() == Some(true) {
            continue;
        }
        let labels = adapter["codecs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|codec| codec.as_str().and_then(codec_label))
            .collect::<Vec<_>>();
        if labels.is_empty() {
            continue;
        }
        let name = gpu_label(adapter["name"].as_str().unwrap_or(""));
        let name = if name.is_empty() {
            "another GPU".to_owned()
        } else {
            name
        };
        capable.push(format!("{name} ({})", labels.join(", ")));
        if capable.len() == 3 {
            break;
        }
    }
    capable
}

fn hybrid_gpu_hint(capabilities: &Value) -> Option<String> {
    let capable = alternate_decoding_gpus(capabilities);
    if capable.is_empty() {
        return None;
    }
    let target = if capable.len() == 1 {
        "that GPU"
    } else {
        "one of those GPUs"
    };
    Some(format!(
        "{} can decode. Select {target} in Settings → Stream → Graphics processor, then restart OpenNOW.",
        capable.join("; ")
    ))
}

fn active_gpu_label(capabilities: &Value) -> Option<String> {
    let adapters = capabilities.get("graphicsAdapters")?.as_array()?;
    let adapter = adapters
        .iter()
        .find(|adapter| adapter["active"].as_bool() == Some(true))?;
    let name = gpu_label(adapter["name"].as_str().unwrap_or(""));
    if name.is_empty() { None } else { Some(name) }
}

fn hybrid_gpu_message(capabilities: &Value) -> Option<String> {
    let hint = hybrid_gpu_hint(capabilities)?;
    let selected = active_gpu_label(capabilities).unwrap_or_else(|| "the selected GPU".to_owned());
    let message = format!("No hardware video backend is available on {selected}. {hint}");
    Some(message.chars().take(480).collect())
}

fn normalize_codec_name(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "h264" | "avc" | "auto" | "" => Some("h264"),
        "h265" | "hevc" => Some("h265"),
        "av1" => Some("av1"),
        _ => None,
    }
}

/// GFN codec/color support matrix, matching the official client's settings gating:
/// H.264 is 8-bit 4:2:0 only, AV1 is 4:2:0 only (8- or 10-bit), HEVC supports all
/// four color modes, and Auto always resolves to a supported codec. Unknown names
/// fail closed; settings normalization clamps stored values before consulting this.
pub(crate) fn codec_supports_color_quality(codec: &str, color: &str) -> bool {
    match codec.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => true,
        "h264" | "avc" => color.trim().eq_ignore_ascii_case("8bit_420"),
        "av1" => matches!(
            color.trim().to_ascii_lowercase().as_str(),
            "8bit_420" | "10bit_420"
        ),
        "h265" | "hevc" => true,
        _ => false,
    }
}

fn macos_auto_codec_candidates(settings: &Value) -> &'static [&'static str] {
    let Some(pixels) = requested_resolution_pixels(settings) else {
        return &["h264", "h265", "av1"];
    };
    let (Some(fps), Some(bitrate)) = (
        settings["fps"].as_u64(),
        settings["maxBitrateMbps"].as_f64(),
    ) else {
        return &["h264", "h265", "av1"];
    };
    if fps >= 144 {
        &["h264", "h265", "av1"]
    } else if pixels >= 3840 * 2160 || ((0.22..=30.0).contains(&bitrate) && pixels >= 2560 * 1440) {
        &["av1", "h265", "h264"]
    } else if (0.22..=30.0).contains(&bitrate) {
        &["av1", "h264", "h265"]
    } else if pixels >= 2560 * 1440 || bitrate >= 75.0 {
        &["h265", "h264", "av1"]
    } else {
        &["h264", "h265", "av1"]
    }
}

fn requested_resolution_pixels(settings: &Value) -> Option<u64> {
    let (width, height) = settings["resolution"].as_str()?.split_once('x')?;
    let width = width.parse::<u64>().ok().filter(|width| *width > 0)?;
    let height = height.parse::<u64>().ok().filter(|height| *height > 0)?;
    width.checked_mul(height)
}

fn auto_av1_eligible(settings: &Value, capabilities: &Value, hdr: bool) -> bool {
    if !settings["fps"]
        .as_u64()
        .is_some_and(|fps| (1..=120).contains(&fps))
    {
        return false;
    };
    if requested_resolution_pixels(settings).is_none_or(|pixels| pixels > 5120 * 2880) {
        return false;
    }
    capabilities["videoBackends"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|backend| backend["available"].as_bool() == Some(true))
        .filter(|backend| matches!(backend["platform"].as_str(), Some("windows" | "macos")))
        .flat_map(|backend| backend["codecs"].as_array().into_iter().flatten())
        .any(|codec| {
            codec["codec"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("av1"))
                && codec["available"].as_bool() == Some(true)
                && (!hdr || codec["hdrSupported"].as_bool() == Some(true))
        })
}

fn codec_available(capabilities: &Value, codec: &str) -> bool {
    capabilities["videoBackends"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|backend| backend["available"].as_bool().unwrap_or(false))
        .flat_map(|backend| backend["codecs"].as_array().into_iter().flatten())
        .any(|entry| {
            entry["codec"]
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(codec))
                && entry["available"].as_bool().unwrap_or(false)
        })
}

fn ensure_codec_available(capabilities: &Value, codec: &str) -> Result<(), StreamerError> {
    if codec_available(capabilities, codec) {
        return Ok(());
    }
    let reasons = capabilities["videoBackends"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|backend| backend["codecs"].as_array().into_iter().flatten())
        .filter(|entry| {
            entry["codec"]
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(codec))
        })
        .filter_map(|entry| entry["reason"].as_str())
        .collect::<Vec<_>>();
    let detail = reasons
        .first()
        .copied()
        .unwrap_or("no selected native backend advertises this codec");
    Err(StreamerError {
        code: "streamer_codec_unavailable",
        message: format!("{} is unavailable: {detail}", codec.to_ascii_uppercase()),
    })
}

const HDR_CHROMATICITY_KEYS: [&str; 8] = [
    "redX", "redY", "greenX", "greenY", "blueX", "blueY", "whiteX", "whiteY",
];

pub(crate) struct NativeHdrDisplay {
    pub minimum_nits: f64,
    pub maximum_nits: f64,
    pub metadata: Option<NativeHdrMetadata>,
}

pub(crate) struct NativeHdrMetadata {
    pub maximum_full_frame_nits: f64,
    pub coordinates: [f64; 8],
}

pub(crate) fn validated_native_hdr_display(display: &Value) -> Option<NativeHdrDisplay> {
    let display = display.as_object()?;
    let minimum = display.get("minimumNits")?.as_f64()?;
    let maximum = display.get("maximumNits")?.as_f64()?;
    if !minimum.is_finite()
        || !maximum.is_finite()
        || minimum < 0.0
        || maximum > 10_000.0
        || maximum <= minimum
    {
        return None;
    }
    let metadata = (|| {
        let full_frame = display.get("maximumFullFrameNits")?.as_f64()?;
        if !full_frame.is_finite() || full_frame <= minimum || full_frame > maximum {
            return None;
        }
        let mut coordinates = [0.0; 8];
        for (coordinate, key) in coordinates.iter_mut().zip(HDR_CHROMATICITY_KEYS) {
            *coordinate = display.get(key)?.as_f64()?;
        }
        if coordinates.chunks_exact(2).any(|xy| {
            !xy[0].is_finite()
                || !xy[1].is_finite()
                || !(0.0..=1.0).contains(&xy[0])
                || !(0.0..=1.0).contains(&xy[1])
                || xy[0] + xy[1] > 1.0
                || xy[1] == 0.0
        }) {
            return None;
        }
        let [rx, ry, gx, gy, bx, by, ..] = coordinates;
        if ((gx - rx) * (by - ry) - (gy - ry) * (bx - rx)).abs() <= 1e-6 {
            return None;
        }
        Some(NativeHdrMetadata {
            maximum_full_frame_nits: full_frame,
            coordinates,
        })
    })();
    Some(NativeHdrDisplay {
        minimum_nits: minimum,
        maximum_nits: maximum,
        metadata,
    })
}

fn streamer_context(mut session: Value, settings: &Value) -> Value {
    let mut normalized = settings.clone();
    let negotiated_codec = session["negotiatedStreamProfile"]["codec"].as_str();
    let requested_codec = normalized["codec"].as_str().unwrap_or("auto").to_owned();
    let codec = negotiated_codec.map(ToOwned::to_owned).unwrap_or_else(|| {
        if requested_codec.eq_ignore_ascii_case("auto") {
            "H264".to_owned()
        } else {
            requested_codec
        }
    });
    normalized["codec"] = Value::String(codec.to_ascii_uppercase());
    normalized["enableHdr"] = json!(
        session["negotiatedStreamProfile"]["enableHdr"]
            .as_bool()
            .unwrap_or(false)
    );
    normalized["nativeHdrSupported"] = json!(false);
    if let Some(color) = session["negotiatedStreamProfile"]["colorQuality"].as_str() {
        normalized["colorQuality"] = json!(color);
    }
    // The Qt/native client owns negotiation and media over NVST. Ignore old
    // persisted WebRTC values so manual HEVC/AV1 selections cannot be routed
    // through the retired browser transport.
    normalized["transportMode"] = Value::String("nvst".to_owned());
    if session["negotiatedStreamProfile"].is_null() {
        session["negotiatedStreamProfile"] = json!({"codec":codec.to_ascii_uppercase()});
    }
    json!({
        "session":session,
        "settings":normalized,
        "shortcuts":{}
    })
}

fn invalid(message: impl Into<String>) -> StreamerError {
    StreamerError {
        code: "invalid_params",
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_auto_selects_only_supported_codecs_and_preserves_manual_choices() {
        let mut caps = json!({"protocolVersion":7,"videoBackends":[{
            "backend":"d3d11","platform":"windows","available":true,"codecs":[
                {"codec":"h264","available":true}, {"codec":"h265","available":true},
                {"codec":"av1","available":false}]}]});
        let settings = json!({"codec":"auto","nativeVideoBackend":"auto","colorQuality":"8bit_420",
                "resolution":"1920x1080","fps":60});
        let resolve = |settings: &Value, caps: &Value| {
            StreamerService::embedded_session_settings(settings, caps)
        };
        assert_eq!(resolve(&settings, &caps).unwrap()["codec"], "h265");
        assert_eq!(settings["codec"], "auto"); // never rewrite the user's persisted Auto preference
        caps["videoBackends"][0]["codecs"][1]["available"] = json!(false);
        assert_eq!(resolve(&settings, &caps).unwrap()["codec"], "h264");
        assert!(resolve(&json!({"codec":"av1"}), &caps).is_err());
        assert!(resolve(&json!({"codec":"auto","colorQuality":"10bit_420"}), &caps).is_err());
        for backend in ["d3d12", "vulkan", "software"] {
            let error = resolve(&json!({"nativeVideoBackend":backend}), &caps).unwrap_err();
            assert_eq!(error.code, "streamer_backend_unavailable");
        }
        assert_eq!(
            resolve(&json!({"codec":"h264","nativeVideoBackend":"d3d11"}), &caps).unwrap()["codec"],
            "h264"
        );
        caps["videoBackends"][0]["codecs"][2]["available"] = json!(true);
        assert_eq!(resolve(&settings, &caps).unwrap()["codec"], "av1");
        caps["videoBackends"][0]["available"] = json!(false);
        assert!(resolve(&settings, &caps).is_err());
        caps["videoBackends"][0]["available"] = json!(true);
        caps["videoBackends"][0]["backend"] = json!("ffmpeg");
        assert!(resolve(&settings, &caps).is_err());
        assert!(resolve(&settings, &json!({})).is_err());
    }

    #[test]
    fn embedded_color_selection_cannot_be_silently_reduced_by_cloudmatch() {
        for profiles in [
            None,
            Some(json!(["8bit_420", "10bit_420", "8bit_444", "10bit_444"])),
        ] {
            let mut caps = json!({"protocolVersion":7,"videoBackends":[{
                "backend":"d3d11","platform":"windows","available":true,"codecs":[
                    {"codec":"h264","available":true},
                    {"codec":"h265","available":true},
                    {"codec":"av1","available":true}
                ]
            }]});
            if let Some(profiles) = profiles {
                for codec in caps["videoBackends"][0]["codecs"].as_array_mut().unwrap() {
                    codec["colorQualities"] = profiles.clone();
                }
            }
            for (codec, color) in [
                ("h264", "10bit_420"),
                ("h264", "8bit_444"),
                ("h264", "10bit_444"),
                ("av1", "8bit_444"),
                ("av1", "10bit_444"),
            ] {
                let result = StreamerService::embedded_session_settings(
                    &json!({"codec":codec,"colorQuality":color}),
                    &caps,
                );
                assert_eq!(result.unwrap_err().code, "streamer_codec_unavailable");
            }
            let resolved = StreamerService::embedded_session_settings(
                &json!({"codec":"auto","colorQuality":"10bit_444"}),
                &caps,
            )
            .unwrap();
            assert_eq!(resolved["codec"], "h265");
            assert_eq!(resolved["colorQuality"], "10bit_444");
        }
    }

    #[test]
    fn hdr_preserves_requested_chroma_and_requires_explicit_444_support() {
        let capabilities = json!({"protocolVersion":7,"nativeHdrSupported":true,"videoBackends":[{
            "backend":"d3d11","platform":"windows","available":true,"codecs":[
                {"codec":"h265","available":true,"hdrSupported":true,
                    "colorQualities":["8bit_420","10bit_420","8bit_444","10bit_444"],
                    "hdrColorQualities":["10bit_420","10bit_444"]},
                {"codec":"av1","available":true,"hdrSupported":true,
                    "colorQualities":["8bit_420","10bit_420"]}
            ]
        }]});
        for codec in ["auto", "h265", "hevc"] {
            for color in ["8bit_444", "10bit_444"] {
                let settings = json!({"codec":codec,"colorQuality":color,"enableHdr":true});
                let resolved =
                    StreamerService::embedded_session_settings(&settings, &capabilities).unwrap();
                assert_eq!(resolved["codec"], "h265");
                assert_eq!(resolved["colorQuality"], "10bit_444");
                assert_eq!(settings["colorQuality"], color);
                for qualities in [Value::Null, json!([]), json!(["10bit_420"])] {
                    let mut unsupported = capabilities.clone();
                    unsupported["videoBackends"][0]["codecs"][0]["colorQualities"] = qualities;
                    assert!(
                        StreamerService::embedded_session_settings(&settings, &unsupported)
                            .is_err()
                    );
                }
                let mut unknown = capabilities.clone();
                unknown["videoBackends"][0]["codecs"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("colorQualities");
                assert!(StreamerService::embedded_session_settings(&settings, &unknown).is_err());
                for qualities in [
                    Value::Null,
                    json!([]),
                    json!(["10bit_420"]),
                    json!("10bit_444"),
                ] {
                    let mut unsupported = capabilities.clone();
                    unsupported["videoBackends"][0]["codecs"][0]["hdrColorQualities"] = qualities;
                    assert!(
                        StreamerService::embedded_session_settings(&settings, &unsupported)
                            .is_err()
                    );
                }
                let mut unknown = capabilities.clone();
                unknown["videoBackends"][0]["codecs"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("hdrColorQualities");
                assert!(StreamerService::embedded_session_settings(&settings, &unknown).is_err());
                let mut unsupported = capabilities.clone();
                unsupported["videoBackends"][0]["codecs"][0]["hdrSupported"] = json!(false);
                assert!(
                    StreamerService::embedded_session_settings(&settings, &unsupported).is_err()
                );
            }
        }
        let av1 = json!({"codec":"av1","colorQuality":"10bit_444","enableHdr":true});
        assert!(StreamerService::embedded_session_settings(&av1, &capabilities).is_err());
    }

    #[test]
    fn invalid_accepted_color_never_falls_back_to_local_preferences() {
        let service = StreamerService::new();
        for source in ["request", "finalized", "server"] {
            let params = json!({"session":{"sessionId":"seat","status":2,
                "negotiatedStreamProfile":{"codec":"H265", "colorQuality":null,
                    "bitDepthSource":source, "chromaFormat":1}}});
            let error = service
                .prepare_embedded(
                    &params,
                    &json!({"codec":"h265", "colorQuality":"10bit_444"}),
                )
                .unwrap_err();
            assert!(error.message.contains("color profile"));
        }
    }

    #[test]
    fn hdr_444_attachment_preserves_accepted_profile_and_rechecks_capabilities() {
        let capabilities = json!({"protocolVersion":7,"nativeHdrSupported":true,"videoBackends":[{
            "backend":"d3d11","platform":"windows","available":true,"codecs":[
                {"codec":"h265","available":true,"hdrSupported":true,
                    "colorQualities":["10bit_420","10bit_444"],"hdrColorQualities":["10bit_420","10bit_444"]}
            ]
        }]});
        let settings = json!({"codec":"h264","colorQuality":"8bit_420","enableHdr":false});
        let service = StreamerService::new();
        for status in [2, 3] {
            let params = json!({"session":{"sessionId":"hdr-444","status":status,
                "negotiatedStreamProfile":{"codec":"H265","colorQuality":"10bit_444","enableHdr":true}},
                "runtimeCapabilities":capabilities});
            let prepared = service.prepare_embedded(&params, &settings).unwrap();
            assert_eq!(prepared["context"]["settings"]["codec"], "H265");
            assert_eq!(prepared["context"]["settings"]["colorQuality"], "10bit_444");
            assert_eq!(prepared["context"]["settings"]["enableHdr"], true);
            assert_eq!(prepared["context"]["settings"]["nativeHdrSupported"], true);
            for color in ["8bit_420", "8bit_444", "10bit_422"] {
                let mut unsupported = params.clone();
                unsupported["session"]["negotiatedStreamProfile"]["colorQuality"] = json!(color);
                assert!(service.prepare_embedded(&unsupported, &settings).is_err());
            }
            let mut unavailable = params.clone();
            unavailable["runtimeCapabilities"]["videoBackends"][0]["codecs"][0]["colorQualities"] =
                json!(["10bit_420"]);
            assert!(service.prepare_embedded(&unavailable, &settings).is_err());
            unavailable = params.clone();
            unavailable["runtimeCapabilities"]["videoBackends"][0]["codecs"][0]["hdrColorQualities"] =
                json!(["10bit_420"]);
            assert!(service.prepare_embedded(&unavailable, &settings).is_err());
            unavailable = params.clone();
            unavailable["runtimeCapabilities"]["nativeHdrSupported"] = json!(false);
            assert!(service.prepare_embedded(&unavailable, &settings).is_err());
            unavailable["runtimeCapabilities"] = Value::Null;
            assert!(service.prepare_embedded(&unavailable, &settings).is_err());
        }
    }

    #[test]
    fn explicit_hdr_profiles_gate_hdr_without_affecting_sdr() {
        let mut capabilities = json!({"protocolVersion":7,"nativeHdrSupported":true,"videoBackends":[{
            "backend":"d3d11","available":true,"codecs":[
                {"codec":"h265","available":true,"hdrSupported":true,
                    "colorQualities":["8bit_420","10bit_420"],"hdrColorQualities":["10bit_420"]}
            ]
        }]});
        let hdr = json!({"codec":"h265","enableHdr":true});
        assert!(StreamerService::embedded_session_settings(&hdr, &capabilities).is_ok());
        for profiles in [
            Value::Null,
            json!([]),
            json!(["10bit_444"]),
            json!("10bit_420"),
        ] {
            capabilities["videoBackends"][0]["codecs"][0]["hdrColorQualities"] = profiles;
            assert!(StreamerService::embedded_session_settings(&hdr, &capabilities).is_err());
            let sdr = json!({"codec":"h265","enableHdr":false,"colorQuality":"10bit_420"});
            assert!(StreamerService::embedded_session_settings(&sdr, &capabilities).is_ok());
        }
    }

    #[test]
    fn hdr_requires_explicit_output_and_ten_bit_hardware_support() {
        let capabilities = json!({"protocolVersion":7,"nativeHdrSupported":true,"videoBackends":[{
            "backend":"d3d11","platform":"windows","available":true,"codecs":[
                {"codec":"h264","available":true,"colorQualities":["8bit_420"]},
                {"codec":"h265","available":true,"colorQualities":["8bit_420","10bit_420"]},
                {"codec":"av1","available":true,"colorQualities":["8bit_420","10bit_420"]}
            ]
        }]});
        let settings = json!({"codec":"auto","colorQuality":"8bit_420","enableHdr":true,
            "resolution":"1920x1080","fps":60});
        let resolved =
            StreamerService::embedded_session_settings(&settings, &capabilities).unwrap();
        assert_eq!(resolved["codec"], "h265");
        assert_eq!(resolved["colorQuality"], "10bit_420");
        assert_eq!(resolved["nativeHdrSupported"], true);
        assert_eq!(settings["colorQuality"], "8bit_420");
        for capability in [Value::Null, json!(false), json!("true")] {
            let mut unavailable = capabilities.clone();
            unavailable["nativeHdrSupported"] = capability;
            assert!(StreamerService::embedded_session_settings(&settings, &unavailable).is_err());
        }
        for profile in [Value::Null, json!([]), json!(["8bit_420"])] {
            let mut unavailable = capabilities.clone();
            for codec in unavailable["videoBackends"][0]["codecs"]
                .as_array_mut()
                .unwrap()
            {
                codec["colorQualities"] = profile.clone();
            }
            assert!(StreamerService::embedded_session_settings(&settings, &unavailable).is_err());
        }
        for (key, value) in [
            ("codec", "h264"),
            ("nativeVideoBackend", "software"),
            ("decoderPreference", "software"),
        ] {
            let mut unsupported = settings.clone();
            unsupported[key] = json!(value);
            assert!(
                StreamerService::embedded_session_settings(&unsupported, &capabilities).is_err()
            );
        }
        let mut sdr = settings.clone();
        sdr["enableHdr"] = json!(false);
        let resolved = StreamerService::embedded_session_settings(&sdr, &capabilities).unwrap();
        assert_eq!(resolved["codec"], "av1");
        assert_eq!(resolved["colorQuality"], "8bit_420");
    }

    #[test]
    fn windows_hdr_capability_gates_hdr_without_changing_unknown_sdr_profiles() {
        let mut capabilities = json!({"protocolVersion":7,"nativeHdrSupported":true,"videoBackends":[{
            "backend":"d3d11","platform":"windows","available":true,"codecs":[
                {"codec":"h265","available":true,"hdrSupported":true}
            ]
        }]});
        let hdr = json!({"codec":"auto","enableHdr":true});
        let resolved = StreamerService::embedded_session_settings(&hdr, &capabilities).unwrap();
        assert_eq!(resolved["codec"], "h265");
        assert_eq!(resolved["colorQuality"], "10bit_420");
        for supported in [json!(false), Value::Null, json!("true")] {
            capabilities["videoBackends"][0]["codecs"][0]["hdrSupported"] = supported;
            assert!(StreamerService::embedded_session_settings(&hdr, &capabilities).is_err());
            let sdr = json!({"codec":"h265","colorQuality":"10bit_444","enableHdr":false});
            let resolved = StreamerService::embedded_session_settings(&sdr, &capabilities).unwrap();
            assert_eq!(resolved["colorQuality"], "10bit_444");
        }
        capabilities["videoBackends"][0]["codecs"][0]["hdrSupported"] = json!(false);
        capabilities["videoBackends"][0]["codecs"][0]["colorQualities"] = json!(["10bit_420"]);
        assert!(StreamerService::embedded_session_settings(&hdr, &capabilities).is_err());
        capabilities["videoBackends"][0]["codecs"][0]["hdrSupported"] = json!(true);
        capabilities["videoBackends"][0]["codecs"][0]["colorQualities"] = json!([]);
        assert!(StreamerService::embedded_session_settings(&hdr, &capabilities).is_err());
    }

    #[test]
    fn hdr_resume_uses_accepted_profile_and_rechecks_current_output() {
        let capabilities = json!({"protocolVersion":7,"nativeHdrSupported":true,"videoBackends":[{
            "backend":"d3d11","available":true,"codecs":[
                {"codec":"h265","available":true,"colorQualities":["8bit_420","10bit_420"]}
            ]
        }]});
        let mut params = json!({"session":{"sessionId":"hdr-resume","status":2,
            "negotiatedStreamProfile":{"codec":"H265","colorQuality":"10bit_420","enableHdr":true}},
            "runtimeCapabilities":capabilities});
        let service = StreamerService::new();
        let settings = json!({"codec":"h264","colorQuality":"8bit_420","enableHdr":false});
        let prepared = service.prepare_embedded(&params, &settings).unwrap();
        assert_eq!(prepared["context"]["settings"]["enableHdr"], true);
        assert_eq!(prepared["context"]["settings"]["colorQuality"], "10bit_420");
        assert_eq!(prepared["context"]["settings"]["nativeHdrSupported"], true);
        params["runtimeCapabilities"]["nativeHdrSupported"] = json!(false);
        assert!(service.prepare_embedded(&params, &settings).is_err());
        params["runtimeCapabilities"] = Value::Null;
        assert!(service.prepare_embedded(&params, &settings).is_err());
        params["session"]["negotiatedStreamProfile"]["enableHdr"] = json!(false);
        let stale_hdr = json!({"enableHdr":true,"nativeHdrSupported":true});
        let prepared = service.prepare_embedded(&params, &stale_hdr).unwrap();
        assert_eq!(prepared["context"]["settings"]["enableHdr"], false);
        assert_eq!(prepared["context"]["settings"]["nativeHdrSupported"], false);
    }

    #[test]
    fn embedded_macos_auto_matches_hardware_stream_quality_policy() {
        let caps = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[{
            "backend":"videotoolbox","platform":"macos","available":true,"codecs":[
                {"codec":"h264","available":true,"colorQualities":["8bit_420"]}, {"codec":"h265","available":true,"colorQualities":["8bit_420","10bit_420"]},
                {"codec":"av1","available":true,"colorQualities":["8bit_420","10bit_420"]}]}]});
        for (resolution, fps, bitrate, color, expected) in [
            ("1920x1080", 60, 75, "8bit_420", "h265"),
            ("1920x1080", 60, 50, "8bit_420", "h264"),
            ("2560x1440", 60, 80, "8bit_420", "h265"),
            ("1920x1080", 60, 30, "8bit_420", "av1"),
            ("1920x1080", 60, 31, "8bit_420", "h264"),
            ("3840x2160", 120, 80, "8bit_420", "av1"),
            ("3840x2160", 144, 20, "8bit_420", "h264"),
            ("1920x1080", 240, 75, "8bit_420", "h264"),
            ("1920x1080", 60, 20, "10bit_420", "h265"),
            ("1920x1080", 144, 75, "10bit_420", "h265"),
        ] {
            let settings = json!({"codec":"auto", "resolution":resolution,
                "fps":fps, "maxBitrateMbps":bitrate, "colorQuality":color,
                "transportMode":"nvst"});
            let resolved = StreamerService::embedded_session_settings(&settings, &caps).unwrap();
            assert_eq!(resolved["codec"], expected, "{settings}");
            assert_eq!(resolved["colorQuality"], color);
            assert_eq!(resolved["transportMode"], "nvst");
            assert_eq!(settings["codec"], "auto");
        }
        assert_eq!(
            StreamerService::embedded_session_settings(&json!({"codec":"auto"}), &caps).unwrap()["codec"],
            "h264"
        );
    }

    #[test]
    fn embedded_auto_av1_requires_supported_platform_fps_and_resolution() {
        for (platform, resolution, fps, expected) in [
            ("windows", "1920x1080", Some(60), "av1"),
            ("windows", "5120x2880", Some(120), "av1"),
            ("windows", "5120x2880", Some(121), "h265"),
            ("windows", "5120x2881", Some(120), "h265"),
            ("windows", "7680x4320", Some(60), "h265"),
            ("windows", "1920x1080", None, "h265"),
            ("windows", "1920x1080", Some(0), "h265"),
            ("windows", "invalid", Some(60), "h265"),
            ("windows", "0x1080", Some(60), "h265"),
            ("windows", "18446744073709551615x2", Some(60), "h265"),
            ("macos", "1920x1080", Some(60), "av1"),
            ("linux", "1920x1080", Some(60), "h265"),
            ("steamos", "1920x1080", Some(60), "h265"),
            ("", "1920x1080", Some(60), "h265"),
            ("unknown", "1920x1080", Some(60), "h265"),
        ] {
            let backend = match platform {
                "macos" => "videotoolbox",
                "linux" | "steamos" => "vulkan",
                _ => "d3d11",
            };
            let caps = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,
                "videoBackends":[{"backend":backend,"platform":platform,"available":true,
                    "codecs":[{"codec":"h264","available":true},
                        {"codec":"h265","available":true},
                        {"codec":"av1","available":true}]}]});
            let settings = json!({"codec":"auto","colorQuality":"8bit_420",
                "resolution":resolution,"fps":fps,"maxBitrateMbps":20});
            assert_eq!(
                StreamerService::embedded_session_settings(&settings, &caps).unwrap()["codec"],
                expected,
                "{platform} {settings}"
            );
            let mut without_resolution = settings.clone();
            without_resolution
                .as_object_mut()
                .unwrap()
                .remove("resolution");
            assert_eq!(
                StreamerService::embedded_session_settings(&without_resolution, &caps).unwrap()["codec"],
                if platform == "macos" { "h264" } else { "h265" },
                "{platform} missing resolution"
            );
        }
    }

    #[test]
    fn embedded_auto_av1_hdr_needs_probed_support_without_restricting_explicit_choice() {
        let mut caps = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,
            "nativeHdrSupported":true,"videoBackends":[{
                "backend":"d3d11","platform":"windows","available":true,"codecs":[
                    {"codec":"h265","available":false,"hdrSupported":true,
                        "colorQualities":["10bit_420"],"hdrColorQualities":["10bit_420"]},
                    {"codec":"av1","available":true,"hdrSupported":true,
                        "colorQualities":["10bit_420"],"hdrColorQualities":["10bit_420"]}]}]});
        let settings = json!({"codec":"auto","enableHdr":true,"resolution":"3840x2160","fps":120});
        assert_eq!(
            StreamerService::embedded_session_settings(&settings, &caps).unwrap()["codec"],
            "av1"
        );
        for (platform, fps, hdr_supported) in [
            ("linux", 120, Some(true)),
            ("windows", 144, Some(true)),
            ("windows", 120, None),
        ] {
            caps["videoBackends"][0]["platform"] = json!(platform);
            caps["videoBackends"][0]["codecs"][1]["hdrSupported"] = json!(hdr_supported);
            let mut candidate = settings.clone();
            candidate["fps"] = json!(fps);
            assert_eq!(
                StreamerService::embedded_session_settings(&candidate, &caps)
                    .unwrap_err()
                    .code,
                "streamer_codec_unavailable",
                "{platform} {candidate}"
            );
        }
        caps["videoBackends"][0]["platform"] = json!("linux");
        caps["videoBackends"][0]["codecs"][1]["hdrSupported"] = json!(true);
        let explicit = json!({"codec":"av1","enableHdr":true,"resolution":"3840x2160","fps":144});
        assert_eq!(
            StreamerService::embedded_session_settings(&explicit, &caps).unwrap()["codec"],
            "av1"
        );
    }

    #[test]
    fn unavailable_embedded_backends_distinguish_auto_from_explicit_selection() {
        let capabilities = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[
            {"backend":"v4l2", "available":false, "reason":"HEVC topology probe failed: errno 13 (Permission denied) token=private-value"},
            {"backend":"cuda", "available":false, "reason":"CUDA unavailable"},
            {"backend":"software", "available":true, "reason":"unused software reason"}
        ]});
        for selection in ["auto", "v4l2", "nvdec"] {
            let error = StreamerService::embedded_session_settings(
                &json!({"nativeVideoBackend":selection}),
                &capabilities,
            )
            .unwrap_err();
            assert_eq!(error.code, "streamer_backend_unavailable");
            assert_eq!(error.message.contains("Select Auto"), selection != "auto");
            assert_eq!(
                error
                    .message
                    .contains("HEVC topology probe failed: errno 13 (Permission denied)"),
                selection == "v4l2"
            );
            assert_eq!(
                error.message.contains("CUDA unavailable"),
                selection == "nvdec"
            );
            assert!(!error.message.contains("private-value"));
            assert!(!error.message.contains("unused software reason"));
        }
        let error =
            StreamerService::embedded_session_settings(&json!({}), &capabilities).unwrap_err();
        assert!(error.message.starts_with("No hardware video backend"));
        let mut oversized = capabilities.clone();
        oversized["videoBackends"][0]["reason"] = json!("failure ".repeat(10000));
        let concise =
            StreamerService::embedded_session_settings(&json!({}), &oversized).unwrap_err();
        assert_eq!(concise.message, error.message);
        assert!(concise.message.len() < 200);
        let error = StreamerService::embedded_session_settings(
            &json!({}),
            &json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[]}),
        )
        .unwrap_err();
        assert!(!error.message.contains("Select Auto"));
    }

    #[test]
    fn hybrid_gpu_failure_names_the_adapter_that_can_decode() {
        let capabilities = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[
            {"backend":"d3d11","available":false,"reason":"Direct3D hardware decode or presentation is unavailable"}
        ], "graphicsAdapters":[
            {"name":"NVIDIA GeForce MX110","active":true,"codecs":[],"h265Main10":false,
                "reason":"no supported hardware decoder profile"},
            {"name":"Intel(R) HD Graphics 620","active":false,"codecs":["h264","h265","private-codec"],
                "h265Main10":true},
            {"name":"Bearer secret-token","active":false,"codecs":["h264"]}
        ]});
        let error = StreamerService::embedded_session_settings(
            &json!({"nativeVideoBackend":"auto"}),
            &capabilities,
        )
        .unwrap_err();
        assert_eq!(error.code, "streamer_backend_unavailable");
        assert!(
            error
                .message
                .starts_with("No hardware video backend is available on NVIDIA GeForce MX110.")
        );
        assert!(
            error
                .message
                .contains("Intel(R) HD Graphics 620 (H.264, H.265)")
        );
        assert!(error.message.contains("Graphics processor"));
        assert!(!error.message.contains("private-codec"));
        assert!(!error.message.contains("secret-token"));
        assert!(!error.message.contains("Select Software"));
        assert!(error.message.len() <= 480);

        let explicit = StreamerService::embedded_session_settings(
            &json!({"nativeVideoBackend":"d3d11"}),
            &capabilities,
        )
        .unwrap_err();
        assert!(explicit.message.contains("Select Auto"));
        assert!(
            explicit
                .message
                .contains("Intel(R) HD Graphics 620 (H.264, H.265)")
        );
        assert!(!explicit.message.contains("secret-token"));

        let only_failed = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[
            {"backend":"d3d11","available":false}
        ], "graphicsAdapters":[
            {"name":"NVIDIA GeForce MX110","active":true,"codecs":[]}
        ]});
        let unchanged =
            StreamerService::embedded_session_settings(&json!({}), &only_failed).unwrap_err();
        assert!(unchanged.message.contains("Check the hardware drivers"));
        assert!(!unchanged.message.contains("Graphics processor"));
    }

    #[test]
    fn embedded_software_resolution_honors_the_explicit_cpu_policy() {
        let software_caps = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[
            {"backend":"vulkan", "platform":"linux", "available":true, "codecs":[
                {"codec":"h264", "available":true, "colorQualities":["8bit_420"]},
                {"codec":"h265", "available":true, "colorQualities":["8bit_420"]}]},
            {"backend":"ffmpeg", "platform":"linux", "available":true, "codecs":[
                {"codec":"h264", "available":true, "colorQualities":["8bit_420"]}]}
        ]});
        for settings in [
            json!({"nativeVideoBackend":"software", "codec":"h264"}),
            json!({"nativeVideoBackend":"ffmpeg", "codec":"h264"}),
            json!({"decoderPreference":"software", "codec":"h264"}),
        ] {
            let resolved =
                StreamerService::embedded_session_settings(&settings, &software_caps).unwrap();
            assert_eq!(resolved["codec"], "h264", "{settings}");
        }
        let error = StreamerService::embedded_session_settings(
            &json!({"nativeVideoBackend":"software", "codec":"h265"}),
            &software_caps,
        )
        .unwrap_err();
        assert_eq!(error.code, "streamer_codec_unavailable");
        assert!(
            !error.message.contains("hardware"),
            "software requests must not borrow hardware codecs: {}",
            error.message
        );
        let error = StreamerService::embedded_session_settings(
            &json!({"nativeVideoBackend":"software", "colorQuality":"10bit_420"}),
            &software_caps,
        )
        .unwrap_err();
        assert!(
            error
                .message
                .contains("Software decoding presents 8-bit 4:2:0 SDR only"),
            "{}",
            error.message
        );
        let hardware_only = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[
            {"backend":"vulkan", "platform":"linux", "available":true, "codecs":[
                {"codec":"h264", "available":true, "colorQualities":["8bit_420"]}]}
        ]});
        let error = StreamerService::embedded_session_settings(
            &json!({"nativeVideoBackend":"software"}),
            &hardware_only,
        )
        .unwrap_err();
        assert!(
            error
                .message
                .contains("FFmpeg software decoder is unavailable"),
            "{}",
            error.message
        );
        let resolved = StreamerService::embedded_session_settings(
            &json!({"nativeVideoBackend":"auto", "codec":"auto"}),
            &software_caps,
        )
        .unwrap();
        assert_eq!(resolved["codec"], "h265");
    }

    #[test]
    fn embedded_macos_codec_policy_never_falls_back_to_unsupported_hardware() {
        let mut caps = json!({"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[{
            "backend":"videotoolbox","platform":"macos","available":true,"codecs":[
                {"codec":"h264","available":true,"colorQualities":["8bit_420"]}, {"codec":"h265","available":true,"colorQualities":["8bit_420","10bit_420"]},
                {"codec":"av1","available":false}]},
            {"backend":"software","available":true,"codecs":[
                {"codec":"av1","available":true,"colorQualities":["8bit_420","10bit_420"]}]}]});
        let settings = json!({"codec":"auto", "maxBitrateMbps":20});
        assert_eq!(
            StreamerService::embedded_session_settings(&settings, &caps).unwrap()["codec"],
            "h264"
        );
        assert_eq!(
            StreamerService::embedded_session_settings(
                &json!({"codec":"auto", "maxBitrateMbps":20, "resolution":"3840x2160", "fps":60}),
                &caps
            )
            .unwrap()["codec"],
            "h265"
        );
        assert_eq!(
            StreamerService::embedded_session_settings(&json!({"codec":"av1"}), &caps)
                .unwrap_err()
                .code,
            "streamer_codec_unavailable"
        );
        assert_eq!(
            StreamerService::embedded_session_settings(&json!({"codec":"h264"}), &caps).unwrap()["codec"],
            "h264"
        );
        caps["videoBackends"][0]["codecs"][1]["available"] = json!(false);
        assert_eq!(
            StreamerService::embedded_session_settings(&settings, &caps).unwrap()["codec"],
            "h264"
        );
        for codec in ["auto", "h264", "h265"] {
            assert_eq!(
                StreamerService::embedded_session_settings(
                    &json!({"codec":codec,"colorQuality":"10bit_420"}),
                    &caps,
                )
                .unwrap_err()
                .code,
                "streamer_codec_unavailable",
            );
        }
        for codec in ["auto", "h264", "h265"] {
            for color in ["8bit_444", "10bit_444"] {
                assert_eq!(
                    StreamerService::embedded_session_settings(
                        &json!({"codec":codec,"colorQuality":color}),
                        &caps
                    )
                    .unwrap_err()
                    .code,
                    "streamer_color_unavailable"
                );
            }
        }
        caps["videoBackends"][0]["available"] = json!(false);
        assert_eq!(
            StreamerService::embedded_session_settings(&settings, &caps)
                .unwrap_err()
                .code,
            "streamer_backend_unavailable"
        );
    }

    #[test]
    fn embedded_macos_accepts_only_probed_hevc_444_profiles() {
        let mut caps = json!({"protocolVersion":7,"videoBackends":[{
            "backend":"videotoolbox","platform":"macos","available":true,
            "codecs":[{"codec":"h265","available":true,"colorQualities":["8bit_420","10bit_420","10bit_444"]}]
        }]});
        for codec in ["auto", "h265"] {
            let settings = json!({"codec":codec,"colorQuality":"10bit_444"});
            let resolved = StreamerService::embedded_session_settings(&settings, &caps).unwrap();
            assert_eq!(resolved["codec"], "h265");
            assert_eq!(resolved["colorQuality"], "10bit_444");
        }
        assert_eq!(
            StreamerService::embedded_session_settings(
                &json!({"codec":"auto","colorQuality":"8bit_444"}),
                &caps
            )
            .unwrap_err()
            .code,
            "streamer_color_unavailable"
        );
        caps["videoBackends"][0]["codecs"][0]["colorQualities"] = json!(["8bit_420", "10bit_420"]);
        assert_eq!(
            StreamerService::embedded_session_settings(
                &json!({"codec":"auto","colorQuality":"10bit_444"}),
                &caps
            )
            .unwrap_err()
            .code,
            "streamer_color_unavailable"
        );
    }

    #[test]
    fn embedded_macos_prepare_checks_negotiated_color_before_attachment() {
        let service = StreamerService::new();
        for color in ["8bit_444", "10bit_444"] {
            let result = service.prepare_embedded(
                &json!({"session": {
                    "sessionId":"resume", "status":2,
                    "negotiatedStreamProfile":{"codec":"H265", "colorQuality":color}
                }, "runtimeCapabilities":{"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[{
                    "backend":"videotoolbox","platform":"macos","available":true,
                    "codecs":[{"codec":"h265","available":true,"colorQualities":["8bit_420","10bit_420"]}]}]}}),
                &json!({"codec":"auto", "colorQuality":"8bit_420"}),
            );
            assert_eq!(result.unwrap_err().code, "streamer_color_unavailable");
        }
        let prepared = service.prepare_embedded(
            &json!({"session": {
                "sessionId":"resume-ten-bit", "status":2,
                "negotiatedStreamProfile":{"codec":"H265", "colorQuality":"10bit_420"}
            }, "runtimeCapabilities":{"protocolVersion":STREAMER_PROTOCOL_VERSION,"videoBackends":[{
                "backend":"videotoolbox","platform":"macos","available":true,
                "codecs":[{"codec":"h265","available":true,"colorQualities":["8bit_420","10bit_420"]}]}]}}),
            &json!({"codec":"auto", "colorQuality":"8bit_420"}),
        ).unwrap();
        assert_eq!(prepared["context"]["settings"]["colorQuality"], "10bit_420");
    }

    #[test]
    fn embedded_prepare_resolves_auto_for_an_unreported_codec() {
        let service = StreamerService::new();
        let capabilities = json!({"protocolVersion":7,"nativeHdrSupported":true,"videoBackends":[{
            "backend":"d3d11","available":true,"codecs":[
                {"codec":"h264","available":true,"colorQualities":["8bit_420"]},
                {"codec":"h265","available":true,"hdrSupported":true,
                    "colorQualities":["8bit_420","10bit_420","10bit_444"],
                    "hdrColorQualities":["10bit_420","10bit_444"]},
                {"codec":"av1","available":false}
            ]
        }]});
        for color in ["10bit_420", "10bit_444", "8bit_420"] {
            for hdr in [false, true] {
                if hdr && color == "8bit_420" {
                    continue;
                }
                for codec in [json!("auto"), Value::Null] {
                    let params = json!({"session":{"sessionId":"auto-attach","status":2,
                        "negotiatedStreamProfile":{"codec":null,"codecSource":"unreported",
                            "colorQuality":color,"enableHdr":hdr}},
                        "runtimeCapabilities":capabilities});
                    let settings =
                        json!({"codec":codec,"colorQuality":"8bit_420","enableHdr":false});
                    let prepared = service.prepare_embedded(&params, &settings).unwrap();
                    assert_eq!(prepared["context"]["settings"]["codec"], "H265");
                    assert_eq!(prepared["context"]["settings"]["colorQuality"], color);
                    assert_eq!(prepared["context"]["settings"]["enableHdr"], hdr);
                    assert_eq!(prepared["context"]["settings"]["nativeHdrSupported"], true);
                    assert_eq!(prepared["context"]["session"], params["session"]);
                    assert_eq!(settings["codec"], codec);
                }
            }
        }
    }

    #[test]
    fn embedded_prepare_does_not_replace_an_explicit_codec() {
        let service = StreamerService::new();
        let params = json!({"session":{"sessionId":"explicit-attach","status":2,
        "negotiatedStreamProfile":{"codec":null,"codecSource":"unreported",
            "colorQuality":"10bit_420","enableHdr":false}},
        "runtimeCapabilities":{"protocolVersion":7,"videoBackends":[{
            "backend":"d3d11","available":true,"codecs":[
                {"codec":"h264","available":true,"colorQualities":["8bit_420"]},
                {"codec":"h265","available":true,"colorQualities":["10bit_420"]}
            ]
        }]}});
        let error = service
            .prepare_embedded(&params, &json!({"codec":"h264"}))
            .unwrap_err();
        assert_eq!(error.code, "streamer_codec_unavailable");
        assert!(error.message.contains("H264 is unavailable"));
    }

    #[test]
    fn embedded_prepare_rejects_an_incompatible_resumed_session() {
        let service = StreamerService::new();
        let result = service.prepare_embedded(
            &json!({"session": {
            "sessionId":"resume", "status":2, "negotiatedStreamProfile":{"codec":"AV1"}
        }, "runtimeCapabilities":{"protocolVersion":7,"videoBackends":[{
            "backend":"d3d11","available":true,"codecs":[{"codec":"h264","available":true}]}]}}),
            &json!({"codec":"auto"}),
        );
        assert_eq!(result.unwrap_err().code, "streamer_codec_unavailable");
    }

    #[test]
    fn embedded_color_profiles_gate_auto_and_manual_before_allocation() {
        let mut capabilities = json!({"protocolVersion":7,"videoBackends":[{
            "backend":"vulkan", "platform":"linux", "available":true, "codecs":[
                {"codec":"h264","available":true,"colorQualities":["8bit_420"]},
                {"codec":"h265","available":true,"colorQualities":["8bit_420"]},
                {"codec":"av1","available":true,"colorQualities":["8bit_420"]}
            ]
        }]});
        for codec in ["auto", "h265", "av1"] {
            let settings =
                json!({"codec":codec,"nativeVideoBackend":"auto","colorQuality":"10bit_420"});
            let error =
                StreamerService::embedded_session_settings(&settings, &capabilities).unwrap_err();
            assert_eq!(error.code, "streamer_codec_unavailable");
        }
        capabilities["videoBackends"][0]["codecs"][1]["colorQualities"] =
            json!(["8bit_420", "10bit_420"]);
        let settings =
            json!({"codec":"auto","nativeVideoBackend":"auto","colorQuality":"10bit_420"});
        let resolved =
            StreamerService::embedded_session_settings(&settings, &capabilities).unwrap();
        assert_eq!(resolved["codec"], "h265");
        assert_eq!(resolved["colorQuality"], "10bit_420");
        assert_eq!(settings["codec"], "auto");
        for color in ["8bit_444", "10bit_444"] {
            for codec in ["auto", "h265"] {
                let settings = json!({"codec":codec,"colorQuality":color});
                assert_eq!(
                    StreamerService::embedded_session_settings(&settings, &capabilities)
                        .unwrap_err()
                        .code,
                    "streamer_codec_unavailable"
                );
            }
        }
        let settings =
            json!({"codec":"h265","nativeVideoBackend":"vulkan","colorQuality":"10bit_420"});
        assert!(StreamerService::embedded_session_settings(&settings, &capabilities).is_ok());
        capabilities["videoBackends"][0]["codecs"][1]["available"] = json!(false);
        assert!(StreamerService::embedded_session_settings(&settings, &capabilities).is_err());
    }

    #[test]
    fn embedded_linux_advanced_color_requires_explicit_well_formed_profiles() {
        for backend in ["vulkan", "cuda"] {
            for profiles in [
                None,
                Some(Value::Null),
                Some(json!([])),
                Some(json!("10bit_420")),
            ] {
                let mut capabilities = json!({"protocolVersion":7,"videoBackends":[{
                    "backend":backend,"platform":"linux","available":true,
                    "codecs":[{"codec":"h265","available":true}]
                }]});
                if let Some(profiles) = profiles {
                    capabilities["videoBackends"][0]["codecs"][0]["colorQualities"] = profiles;
                }
                for color in ["10bit_420", "8bit_444", "10bit_444"] {
                    let settings = json!({"codec":"h265","colorQuality":color});
                    assert_eq!(
                        StreamerService::embedded_session_settings(&settings, &capabilities)
                            .unwrap_err()
                            .code,
                        "streamer_codec_unavailable"
                    );
                }
            }
        }
    }

    #[test]
    fn embedded_color_profiles_cannot_be_borrowed_from_another_backend() {
        let capabilities = json!({"protocolVersion":7,"videoBackends":[
            {"backend":"vulkan","platform":"linux","available":true,
                "codecs":[{"codec":"h265","available":true,"colorQualities":["8bit_420"]}]},
            {"backend":"other","available":true,
                "codecs":[{"codec":"h265","available":true,"colorQualities":["10bit_420"]}]}
        ]});
        let settings =
            json!({"codec":"h265","nativeVideoBackend":"vulkan","colorQuality":"10bit_420"});
        assert_eq!(
            StreamerService::embedded_session_settings(&settings, &capabilities)
                .unwrap_err()
                .code,
            "streamer_codec_unavailable"
        );
    }

    #[test]
    fn codec_capabilities_require_an_available_backend_and_codec() {
        let capabilities = json!({
            "protocolVersion":7,
            "videoBackends":[
                {"backend":"hardware","available":true,"codecs":[
                    {"codec":"h264","available":true},
                    {"codec":"h265","available":false,"reason":"not installed"}
                ]},
                {"backend":"software","available":false,"codecs":[
                    {"codec":"av1","available":true}
                ]}
            ]
        });
        assert!(ensure_codec_available(&capabilities, "h264").is_ok());
        let hevc = ensure_codec_available(&capabilities, "h265").expect_err("HEVC must fail");
        assert_eq!(hevc.code, "streamer_codec_unavailable");
        assert!(hevc.message.contains("not installed"));
        assert!(ensure_codec_available(&capabilities, "av1").is_err());
    }

    #[test]
    fn context_resolves_auto_to_concrete_h264() {
        let context = streamer_context(
            json!({"sessionId":"one","status":2,"signalingUrl":"wss://server.nvidiagrid.net/nvst/"}),
            &json!({"codec":"auto","transportMode":"webrtc","resolution":"1920x1080"}),
        );
        assert_eq!(context["settings"]["codec"], "H264");
        assert_eq!(context["settings"]["transportMode"], "nvst");
    }

    #[test]
    fn embedded_prepare_returns_nvst_context_without_a_native_surface() {
        let service = StreamerService::new();
        let prepared = service
            .prepare_embedded(
                &json!({
                    "session": {
                        "sessionId": "session-one",
                        "status": 2,
                        "signalingUrl": "wss://server.nvidiagrid.net/nvst/",
                        "negotiatedStreamProfile": {
                            "codec": "H264",
                            "dynamicStreamingMode": 1
                        }
                    }
                }),
                &json!({
                    "codec":"auto",
                    "transportMode":"webrtc",
                    "resolution":"1920x1080",
                    "maxBitrateMbps":200
                }),
            )
            .expect("embedded context");

        assert_eq!(prepared["protocolVersion"], STREAMER_PROTOCOL_VERSION);
        assert_eq!(prepared["context"]["session"]["sessionId"], "session-one");
        assert_eq!(prepared["context"]["settings"]["codec"], "H264");
        assert_eq!(prepared["context"]["settings"]["transportMode"], "nvst");
        assert_eq!(prepared["context"]["settings"]["maxBitrateMbps"], 200);
        assert_eq!(
            prepared["context"]["session"]["negotiatedStreamProfile"]["dynamicStreamingMode"],
            1
        );
        assert_eq!(prepared["context"]["surface"], Value::Null);
    }

    #[test]
    fn nvst_context_preserves_explicit_transport() {
        let context = streamer_context(
            json!({"sessionId":"one","status":2,"rtspsEndpoints":["rtsps://203.0.113.20:322/session"]}),
            &json!({"codec":"H264","transportMode":"nvst","resolution":"1920x1080"}),
        );
        assert_eq!(context["settings"]["transportMode"], "nvst");
    }
}
