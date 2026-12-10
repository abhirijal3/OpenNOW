//! What a failed keepalive send does to the stream.
//!
//! The video socket sends a NATT ping and the bundle socket sends ICE binding requests and a NATT
//! ping on a fixed cadence. Before this, any send error other than an ICMP port-unreachable
//! stopped the stream at once, so one `ENOBUFS` or `EINTR` from the kernel ended a healthy session
//! whose media was still arriving. Now a transient error (interrupted, would block, or no buffer
//! space) is skipped and the next scheduled keepalive tries again; only when sends keep failing
//! for longer than the stream's own media timeout, or the error is not transient, does the stream
//! stop. Ported from upstream OpenNOW 45c1ccdd and ca3557c0 (which checked Windows' `WSAENOBUFS`;
//! this checks the platform's `ENOBUFS`). See `docs/upstream-sync-2026-12-09.md`.
//!
//! For example with a 10 s media timeout and a 1 s keepalive cadence: a send fails with
//! `ENOBUFS` at 0 s (logged once as `keepalive_send_deferred`), the sends at 1 s and 2 s fail too
//! and are counted silently, the send at 3 s goes through and logs `keepalive_send_recovered
//! failed_attempts=3 failure_ms=3000`. Had it kept failing, the first failure at or after 10 s
//! would log `keepalive_send_exhausted` and stop the stream with that error.

use std::time::{Duration, Instant};

use crate::nvst::udp_icmp_port_unreachable as is_port_unreachable;

/// What the caller does after a keepalive send.
#[derive(Debug)]
pub(crate) enum KeepaliveSendOutcome {
    /// The packet left. Count it and track its transaction.
    Sent,
    /// The packet did not leave but the stream goes on; the next scheduled keepalive retries.
    Skipped,
    /// Stop the stream with this error.
    Stop(std::io::Error),
}

/// Failure streak and totals for one socket's keepalive sends.
#[derive(Debug, Default)]
pub(crate) struct KeepaliveSendHealth {
    first_failure: Option<Instant>,
    failed_attempts: u64,
    /// Sends skipped for a transient error over the whole stream, for the periodic stats line.
    pub(crate) deferred_total: u64,
}

/// `ENOBUFS`: Linux is the only target; the macOS value keeps tests building on a Mac.
#[cfg(target_os = "linux")]
const ENOBUFS: i32 = libc::ENOBUFS;
#[cfg(not(target_os = "linux"))]
const ENOBUFS: i32 = 55;

fn is_transient(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock
    ) || error.raw_os_error() == Some(ENOBUFS)
}

impl KeepaliveSendHealth {
    /// Records one send's result at `now`. `budget` is the stream's media timeout: transient
    /// failures are tolerated until they have lasted that long. `operation` names the send in logs
    /// (`video-natt-send`, `bundle-natt-send`, `bundle-ice-send`).
    pub(crate) fn record(
        &mut self,
        result: std::io::Result<usize>,
        now: Instant,
        budget: Duration,
        operation: &'static str,
        local_port: u16,
    ) -> KeepaliveSendOutcome {
        let error = match result {
            Ok(_) => {
                if let Some(first_failure) = self.first_failure.take() {
                    opennow_streamer_protocol::rlog!(
                        Info,
                        "keepalive_send_recovered",
                        "operation={operation} local_port={local_port} failed_attempts={} failure_ms={}",
                        self.failed_attempts,
                        now.saturating_duration_since(first_failure).as_millis()
                    );
                }
                self.failed_attempts = 0;
                return KeepaliveSendOutcome::Sent;
            }
            Err(error) => error,
        };
        if let Some(first_failure) = self.first_failure
            && now.saturating_duration_since(first_failure) >= budget
        {
            opennow_streamer_protocol::rlog!(
                Error,
                "keepalive_send_exhausted",
                "operation={operation} local_port={local_port} failed_attempts={} failure_ms={} budget_ms={} kind={:?} os_code={:?} next=stop_stream",
                self.failed_attempts.saturating_add(1),
                now.saturating_duration_since(first_failure).as_millis(),
                budget.as_millis(),
                error.kind(),
                error.raw_os_error()
            );
            return KeepaliveSendOutcome::Stop(error);
        }
        if is_port_unreachable(&error) {
            if self.first_failure.is_some() {
                self.failed_attempts = self.failed_attempts.saturating_add(1);
            }
            return KeepaliveSendOutcome::Skipped;
        }
        if !is_transient(&error) {
            opennow_streamer_protocol::rlog!(
                Error,
                "keepalive_send_failed",
                "operation={operation} local_port={local_port} kind={:?} os_code={:?} next=stop_stream",
                error.kind(),
                error.raw_os_error()
            );
            return KeepaliveSendOutcome::Stop(error);
        }
        self.failed_attempts = self.failed_attempts.saturating_add(1);
        self.first_failure.get_or_insert(now);
        self.deferred_total = self.deferred_total.saturating_add(1);
        if self.failed_attempts == 1 {
            opennow_streamer_protocol::rlog!(
                Warn,
                "keepalive_send_deferred",
                "operation={operation} local_port={local_port} kind={:?} os_code={:?} budget_ms={} next=retry_next_keepalive",
                error.kind(),
                error.raw_os_error(),
                budget.as_millis()
            );
        }
        KeepaliveSendOutcome::Skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUDGET: Duration = Duration::from_secs(10);

    fn record(health: &mut KeepaliveSendHealth, result: std::io::Result<usize>, at: Instant) -> KeepaliveSendOutcome {
        health.record(result, at, BUDGET, "video-natt-send", 49_000)
    }

    #[test]
    fn one_transient_failure_skips_a_keepalive_and_the_next_send_recovers() {
        for error in [
            std::io::Error::from_raw_os_error(ENOBUFS),
            std::io::Error::from(std::io::ErrorKind::Interrupted),
            std::io::Error::from(std::io::ErrorKind::WouldBlock),
        ] {
            let start = Instant::now();
            let mut health = KeepaliveSendHealth::default();
            assert!(matches!(record(&mut health, Err(error), start), KeepaliveSendOutcome::Skipped));
            assert_eq!(health.deferred_total, 1);
            assert!(matches!(record(&mut health, Ok(64), start + Duration::from_secs(1)), KeepaliveSendOutcome::Sent));
            assert_eq!((health.first_failure, health.failed_attempts), (None, 0));
        }
    }

    #[test]
    fn failures_that_outlast_the_media_timeout_stop_the_stream() {
        let start = Instant::now();
        let mut health = KeepaliveSendHealth::default();
        for second in 0..10 {
            let error = std::io::Error::from_raw_os_error(ENOBUFS);
            assert!(matches!(record(&mut health, Err(error), start + Duration::from_secs(second)), KeepaliveSendOutcome::Skipped),
                "second {second}"
            );
        }
        let error = std::io::Error::from_raw_os_error(ENOBUFS);
        match record(&mut health, Err(error), start + BUDGET) {
            KeepaliveSendOutcome::Stop(error) => assert_eq!(error.raw_os_error(), Some(ENOBUFS)),
            other => panic!("expected stop, got {other:?}"),
        }
        assert_eq!(health.deferred_total, 10);
    }

    #[test]
    fn a_success_resets_the_streak_so_spread_out_failures_never_stop() {
        let start = Instant::now();
        let mut health = KeepaliveSendHealth::default();
        for minute in 0..5 {
            let at = start + Duration::from_secs(60 * minute);
            let error = std::io::Error::from(std::io::ErrorKind::Interrupted);
            assert!(matches!(record(&mut health, Err(error), at), KeepaliveSendOutcome::Skipped));
            assert!(matches!(record(&mut health, Ok(1), at + Duration::from_secs(1)), KeepaliveSendOutcome::Sent));
        }
        assert_eq!(health.deferred_total, 5);
    }

    #[test]
    fn a_hard_error_stops_at_once_and_port_unreachable_is_ignored() {
        let start = Instant::now();
        let mut health = KeepaliveSendHealth::default();
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(matches!(record(&mut health, Err(reset), start), KeepaliveSendOutcome::Skipped));
        assert_eq!(health.deferred_total, 0, "unreachable is not a deferred send");
        let unroutable = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(matches!(record(&mut health, Err(unroutable), start), KeepaliveSendOutcome::Stop(_)));
    }

    #[test]
    fn port_unreachable_does_not_extend_a_streak_past_its_budget() {
        let start = Instant::now();
        let mut health = KeepaliveSendHealth::default();
        let error = std::io::Error::from(std::io::ErrorKind::WouldBlock);
        assert!(matches!(record(&mut health, Err(error), start), KeepaliveSendOutcome::Skipped));
        let reset = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        assert!(matches!(record(&mut health, Err(reset), start + BUDGET), KeepaliveSendOutcome::Stop(_)));
    }
}
