//! Face detection: "how wide is the closest face, relative to the frame?"

use std::io::Cursor;

use anyhow::{Context, Result};
use rustface::{Detector, ImageData};

use crate::camera::GrayFrame;
use crate::config::DetectorConfig;

/// SeetaFace frontal face model (BSD-2-Clause, see `assets/SEETAFACE-LICENSE`).
static MODEL: &[u8] = include_bytes!("../assets/seeta_fd_frontal_v1.0.bin");

pub struct FaceDetector {
    // Not `Send`: construct it on the thread that uses it.
    inner: Box<dyn Detector>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Detection {
    pub faces: usize,
    /// Width of the largest face divided by the frame width, if any face was found.
    pub largest: Option<f32>,
}

impl FaceDetector {
    pub fn new(cfg: &DetectorConfig) -> Result<Self> {
        let model = rustface::read_model(Cursor::new(MODEL)).context("loading face model")?;
        let mut inner = rustface::create_detector_with_model(model);
        inner.set_min_face_size(cfg.min_face_px.max(20));
        inner.set_score_thresh(cfg.score_threshold);
        inner.set_pyramid_scale_factor(0.8);
        inner.set_slide_window_step(4, 4);
        Ok(Self { inner })
    }

    pub fn detect(&mut self, frame: &GrayFrame) -> Detection {
        if frame.width < 20 || frame.height < 20 {
            return Detection {
                faces: 0,
                largest: None,
            };
        }
        let image = ImageData::new(&frame.data, frame.width, frame.height);
        let faces = self.inner.detect(&image);
        let largest = faces
            .iter()
            .map(|f| f.bbox().width())
            .max()
            .map(|w| (w as f32 / frame.width as f32).min(1.0));
        Detection {
            faces: faces.len(),
            largest,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a binary PGM (P5, maxval 255).
    fn read_pgm(bytes: &[u8]) -> GrayFrame {
        let mut fields = Vec::new();
        let mut pos = 0;
        while fields.len() < 4 {
            while bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            let start = pos;
            while !bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            fields.push(std::str::from_utf8(&bytes[start..pos]).unwrap().to_owned());
        }
        pos += 1; // single whitespace after maxval
        assert_eq!(fields[0], "P5");
        assert_eq!(fields[3], "255");
        let (w, h): (u32, u32) = (fields[1].parse().unwrap(), fields[2].parse().unwrap());
        let data = bytes[pos..pos + (w * h) as usize].to_vec();
        GrayFrame {
            width: w,
            height: h,
            data,
        }
    }

    #[test]
    fn finds_faces_in_fixture() {
        // 480x360 crop of the 1927 Solvay conference photo (public domain), faces ~50px wide.
        let frame = read_pgm(include_bytes!("../tests/fixtures/faces.pgm"));
        let mut det = FaceDetector::new(&DetectorConfig::default()).unwrap();
        let d = det.detect(&frame);
        assert!(d.faces >= 3, "{d:?}");
        let s = d.largest.unwrap();
        assert!((0.07..0.2).contains(&s), "{d:?}");
    }

    #[test]
    fn blank_frame_has_no_faces() {
        let frame = GrayFrame {
            width: 320,
            height: 240,
            data: vec![128; 320 * 240],
        };
        let mut det = FaceDetector::new(&DetectorConfig::default()).unwrap();
        assert_eq!(
            det.detect(&frame),
            Detection {
                faces: 0,
                largest: None
            }
        );
    }
}
