use super::{AbrSample, WanAbrController};
use prism_proto::{ControlMessage, StreamConfig, VideoCodec};

/// One owner for user settings and network adjustments. A network sample must
/// never restore the previous codec or override a newly selected manual cap.
pub(super) struct StreamPolicy {
    user: StreamConfig,
    adaptive: bool,
    network: WanAbrController,
}

impl StreamPolicy {
    pub fn new(user: StreamConfig) -> Self {
        Self {
            user,
            adaptive: false,
            network: WanAbrController::new(user.bitrate_kbps),
        }
    }

    pub fn configure(&mut self, user: StreamConfig, adaptive: bool) {
        if self.user.bitrate_kbps != user.bitrate_kbps || self.user.codec != user.codec {
            self.network = WanAbrController::new(user.bitrate_kbps);
        }
        self.user = user;
        self.adaptive = adaptive;
    }

    pub fn adaptive(&self) -> bool {
        self.adaptive
    }

    pub fn effective(&self) -> StreamConfig {
        let mut config = self.user;
        let max_fps = config.target_fps.clamp(15, 240);
        let budget = self.network.cur_bitrate_kbps;
        // Lossless tiles have no bitrate setting. Recreating that encoder on
        // every bandwidth change would force a full-screen replacement.
        if config.codec != VideoCodec::LosslessRgbTile {
            config.bitrate_kbps = budget;
        }
        config.target_fps = if self.adaptive {
            fps_for_budget(max_fps, budget, self.network.max_bitrate_kbps)
        } else {
            max_fps
        };
        config
    }

    pub fn status(&self) -> ControlMessage {
        let config = self.effective();
        ControlMessage::RefreshStatus {
            adaptive: self.adaptive,
            max_fps: self.user.target_fps,
            limit_fps: config.target_fps,
            limit_kbps: if config.codec == VideoCodec::LosslessRgbTile {
                0
            } else {
                config.bitrate_kbps
            },
        }
    }

    pub fn observe(&mut self, mut sample: AbrSample, frames_sent: u32) -> bool {
        // A single large keyframe after idle is not evidence of a slow link.
        if frames_sent < 8 && sample.send_backlog_events < 2 {
            return false;
        }
        let previous = self.effective();
        // With fewer than a quarter of the expected updates in two seconds,
        // measured throughput mostly reflects how little the desktop changed.
        // Still react to sustained queue pressure, loss or rising RTT, but don't
        // use this rate as the link capacity and jump straight to the floor.
        if frames_sent.saturating_mul(2) < u32::from(previous.target_fps) {
            sample.goodput_kbps = 0;
        }
        self.network.update(sample);
        self.effective() != previous
    }
}

// Preserve approximately the same bits per moving frame when bandwidth drops.
// Changes happen only across the network controller's hysteresis windows.
fn fps_for_budget(ceiling: u16, budget: u32, maximum: u32) -> u16 {
    if budget >= maximum {
        return ceiling;
    }
    let target = (u64::from(budget) * u64::from(ceiling) / u64::from(maximum)) as u16;
    [15u16, 24, 30, 45, 60, 90, 120, 144, 180, 240]
        .into_iter()
        .filter(|&fps| fps <= ceiling)
        .chain([ceiling])
        .min_by_key(|fps| fps.abs_diff(target))
        .unwrap_or(ceiling)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(congested: bool) -> AbrSample {
        AbrSample {
            rtt_ms: if congested { 105 } else { 40 },
            loss_rate: if congested { 0.05 } else { 0.0 },
            goodput_kbps: if congested { 5_000 } else { 14_000 },
            send_backlog_events: if congested { 3 } else { 0 },
        }
    }

    #[test]
    fn adaptive_preserves_detail_under_pressure_and_recovers() {
        let cfg = StreamConfig {
            bitrate_kbps: 15_000,
            target_fps: 120,
            ..Default::default()
        };
        let mut rate = StreamPolicy::new(cfg);
        rate.configure(cfg, true);
        assert!(!rate.observe(sample(false), 240));
        assert!(rate.observe(sample(true), 150));
        let slow = rate.effective();
        assert_eq!((slow.target_fps, slow.bitrate_kbps), (30, 4_500));
        assert!(!rate.observe(sample(true), 60));
        assert!(!rate.observe(sample(false), 60));
        assert_eq!(rate.effective(), slow);
        for _ in 0..30 {
            rate.observe(sample(false), 60);
            assert!(rate.effective().target_fps <= 120);
        }
        assert_eq!(rate.effective(), cfg);
    }

    #[test]
    fn a_few_desktop_updates_do_not_set_the_bandwidth_ceiling() {
        let cfg = StreamConfig {
            target_fps: 60,
            bitrate_kbps: 15_000,
            ..Default::default()
        };
        let mut rate = StreamPolicy::new(cfg);
        rate.configure(cfg, true);
        let mut sparse = sample(false);
        sparse.goodput_kbps = 800;
        sparse.send_backlog_events = 1;
        assert!(!rate.observe(sparse, 11));
        sparse.send_backlog_events = 3;
        assert!(rate.observe(sparse, 11));
        assert_eq!(rate.effective().bitrate_kbps, 10_800);
        assert_eq!(rate.effective().target_fps, 45);
    }

    #[test]
    fn recovery_can_leave_the_minimum_bitrate() {
        let cfg = StreamConfig {
            target_fps: 60,
            bitrate_kbps: 15_000,
            ..Default::default()
        };
        let mut rate = StreamPolicy::new(cfg);
        rate.configure(cfg, true);
        let mut severe = sample(true);
        severe.goodput_kbps = 1_000;
        assert!(rate.observe(severe, 60));
        assert_eq!(rate.effective().bitrate_kbps, 2_000);
        assert_eq!(rate.effective().target_fps, 15);
        for _ in 0..30 {
            rate.observe(sample(false), 30);
        }
        assert_eq!(rate.effective(), cfg);
    }

    #[test]
    fn sparse_updates_and_manual_rates_are_not_throttled() {
        let cfg = StreamConfig::default();
        let mut rate = StreamPolicy::new(cfg);
        rate.configure(cfg, true);
        let mut sparse = sample(true);
        sparse.send_backlog_events = 1;
        assert!(!rate.observe(sparse, 2));
        assert_eq!(rate.effective(), cfg);
        rate.configure(cfg, false);
        assert!(rate.observe(sample(true), 80));
        assert_eq!(rate.effective().target_fps, cfg.target_fps);
        rate.configure(cfg, true);
        assert!(rate.effective().target_fps < cfg.target_fps);
        let new = StreamConfig {
            bitrate_kbps: 40_000,
            ..cfg
        };
        rate.configure(new, true);
        assert_eq!(rate.effective(), new);
    }
}
