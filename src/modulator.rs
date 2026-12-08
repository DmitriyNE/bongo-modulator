//! Turns "how big is the closest face" into "how fast should the cat bongo".
//!
//! Pure logic with explicit time, so it can be unit-tested without a camera.

use crate::config::{OutputConfig, ProximityConfig};

/// Longest time step honoured by the smoother, so a stalled camera doesn't cause a jump.
const MAX_DT_S: f32 = 2.0;

#[derive(Debug, Clone)]
pub struct Modulator {
    prox: ProximityConfig,
    idle_fps: f32,
    max_fps: f32,
    excitement: f32,
    last_target: f32,
    last_seen_s: Option<f64>,
    last_update_s: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct State {
    /// Where excitement is heading this step.
    pub target: f32,
    /// Smoothed excitement in [0, 1].
    pub excitement: f32,
    pub fps: f32,
}

impl Modulator {
    pub fn new(prox: &ProximityConfig, out: &OutputConfig) -> Self {
        Self {
            prox: prox.clone(),
            idle_fps: out.idle_fps,
            max_fps: out.max_fps,
            excitement: 0.0,
            last_target: 0.0,
            last_seen_s: None,
            last_update_s: None,
        }
    }

    /// Maps a face width fraction to a target excitement in [0, 1].
    pub fn target_for(&self, face_fraction: f32) -> f32 {
        let p = &self.prox;
        ((face_fraction - p.far) / (p.near - p.far)).clamp(0.0, 1.0)
    }

    pub fn fps_for(&self, excitement: f32) -> f32 {
        self.idle_fps + (self.max_fps - self.idle_fps) * excitement.clamp(0.0, 1.0)
    }

    /// Feeds one observation. `face_fraction` is the largest face's width divided by the frame
    /// width, or `None` when no face was found. `now_s` is a monotonic timestamp in seconds.
    pub fn update(&mut self, face_fraction: Option<f32>, now_s: f64) -> State {
        let target = match face_fraction {
            Some(s) => {
                let t = self.target_for(s);
                self.last_target = t;
                self.last_seen_s = Some(now_s);
                t
            }
            None => match self.last_seen_s {
                Some(seen) if now_s - seen <= f64::from(self.prox.hold_s) => self.last_target,
                _ => 0.0,
            },
        };

        let dt = match self.last_update_s {
            Some(prev) => ((now_s - prev) as f32).clamp(0.0, MAX_DT_S),
            None => 0.0,
        };
        self.last_update_s = Some(now_s);

        let tau = if target > self.excitement {
            self.prox.attack_s
        } else {
            self.prox.release_s
        };
        let alpha = 1.0 - (-dt / tau).exp();
        self.excitement += (target - self.excitement) * alpha;

        State {
            target,
            excitement: self.excitement,
            fps: self.fps_for(self.excitement),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modulator() -> Modulator {
        Modulator::new(&ProximityConfig::default(), &OutputConfig::default())
    }

    /// Runs `secs` seconds of updates at 10 Hz starting at `t0`; returns the last state.
    fn run(m: &mut Modulator, face: Option<f32>, t0: f64, secs: f64) -> State {
        let steps = (secs * 10.0).round() as usize;
        let mut st = m.update(face, t0);
        for i in 1..=steps {
            st = m.update(face, t0 + i as f64 * 0.1);
        }
        st
    }

    #[test]
    fn target_mapping_is_clamped_linear() {
        let m = modulator();
        assert_eq!(m.target_for(0.0), 0.0);
        assert_eq!(m.target_for(0.06), 0.0);
        assert!((m.target_for(0.205) - 0.5).abs() < 1e-4);
        assert_eq!(m.target_for(0.35), 1.0);
        assert_eq!(m.target_for(0.9), 1.0);
    }

    #[test]
    fn fps_mapping_spans_idle_to_max() {
        let m = modulator();
        assert_eq!(m.fps_for(0.0), 2.0);
        assert_eq!(m.fps_for(1.0), 20.0);
        assert_eq!(m.fps_for(0.5), 11.0);
        assert_eq!(m.fps_for(7.0), 20.0);
    }

    #[test]
    fn nobody_around_stays_idle() {
        let mut m = modulator();
        let st = run(&mut m, None, 0.0, 10.0);
        assert_eq!(st.excitement, 0.0);
        assert_eq!(st.fps, 2.0);
    }

    #[test]
    fn close_face_ramps_up_fast() {
        let mut m = modulator();
        // Attack tau is 0.3 s: after 1.5 s (5 tau) we should be within 1% of max.
        let st = run(&mut m, Some(0.5), 0.0, 1.5);
        assert!(st.excitement > 0.99, "{st:?}");
        assert!(st.fps > 19.8, "{st:?}");
    }

    #[test]
    fn brief_dropouts_are_held() {
        let mut m = modulator();
        run(&mut m, Some(0.5), 0.0, 2.0);
        // 0.8 s without a face is inside hold_s = 1.0: target stays at 1.
        let st = run(&mut m, None, 2.1, 0.7);
        assert_eq!(st.target, 1.0);
        assert!(st.excitement > 0.99, "{st:?}");
    }

    #[test]
    fn calms_down_slowly_after_hold() {
        let mut m = modulator();
        run(&mut m, Some(0.5), 0.0, 2.0);
        // Hold ends at t=3.0. One second later (0.4 release tau) we're still clearly excited.
        let st = run(&mut m, None, 2.1, 1.9);
        assert_eq!(st.target, 0.0);
        assert!(st.excitement > 0.5 && st.excitement < 0.95, "{st:?}");
        // After 15 s it's back to idle.
        let st = run(&mut m, None, 4.1, 15.0);
        assert!(st.excitement < 0.01, "{st:?}");
    }

    #[test]
    fn time_gaps_do_not_overshoot() {
        let mut m = modulator();
        m.update(Some(0.5), 0.0);
        let st = m.update(Some(0.5), 1000.0);
        assert!(st.excitement <= 1.0 && st.excitement > 0.99);
        // Time going backwards is treated as dt = 0.
        let st2 = m.update(Some(0.06), 999.0);
        assert_eq!(st2.excitement, st.excitement);
    }
}
