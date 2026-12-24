//! Estimate the interval between a local input and a subsequent video submission.
//! A Ping queued immediately after the input shares its ordered control stream.
//! Only compare host timestamps to host timestamps and client Instants to Instants.
//! This cannot prove that the application has painted the requested change.
use prism_proto::InputEvent;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

// Ordinary RTT pings contain Unix microseconds and never use this bit.
pub(crate) const INPUT_PROBE: u64 = 1 << 63;
const MAX_WAIT: Duration = Duration::from_millis(750);
const MIN_INTERVAL: Duration = Duration::from_millis(250);
const WINDOW: usize = 32;

#[derive(Debug)]
struct Pending {
    id: u64,
    sent: Instant,
    after_host_us: Option<u64>,
    // QUIC video and control streams may be delivered in either order.
    early: VecDeque<(u64, Instant)>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ResponseTimes {
    pub median_ms: f32,
    pub p95_ms: f32,
    pub count: usize,
}

#[derive(Default)]
pub(crate) struct ResponseTracker {
    serial: u64,
    last_sent: Option<Instant>,
    pending: Option<Pending>,
    samples: VecDeque<f32>,
}

impl ResponseTracker {
    pub fn begin(&mut self, event: InputEvent, now: Instant) -> Option<u64> {
        if !matches!(
            event,
            InputEvent::MouseButton { pressed: true, .. }
                | InputEvent::Key { pressed: true, .. }
                | InputEvent::MouseWheel { .. }
        ) || self
            .last_sent
            .is_some_and(|t| now.saturating_duration_since(t) < MIN_INTERVAL)
            || self
                .pending
                .as_ref()
                .is_some_and(|p| now.saturating_duration_since(p.sent) <= MAX_WAIT)
        {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        let id = INPUT_PROBE | self.serial;
        self.last_sent = Some(now);
        self.pending = Some(Pending {
            id,
            sent: now,
            after_host_us: None,
            early: VecDeque::new(),
        });
        Some(id)
    }

    pub fn ack(&mut self, id: u64, host_us: u64, now: Instant) -> Option<ResponseTimes> {
        let pending = self.pending.as_mut()?;
        if pending.id != id || pending.after_host_us.is_some() {
            return None;
        }
        if now.saturating_duration_since(pending.sent) > MAX_WAIT {
            self.pending = None;
            return None;
        }
        pending.after_host_us = Some(host_us);
        let (_, presented) = pending
            .early
            .iter()
            .find(|(ts, _)| *ts > host_us)
            .copied()?;
        self.complete(presented)
    }

    pub fn presented(&mut self, host_us: u64, now: Instant) -> Option<ResponseTimes> {
        if host_us == 0 {
            return None;
        }
        let pending = self.pending.as_mut()?;
        if now.saturating_duration_since(pending.sent) > MAX_WAIT {
            self.pending = None;
            return None;
        }
        match pending.after_host_us {
            Some(start) if host_us > start => self.complete(now),
            Some(_) => None,
            None => {
                // More than 750 ms at the highest advertised frame rate.
                if pending.early.len() >= 128 {
                    self.pending = None;
                    return None;
                }
                pending.early.push_back((host_us, now));
                None
            }
        }
    }

    fn complete(&mut self, presented: Instant) -> Option<ResponseTimes> {
        let elapsed = presented.checked_duration_since(self.pending.take()?.sent)?;
        if self.samples.len() >= WINDOW {
            self.samples.pop_front();
        }
        self.samples.push_back(elapsed.as_secs_f32() * 1_000.0);
        let mut sorted: Vec<_> = self.samples.iter().copied().collect();
        sorted.sort_unstable_by(f32::total_cmp);
        let count = sorted.len();
        Some(ResponseTimes {
            median_ms: sorted[(count - 1) / 2],
            p95_ms: sorted[(count * 95).div_ceil(100) - 1],
            count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHEEL: InputEvent = InputEvent::MouseWheel { dx: 0.0, dy: 1.0 };

    #[test]
    fn marker_excludes_older_frames_and_ignores_unrelated_pongs() {
        let now = Instant::now();
        let mut tracker = ResponseTracker::default();
        assert!(tracker
            .begin(InputEvent::MouseMoveAbs { x: 0.1, y: 0.8 }, now)
            .is_none());
        let id = tracker.begin(WHEEL, now).unwrap();
        assert_ne!(id & INPUT_PROBE, 0);
        assert!(tracker.ack(id + 1, 20, now).is_none());
        assert!(tracker.ack(id, 800, now).is_none());
        assert!(tracker
            .presented(800, now + Duration::from_millis(12))
            .is_none());
        let result = tracker
            .presented(801, now + Duration::from_millis(32))
            .unwrap();
        assert!((result.median_ms - 32.0).abs() < 0.01);
        assert!(tracker
            .presented(802, now + Duration::from_millis(36))
            .is_none());
        assert!(tracker
            .begin(WHEEL, now + Duration::from_millis(100))
            .is_none());
    }

    #[test]
    fn video_before_ack_uses_original_presentation_time_and_expires_idle() {
        let now = Instant::now();
        let mut tracker = ResponseTracker::default();
        let id = tracker.begin(WHEEL, now).unwrap();
        tracker.presented(12, now + Duration::from_millis(10));
        tracker.presented(55, now + Duration::from_millis(34));
        let sample = tracker
            .ack(id, 45, now + Duration::from_millis(77))
            .unwrap();
        assert!((sample.p95_ms - 34.0).abs() < 0.01);
        let id = tracker.begin(WHEEL, now + Duration::from_secs(1)).unwrap();
        tracker.ack(id, 60, now + Duration::from_millis(1020));
        assert!(tracker
            .presented(90, now + Duration::from_secs(2))
            .is_none());
    }

    #[test]
    fn only_recent_samples_contribute_to_percentiles() {
        let mut now = Instant::now();
        let mut tracker = ResponseTracker::default();
        for i in 1..=40 {
            let id = tracker.begin(WHEEL, now).unwrap();
            tracker.ack(id, 100, now);
            let result = tracker
                .presented(101, now + Duration::from_millis(i))
                .unwrap();
            if i == 40 {
                assert_eq!(result.count, 32);
                assert!((result.median_ms - 24.0).abs() < 0.01);
                assert!((result.p95_ms - 39.0).abs() < 0.01);
            }
            now += Duration::from_secs(1);
        }
    }
}
