//! The sampling loop: camera → person detection → modulator, with camera retry.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use crate::camera::{self, Camera, RgbFrame};
use crate::config::Config;
use crate::detect::{Detection, PersonDetector};
use crate::modulator::{Modulator, State};

/// How often the modulator is ticked while the camera is unavailable, so it decays to idle.
const IDLE_TICK: Duration = Duration::from_millis(250);
/// Longest wait for a frame before re-checking the stop flag.
const FRAME_WAIT: Duration = Duration::from_millis(200);
/// A camera that produces no frames for this long is treated as failed and reopened.
const STALL_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
pub struct Sample {
    /// `None` while the camera is unavailable.
    pub detection: Option<Detection>,
    pub state: State,
    pub detect_time: Option<Duration>,
    /// Mean luma of the analysed frame (0-255); handy to spot a closed shutter or darkness.
    pub brightness: Option<u8>,
}

/// Runs until `stop` is set, calling `on_sample` for every processed frame (and periodically
/// while the camera is down). Never returns an error: camera problems are logged and retried.
pub fn run(cfg: &Config, stop: &AtomicBool, mut on_sample: impl FnMut(&Sample)) {
    let mut detector = match PersonDetector::new(&cfg.detector) {
        Ok(d) => Some(d),
        Err(e) => {
            log::error!("person detector unavailable, staying idle: {e:#}");
            None
        }
    };
    let mut modulator = Modulator::new(&cfg.proximity, &cfg.output);
    let start = Instant::now();
    let now_s = || start.elapsed().as_secs_f64();
    let retry = Duration::from_secs_f32(cfg.camera.retry_s);

    while !stop.load(Ordering::Relaxed) {
        if let Some(detector) = detector.as_mut() {
            match open_camera(cfg) {
                Ok(mut cam) => {
                    if let Err(e) = sample_loop(
                        cfg,
                        &mut cam,
                        detector,
                        &mut modulator,
                        stop,
                        &now_s,
                        &mut on_sample,
                    ) {
                        log::warn!("camera stopped: {e:#}; retrying in {retry:?}");
                    }
                }
                Err(e) => log::warn!("camera unavailable: {e:#}; retrying in {retry:?}"),
            }
        }
        // Camera is down: let the cat calm down to idle while we wait.
        let until = Instant::now() + retry;
        while !stop.load(Ordering::Relaxed) && Instant::now() < until {
            let state = modulator.update(None, now_s());
            on_sample(&Sample {
                detection: None,
                state,
                detect_time: None,
                brightness: None,
            });
            thread::sleep(IDLE_TICK);
        }
    }
}

fn open_camera(cfg: &Config) -> Result<Camera> {
    let nodes = camera::list_nodes(Path::new(camera::SYSFS_V4L), Path::new("/dev"))?;
    let path = camera::resolve_device(cfg.camera.device.as_deref(), &nodes)?;
    Camera::open(&path, &cfg.camera)
}

fn sample_loop(
    cfg: &Config,
    cam: &mut Camera,
    detector: &mut PersonDetector,
    modulator: &mut Modulator,
    stop: &AtomicBool,
    now_s: &impl Fn() -> f64,
    on_sample: &mut impl FnMut(&Sample),
) -> Result<()> {
    let period = Duration::from_secs_f32(1.0 / cfg.camera.sample_hz);
    let mut next_due = Instant::now();
    let mut frame = RgbFrame::default();
    let mut last_frame = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        // Never block indefinitely: the stop flag must be honoured promptly so the camera is
        // released as soon as the screen unlocks.
        if !cam.wait_frame(FRAME_WAIT)? {
            if last_frame.elapsed() > STALL_TIMEOUT {
                bail!("no frames for {STALL_TIMEOUT:?}");
            }
            continue;
        }
        last_frame = Instant::now();

        let want = Instant::now() >= next_due;
        if !cam.next_frame(want, &mut frame)? {
            continue;
        }
        next_due = Instant::now() + period;

        let t0 = Instant::now();
        let detection = match detector.detect(&frame) {
            Ok(d) => d,
            Err(e) => {
                log::warn!("detection failed, skipping frame: {e:#}");
                continue;
            }
        };
        let detect_time = t0.elapsed();
        let state = modulator.update(detection.largest, now_s());
        on_sample(&Sample {
            detection: Some(detection),
            state,
            detect_time: Some(detect_time),
            brightness: Some(frame.mean()),
        });
    }
    Ok(())
}
