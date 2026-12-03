//! Speed, percent and time remaining for the copy in progress.
//!
//! The executor reports bytes. This module turns those bytes, the queued
//! plans still waiting, and the time since the session started into the two
//! bars and the single status line under the title bar.

use std::time::{Duration, Instant};

use rsyncstat_exec::TransferProgress;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TransferView {
    pub(super) file_fraction: f64,
    pub(super) queue_fraction: f64,
    pub(super) line: String,
    pub(super) rel: String,
}

#[derive(Clone, Debug)]
pub(super) struct TransferSample {
    pub(super) file_done: u64,
    pub(super) file_total: u64,
    pub(super) file_settled: bool,
    pub(super) queue_done: u64,
    pub(super) queue_total: u64,
    pub(super) bytes_written: u64,
    pub(super) elapsed: Duration,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct TransferRates {
    pub(super) speed_bps: Option<f64>,
    pub(super) file_fraction: f64,
    pub(super) queue_fraction: f64,
    pub(super) file_eta: Option<Duration>,
    pub(super) queue_eta: Option<Duration>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TransferTrack {
    active: bool,
    started: Option<Instant>,
    /// Bytes written by plans that already finished in this session.
    bytes_before_plan: u64,
    /// Bytes written by the plan that is running, including the open attempt.
    plan_bytes_written: u64,
    /// Planned bytes of plans that already finished in this session.
    finished_plans: u64,
    plan_done: u64,
    plan_total: u64,
    file_done: u64,
    file_total: u64,
    file_settled: bool,
    rel: String,
}

impl TransferTrack {
    pub(super) fn is_active(&self) -> bool {
        self.active
    }

    /// First copy of a session. Later queued plans use [`Self::continue_with`].
    pub(super) fn begin(&mut self, plan_bytes: u64) {
        *self = Self {
            active: true,
            started: Some(Instant::now()),
            plan_total: plan_bytes,
            ..Self::default()
        };
    }

    /// The plan that just finished copied `copied` bytes. Fold it into the session.
    pub(super) fn note_copied(&mut self, copied: u64) {
        self.plan_bytes_written = copied;
        self.plan_done = self.plan_total;
        self.file_settled = true;
        self.file_done = self.file_total;
    }

    /// Start the next queued plan without resetting the session clock or totals.
    pub(super) fn continue_with(&mut self, plan_bytes: u64) {
        self.finished_plans = self.finished_plans.saturating_add(self.plan_total);
        self.bytes_before_plan = self
            .bytes_before_plan
            .saturating_add(self.plan_bytes_written);
        self.plan_bytes_written = 0;
        self.plan_done = 0;
        self.plan_total = plan_bytes;
        self.file_done = 0;
        self.file_total = 0;
        self.file_settled = false;
        self.rel.clear();
        self.active = true;
        if self.started.is_none() {
            self.started = Some(Instant::now());
        }
    }

    pub(super) fn apply(&mut self, event: &TransferProgress) {
        self.active = true;
        if self.started.is_none() {
            self.started = Some(Instant::now());
        }
        self.plan_bytes_written = event.bytes_written;
        self.plan_done = event.plan_done;
        self.plan_total = event.plan_total;
        self.file_done = event.file_done;
        self.file_total = event.file_total;
        self.file_settled = event.file_settled;
        self.rel.clone_from(&event.rel);
    }

    pub(super) fn finish(&mut self) {
        *self = Self::default();
    }

    pub(super) fn view(&self, pending_bytes: u64, now: Instant) -> TransferView {
        let elapsed = self
            .started
            .map(|start| now.saturating_duration_since(start))
            .unwrap_or_default();
        self.view_after(pending_bytes, elapsed)
    }

    pub(super) fn view_after(&self, pending_bytes: u64, elapsed: Duration) -> TransferView {
        let rates = transfer_rates(&self.sample(pending_bytes, elapsed));
        TransferView {
            file_fraction: rates.file_fraction,
            queue_fraction: rates.queue_fraction,
            line: transfer_line(&rates),
            rel: self.rel.clone(),
        }
    }

    fn sample(&self, pending_bytes: u64, elapsed: Duration) -> TransferSample {
        TransferSample {
            file_done: self.file_done,
            file_total: self.file_total,
            file_settled: self.file_settled,
            queue_done: self.finished_plans.saturating_add(self.plan_done),
            queue_total: self
                .finished_plans
                .saturating_add(self.plan_total)
                .saturating_add(pending_bytes),
            bytes_written: self
                .bytes_before_plan
                .saturating_add(self.plan_bytes_written),
            elapsed,
        }
    }
}

/// Copy speed is bytes actually written divided by time since the session started.
pub(super) fn speed_bps(bytes_written: u64, elapsed: Duration) -> Option<f64> {
    let secs = elapsed.as_secs_f64();
    if bytes_written == 0 || !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some(bytes_written as f64 / secs)
}

/// `settled` marks an empty file done. Otherwise `0 / 0` stays at zero.
pub(super) fn byte_fraction(done: u64, total: u64, settled: bool) -> f64 {
    if settled || (total > 0 && done >= total) {
        1.0
    } else if total == 0 {
        0.0
    } else {
        (done as f64 / total as f64).clamp(0.0, 1.0)
    }
}

pub(super) fn transfer_rates(sample: &TransferSample) -> TransferRates {
    let speed = speed_bps(sample.bytes_written, sample.elapsed);
    TransferRates {
        speed_bps: speed,
        file_fraction: byte_fraction(sample.file_done, sample.file_total, sample.file_settled),
        queue_fraction: byte_fraction(sample.queue_done, sample.queue_total, false),
        file_eta: eta(
            bytes_left(sample.file_done, sample.file_total, sample.file_settled),
            speed,
        ),
        queue_eta: eta(
            bytes_left(sample.queue_done, sample.queue_total, false),
            speed,
        ),
    }
}

fn bytes_left(done: u64, total: u64, settled: bool) -> u64 {
    if settled {
        0
    } else {
        total.saturating_sub(done.min(total))
    }
}

/// Remaining bytes at the measured speed. A fraction of a second still shows one second.
pub(super) fn eta(remaining: u64, speed_bps: Option<f64>) -> Option<Duration> {
    if remaining == 0 {
        return Some(Duration::ZERO);
    }
    let speed = speed_bps.filter(|speed| speed.is_finite() && *speed > 0.0)?;
    let secs = (remaining as f64 / speed).ceil();
    if !secs.is_finite() || secs < 1.0 {
        return Some(Duration::from_secs(1));
    }
    if secs >= u64::MAX as f64 {
        return Some(Duration::from_secs(u64::MAX));
    }
    Some(Duration::from_secs(secs as u64))
}

pub(super) fn transfer_line(rates: &TransferRates) -> String {
    format!(
        "{} · file {} ({}) · queue {} ({})",
        format_speed(rates.speed_bps),
        format_percent(rates.file_fraction),
        format_eta(rates.file_eta),
        format_percent(rates.queue_fraction),
        format_eta(rates.queue_eta),
    )
}

pub(super) fn format_speed(bps: Option<f64>) -> String {
    let Some(bps) = bps.filter(|bps| bps.is_finite() && *bps >= 0.0) else {
        return "—".to_string();
    };
    format!("{}/s", rsyncstat_model::format_bytes(bps.round() as u64, 1))
}

pub(super) fn format_percent(fraction: f64) -> String {
    if !fraction.is_finite() || fraction <= 0.0 {
        return "0%".to_string();
    }
    if fraction >= 1.0 {
        return "100%".to_string();
    }
    format!("{}%", (fraction * 100.0).floor() as u64)
}

pub(super) fn format_eta(eta: Option<Duration>) -> String {
    let Some(eta) = eta else {
        return "—".to_string();
    };
    let secs = eta.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> TransferSample {
        TransferSample {
            file_done: 2_048,
            file_total: 4_096,
            file_settled: false,
            queue_done: 4_096,
            queue_total: 16_384,
            bytes_written: 4_096,
            elapsed: Duration::from_secs(2),
        }
    }

    #[test]
    fn speed_is_written_bytes_over_elapsed() {
        let rates = transfer_rates(&sample());
        assert!((rates.speed_bps.unwrap() - 2_048.0).abs() < 1e-6);
        assert!((rates.file_fraction - 0.5).abs() < 1e-9);
        assert!((rates.queue_fraction - 0.25).abs() < 1e-9);
        assert_eq!(rates.file_eta, Some(Duration::from_secs(1)));
        assert_eq!(rates.queue_eta, Some(Duration::from_secs(6)));
        assert_eq!(
            transfer_line(&rates),
            "2.0 KiB/s · file 50% (1s) · queue 25% (6s)"
        );
    }

    #[test]
    fn no_bytes_yet_hides_speed_and_estimates() {
        let mut idle = sample();
        idle.bytes_written = 0;
        let rates = transfer_rates(&idle);
        assert_eq!(rates.speed_bps, None);
        assert_eq!(rates.file_eta, None);
        assert_eq!(rates.queue_eta, None);
        assert_eq!(transfer_line(&rates), "— · file 50% (—) · queue 25% (—)");
    }

    #[test]
    fn zero_elapsed_does_not_divide() {
        assert_eq!(speed_bps(100, Duration::ZERO), None);
        assert_eq!(speed_bps(0, Duration::from_secs(3)), None);
    }

    #[test]
    fn settled_empty_file_is_done_and_a_short_remainder_rounds_up() {
        assert!((byte_fraction(0, 0, true) - 1.0).abs() < 1e-9);
        assert!((byte_fraction(0, 0, false) - 0.0).abs() < 1e-9);
        assert_eq!(
            eta(1, Some(10_000.0)),
            Some(Duration::from_secs(1)),
            "a fraction of a second still shows 1s"
        );
        assert_eq!(eta(0, None), Some(Duration::ZERO));
        assert_eq!(format_eta(Some(Duration::from_secs(0))), "0s");
        assert_eq!(format_eta(Some(Duration::from_secs(65))), "1m 5s");
        assert_eq!(format_eta(Some(Duration::from_secs(3_660))), "1h 1m");
        assert_eq!(format_percent(0.996), "99%");
        assert_eq!(format_percent(1.0), "100%");
    }

    #[test]
    fn queued_bytes_extend_the_session_total() {
        let mut track = TransferTrack::default();
        assert!(!track.is_active());
        track.begin(1_000);
        track.apply(&TransferProgress {
            file_index: 1,
            file_count: 1,
            rel: "a.bin".into(),
            file_done: 400,
            file_total: 1_000,
            file_settled: false,
            bytes_written: 400,
            plan_done: 400,
            plan_total: 1_000,
        });
        let mid = track.view_after(500, Duration::from_secs(1));
        assert!((mid.file_fraction - 0.4).abs() < 1e-9);
        assert!((mid.queue_fraction - 400.0 / 1_500.0).abs() < 1e-9);
        assert_eq!(mid.rel, "a.bin");

        track.note_copied(1_000);
        track.continue_with(800);
        let next = track.view_after(200, Duration::from_secs(2));
        assert_eq!(next.file_fraction, 0.0);
        assert!((next.queue_fraction - 1_000.0 / 2_000.0).abs() < 1e-9);
        assert!(next.line.starts_with("500 B/s"));

        track.finish();
        assert!(!track.is_active());
        let idle = track.view_after(0, Duration::ZERO);
        assert_eq!(idle.file_fraction, 0.0);
        assert_eq!(idle.queue_fraction, 0.0);
    }
}
