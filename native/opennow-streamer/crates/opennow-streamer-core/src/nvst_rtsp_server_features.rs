//! Server feature attributes that ANNOUNCE hands back to GFN with GFN's own value.
//!
//! DESCRIBE answers with `main ;; features || upstream`, and the `;;` section is signed by the
//! server (`o=NvStreamer`, `k=HMAC:`). A key is listed here only when returning the server's
//! signed value has a measured effect, and no value is ever invented: a key the server does not
//! sign in `;;` is not sent.
//!
//! `video[0].videoSplitEncodeStripsPerFrame` turns on split-frame encoding on the host. Upstream
//! OpenNOW measured 3840x2160@120 sessions at about 96 fps without it (18 sessions, all at or
//! under 97 fps) and 119 to 120 fps with it (12 sessions), on H.265 10-bit and AV1 (upstream
//! commit 9d2e0fb4). It is not yet measured on our POPs. See `docs/upstream-sync-2026-12-09.md`.
//!
//! These keys must stay out of `SERVER_NEGOTIATED` in `nvst_rtsp.rs`: that list drops a line
//! whose value the server already has, and a returned value always equals the signed offer.

const FORWARDED_SERVER_FEATURES: &[&str] = &["video[0].videoSplitEncodeStripsPerFrame"];

fn forwards_server_feature(name: &str) -> bool {
    FORWARDED_SERVER_FEATURES
        .iter()
        .any(|forwarded| forwarded.eq_ignore_ascii_case(name))
}

/// `a=x-nv-NAME:VALUE` attributes from the DESCRIBE features (`;;`) section, in order. Lines
/// from the main section before `;;` and the upstream section after `||` are never read.
fn describe_feature_attributes(describe: &str) -> Vec<(String, String)> {
    let Some((_, features)) = describe
        .split("||")
        .next()
        .unwrap_or_default()
        .split_once(";;")
    else {
        return Vec::new();
    };
    features
        .split(";;")
        .flat_map(str::lines)
        .map(str::trim)
        .filter_map(|line| line.strip_prefix("a=x-nv-"))
        .filter_map(|attribute| attribute.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .filter(|(name, value)| !name.is_empty() && !value.is_empty())
        .collect()
}

/// Writes `a=x-nv-NAME:VALUE` lines into ANNOUNCE. A value replaces a line with the same name;
/// otherwise it goes in with the session-level attributes, just before `t=`.
fn set_session_attributes(announce: &str, mut pending: Vec<(String, String)>) -> String {
    let mut result = String::with_capacity(announce.len() + pending.len() * 64);
    for line in announce.split_inclusive("\r\n") {
        if let Some(name) = line
            .strip_prefix("a=x-nv-")
            .and_then(|attribute| attribute.split_once(':'))
            .map(|(name, _)| name)
            && let Some(index) = pending
                .iter()
                .position(|(feature, _)| feature.eq_ignore_ascii_case(name))
        {
            let (feature, value) = pending.remove(index);
            result.push_str(&format!("a=x-nv-{feature}:{value}\r\n"));
            continue;
        }
        if line.starts_with("t=") {
            for (feature, value) in pending.drain(..) {
                result.push_str(&format!("a=x-nv-{feature}:{value}\r\n"));
            }
        }
        result.push_str(line);
    }
    for (feature, value) in pending {
        result.push_str(&format!("a=x-nv-{feature}:{value}\r\n"));
    }
    result
}

/// Returns the allowlisted server features in ANNOUNCE with their signed `;;` values and logs
/// `rtsp_server_features returned=[name=value,...]` when it returns any. The last value of a key
/// wins, as in `sdp_attribute`. A value that is not an unsigned integer is not sent and is logged
/// as `rtsp_server_offer_ignored`. With nothing to return, ANNOUNCE comes back unchanged.
pub(super) fn forward_server_features(announce: &str, describe: &str) -> String {
    let mut pending: Vec<(String, String)> = Vec::new();
    for (name, value) in describe_feature_attributes(describe) {
        if !forwards_server_feature(&name) {
            continue;
        }
        pending.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name));
        match value.parse::<u32>() {
            Ok(value) => pending.push((name, value.to_string())),
            Err(_) => opennow_streamer_protocol::rlog!(
                Warn,
                "rtsp_server_offer_ignored",
                "name={name} value={value} next=not_returned"
            ),
        }
    }
    if pending.is_empty() {
        return announce.to_owned();
    }
    opennow_streamer_protocol::rlog!(
        Info,
        "rtsp_server_features",
        "returned=[{}]",
        pending
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join(",")
    );
    set_session_attributes(announce, pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Shape of a live DESCRIBE body: `main ;; signed features || upstream`.
    const DESCRIBE_WITH_FEATURES: &str = "v=0\r\n\
        a=x-nv-video[0].videoSplitEncodeStripsPerFrame:1\r\n\
        a=x-nv-general.maxQosMessagesSize:1071\r\n\
        m=video 5004 RTP/AVP\r\n\
        ;;v=0\r\n\
        o=NvStreamer 1 14 IN IPv4 host\r\n\
        k=HMAC:00\r\n\
        a=x-nv-general.customMessageOnCC:1 \r\n\
        a=x-nv-video[0].vbvMultiplier:109 \r\n\
        a=x-nv-video[0].videoSplitEncodeStripsPerFrame:64 \r\n\
        a=x-nv-general.dtlsFingerprint:AA:BB\r\n\
        t=0 0\r\n\
        m=video 0 RTP/AVP\r\n\
        ||v=0\r\n\
        a=x-nv-video[0].videoSplitEncodeStripsPerFrame:2\r\n";

    const ANNOUNCE: &str = "v=0\r\n\
        a=x-nv-video[0].maxFPS:120\r\n\
        t=0 0\r\n\
        m=video 5004\r\n";

    #[test]
    fn feature_attributes_come_only_from_the_signed_features_section() {
        let features = describe_feature_attributes(DESCRIBE_WITH_FEATURES);
        let names: Vec<_> = features.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "general.customMessageOnCC",
                "video[0].vbvMultiplier",
                "video[0].videoSplitEncodeStripsPerFrame",
                "general.dtlsFingerprint",
            ]
        );
        assert_eq!(features[2].1, "64", "values are trimmed and taken from features only");
        assert!(
            describe_feature_attributes("v=0\r\na=x-nv-video[0].videoSplitEncodeStripsPerFrame:64\r\n")
                .is_empty()
        );
        assert!(
            describe_feature_attributes("v=0\r\n||;;a=x-nv-video[0].videoSplitEncodeStripsPerFrame:64\r\n")
                .is_empty()
        );
    }

    #[test]
    fn split_encode_feature_is_returned_with_session_attributes() {
        assert_eq!(
            forward_server_features(ANNOUNCE, DESCRIBE_WITH_FEATURES),
            "v=0\r\n\
             a=x-nv-video[0].maxFPS:120\r\n\
             a=x-nv-video[0].videoSplitEncodeStripsPerFrame:64\r\n\
             t=0 0\r\n\
             m=video 5004\r\n"
        );
    }

    #[test]
    fn a_returned_feature_replaces_a_client_line_of_the_same_name() {
        let announce = "v=0\r\na=x-nv-video[0].VIDEOSPLITENCODESTRIPSPERFRAME:4\r\nt=0 0\r\n";
        assert_eq!(
            forward_server_features(announce, DESCRIBE_WITH_FEATURES),
            "v=0\r\na=x-nv-video[0].videoSplitEncodeStripsPerFrame:64\r\nt=0 0\r\n"
        );
    }

    #[test]
    fn only_allowlisted_keys_are_returned_and_never_credentials() {
        let returned = forward_server_features(ANNOUNCE, DESCRIBE_WITH_FEATURES);
        for withheld in ["customMessageOnCC", "vbvMultiplier", "dtlsFingerprint", "maxQosMessagesSize"] {
            assert!(!returned.contains(withheld), "{withheld}");
        }
    }

    #[test]
    fn nothing_is_sent_without_a_signed_value_and_bad_values_are_dropped() {
        let main_only = "v=0\r\na=x-nv-video[0].videoSplitEncodeStripsPerFrame:64\r\n";
        assert_eq!(forward_server_features(ANNOUNCE, main_only), ANNOUNCE);
        for bad in ["-1", "64.5", "lots", "4294967296"] {
            let describe = format!("v=0\r\n;;a=x-nv-video[0].videoSplitEncodeStripsPerFrame:{bad}\r\n");
            assert_eq!(forward_server_features(ANNOUNCE, &describe), ANNOUNCE, "{bad}");
        }
        let last_wins = "v=0\r\n;;a=x-nv-video[0].videoSplitEncodeStripsPerFrame:8\r\n\
            a=x-nv-video[0].videoSplitEncodeStripsPerFrame:16\r\n";
        assert!(forward_server_features(ANNOUNCE, last_wins)
            .contains("a=x-nv-video[0].videoSplitEncodeStripsPerFrame:16\r\n"));
    }

    #[test]
    fn an_announce_without_a_time_line_gets_the_feature_at_the_end() {
        assert_eq!(
            forward_server_features("v=0\r\n", DESCRIBE_WITH_FEATURES),
            "v=0\r\na=x-nv-video[0].videoSplitEncodeStripsPerFrame:64\r\n"
        );
    }
}
