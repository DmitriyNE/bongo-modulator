//! Person detection: "how big is the closest person in the frame?"
//!
//! Runs YOLOX (Megvii, Apache-2.0, trained on COCO) with tract, a pure-Rust ONNX runtime,
//! and keeps only the `person` class. Pre- and post-processing follow upstream YOLOX for the
//! 0.1.1rc0 weights: letterbox to 416x416 (top-left, padded with 114), BGR channel order, raw
//! 0-255 values without mean/std normalization, then grid decoding of the raw outputs.
//!
//! Note: the ONNX demo *at* the 0.1.1rc0 tag still normalizes with ImageNet mean/std, but
//! these weights were trained without it; normalized input yields scores around 0.005.

use std::io::Cursor;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use tract_onnx::prelude::*;

use crate::camera::RgbFrame;
use crate::config::{DetectorConfig, DetectorModel};

/// YOLOX-Tiny and YOLOX-Nano from
/// https://github.com/Megvii-BaseDetection/YOLOX/releases/tag/0.1.1rc0 (Apache-2.0, see
/// `assets/YOLOX-LICENSE`).
static TINY: &[u8] = include_bytes!("../assets/yolox_tiny.onnx");
static NANO: &[u8] = include_bytes!("../assets/yolox_nano.onnx");

/// Square network input size.
const INPUT: usize = 416;
const STRIDES: [usize; 3] = [8, 16, 32];
/// Per anchor: cx, cy, w, h, objectness, then the 80 COCO class scores.
const ROW: usize = 85;
const PERSON: usize = 0;
const PAD: f32 = 114.0;
const NMS_IOU: f32 = 0.45;

type Model = Arc<TypedRunnableModel>;

pub struct PersonDetector {
    model: Model,
    score_threshold: f32,
    /// Grid cell (x, y) and stride for every output row.
    anchors: Vec<(f32, f32, f32)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Detection {
    pub people: usize,
    /// Size of the largest person, as sqrt(box area / frame area), if anyone was found.
    pub largest: Option<f32>,
}

/// A detected box in frame pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoundingBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub score: f32,
}

impl BoundingBox {
    fn area(&self) -> f32 {
        (self.x1 - self.x0).max(0.0) * (self.y1 - self.y0).max(0.0)
    }

    fn iou(&self, other: &Self) -> f32 {
        let inter = BoundingBox {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
            score: 0.0,
        }
        .area();
        let union = self.area() + other.area() - inter;
        if union > 0.0 {
            inter / union
        } else {
            0.0
        }
    }
}

impl PersonDetector {
    pub fn new(cfg: &DetectorConfig) -> Result<Self> {
        let onnx = match cfg.model {
            DetectorModel::Tiny => TINY,
            DetectorModel::Nano => NANO,
        };
        let model = tract_onnx::onnx()
            .model_for_read(&mut Cursor::new(onnx))
            .and_then(|m| m.with_input_fact(0, f32::fact([1, 3, INPUT, INPUT]).into()))
            .and_then(|m| m.into_optimized())
            .and_then(|m| m.into_runnable())
            .context("loading the person detection model")?;
        Ok(Self {
            model,
            score_threshold: cfg.score_threshold,
            anchors: anchors(),
        })
    }

    pub fn detect(&self, frame: &RgbFrame) -> Result<Detection> {
        let boxes = self.boxes(frame)?;
        let frame_area = frame.width as f32 * frame.height as f32;
        let largest = boxes
            .iter()
            .map(|b| (b.area() / frame_area).sqrt().min(1.0))
            .max_by(f32::total_cmp);
        Ok(Detection {
            people: boxes.len(),
            largest,
        })
    }

    /// People in `frame`, after non-maximum suppression, in frame pixel coordinates.
    pub fn boxes(&self, frame: &RgbFrame) -> Result<Vec<BoundingBox>> {
        let (input, ratio) = preprocess(frame)?;
        let outputs = self
            .model
            .run(tvec!(input.into()))
            .context("running the detector")?;
        let output = outputs[0].to_plain_array_view::<f32>()?;
        let Some(rows) = output.as_slice() else {
            bail!("detector output is not contiguous");
        };
        if rows.len() != self.anchors.len() * ROW {
            bail!(
                "detector output has {} values, expected {}",
                rows.len(),
                self.anchors.len() * ROW
            );
        }
        let boxes = decode(
            rows,
            &self.anchors,
            self.score_threshold,
            ratio,
            (frame.width as f32, frame.height as f32),
        );
        Ok(nms(boxes, NMS_IOU))
    }
}

/// Grid cells and strides in the order the model emits its output rows.
fn anchors() -> Vec<(f32, f32, f32)> {
    let mut anchors = Vec::new();
    for stride in STRIDES {
        let cells = INPUT / stride;
        for y in 0..cells {
            for x in 0..cells {
                anchors.push((x as f32, y as f32, stride as f32));
            }
        }
    }
    anchors
}

/// Letterboxes `frame` into the 1x3x416x416 BGR network input (top-left aligned, padded with
/// 114, bilinear resize like OpenCV's INTER_LINEAR, values 0-255). Returns the tensor and the
/// scale factor.
fn preprocess(frame: &RgbFrame) -> Result<(Tensor, f32)> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    if w == 0 || h == 0 || frame.data.len() < w * h * 3 {
        bail!("bad frame {}x{} with {} bytes", w, h, frame.data.len());
    }
    let ratio = (INPUT as f32 / h as f32).min(INPUT as f32 / w as f32);
    let (nw, nh) = (
        ((w as f32 * ratio) as usize).min(INPUT),
        ((h as f32 * ratio) as usize).min(INPUT),
    );
    let plane = INPUT * INPUT;
    let mut data = vec![PAD; 3 * plane];

    // Source coordinate and interpolation weight for each output column / row.
    let sample = |dst: usize, size: usize| {
        let s = ((dst as f32 + 0.5) / ratio - 0.5).clamp(0.0, (size - 1) as f32);
        let i = s.floor() as usize;
        (i, (i + 1).min(size - 1), s - i as f32)
    };
    let cols: Vec<_> = (0..nw).map(|x| sample(x, w)).collect();
    let px = |x: usize, y: usize, c: usize| f32::from(frame.data[(y * w + x) * 3 + c]);

    for y in 0..nh {
        let (y0, y1, fy) = sample(y, h);
        for (x, &(x0, x1, fx)) in cols.iter().enumerate() {
            // Input plane 0 is blue: the model was trained on OpenCV's BGR images.
            for (plane_idx, c) in [2, 1, 0].into_iter().enumerate() {
                let top = px(x0, y0, c) * (1.0 - fx) + px(x1, y0, c) * fx;
                let bottom = px(x0, y1, c) * (1.0 - fx) + px(x1, y1, c) * fx;
                data[plane_idx * plane + y * INPUT + x] = top * (1.0 - fy) + bottom * fy;
            }
        }
    }
    let tensor = Tensor::from_shape(&[1, 3, INPUT, INPUT], &data)?;
    Ok((tensor, ratio))
}

/// Turns raw output rows into person boxes in frame coordinates, clipped to the frame.
fn decode(
    rows: &[f32],
    anchors: &[(f32, f32, f32)],
    score_threshold: f32,
    ratio: f32,
    (frame_w, frame_h): (f32, f32),
) -> Vec<BoundingBox> {
    rows.as_chunks::<ROW>()
        .0
        .iter()
        .zip(anchors)
        .filter_map(|(row, &(gx, gy, stride))| {
            // Objectness and class scores are already sigmoid-activated by the model.
            let score = row[4] * row[5 + PERSON];
            if score.is_nan() || score < score_threshold {
                return None;
            }
            let cx = (row[0] + gx) * stride / ratio;
            let cy = (row[1] + gy) * stride / ratio;
            let bw = row[2].exp() * stride / ratio;
            let bh = row[3].exp() * stride / ratio;
            let b = BoundingBox {
                x0: (cx - bw / 2.0).clamp(0.0, frame_w),
                y0: (cy - bh / 2.0).clamp(0.0, frame_h),
                x1: (cx + bw / 2.0).clamp(0.0, frame_w),
                y1: (cy + bh / 2.0).clamp(0.0, frame_h),
                score,
            };
            (b.area() > 0.0).then_some(b)
        })
        .collect()
}

/// Greedy non-maximum suppression, highest score first.
fn nms(mut boxes: Vec<BoundingBox>, iou: f32) -> Vec<BoundingBox> {
    boxes.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut kept: Vec<BoundingBox> = Vec::new();
    for b in boxes {
        if kept.iter().all(|k| k.iou(&b) <= iou) {
            kept.push(b);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parses a binary PGM (P5, maxval 255).
    fn read_pgm(bytes: &[u8]) -> RgbFrame {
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
        RgbFrame::from_gray(w, h, &bytes[pos..pos + (w * h) as usize])
    }

    fn row(cx: f32, cy: f32, w: f32, h: f32, obj: f32, person: f32) -> [f32; ROW] {
        let mut r = [0f32; ROW];
        r[..6].copy_from_slice(&[cx, cy, w, h, obj, person]);
        r[6] = 0.99; // a confident non-person class must not count
        r
    }

    #[test]
    fn anchors_match_output_layout() {
        let a = anchors();
        assert_eq!(a.len(), 52 * 52 + 26 * 26 + 13 * 13); // 3549 rows
        assert_eq!(a[0], (0.0, 0.0, 8.0));
        assert_eq!(a[53], (1.0, 1.0, 8.0));
        assert_eq!(a[52 * 52], (0.0, 0.0, 16.0));
        assert_eq!(*a.last().unwrap(), (12.0, 12.0, 32.0));
    }

    #[test]
    fn decode_applies_grid_stride_ratio_and_threshold() {
        let anchors = [(2.0, 3.0, 8.0), (0.0, 0.0, 32.0), (5.0, 5.0, 16.0)];
        let mut rows = Vec::new();
        // cx = (0.5 + 2) * 8 = 20, cy = (0.5 + 3) * 8 = 28, w = h = e^0 * 8 = 8 (input px).
        rows.extend(row(0.5, 0.5, 0.0, 0.0, 0.9, 0.9));
        // Below threshold: 0.9 * 0.3 = 0.27.
        rows.extend(row(0.5, 0.5, 0.0, 0.0, 0.9, 0.3));
        // Huge box at the origin gets clipped to the frame.
        rows.extend(row(0.0, 0.0, 3.0, 3.0, 1.0, 1.0));
        let boxes = decode(&rows, &anchors, 0.35, 0.5, (100.0, 80.0));
        assert_eq!(boxes.len(), 2);
        let b = boxes[0];
        // Input coordinates divided by ratio 0.5: center (40, 56), size 16.
        assert_eq!((b.x0, b.y0, b.x1, b.y1), (32.0, 48.0, 48.0, 64.0));
        assert!((b.score - 0.81).abs() < 1e-6);
        let c = boxes[1];
        assert_eq!((c.x0, c.y0, c.x1, c.y1), (0.0, 0.0, 100.0, 80.0));
    }

    #[test]
    fn nms_keeps_best_of_overlapping_boxes() {
        let b = |x0, score| BoundingBox {
            x0,
            y0: 0.0,
            x1: x0 + 10.0,
            y1: 10.0,
            score,
        };
        let kept = nms(vec![b(0.0, 0.5), b(1.0, 0.9), b(50.0, 0.4)], 0.45);
        assert_eq!(kept, vec![b(1.0, 0.9), b(50.0, 0.4)]);
    }

    #[test]
    fn preprocess_letterboxes_bgr_into_the_top_left() {
        // 832x416 pure red frame: scaled by 0.5 into the top 208 rows; the rest is padding.
        let frame = RgbFrame {
            width: 832,
            height: 416,
            data: [255u8, 0, 0].repeat(832 * 416),
        };
        let (t, ratio) = preprocess(&frame).unwrap();
        assert_eq!(ratio, 0.5);
        assert_eq!(t.shape(), [1, 3, INPUT, INPUT]);
        let v = t.to_plain_array_view::<f32>().unwrap();
        // Image area, in B, G, R plane order and raw 0-255 values.
        for (y, x) in [(0, 0), (207, 415)] {
            assert_eq!(
                [v[[0, 0, y, x]], v[[0, 1, y, x]], v[[0, 2, y, x]]],
                [0.0, 0.0, 255.0]
            );
        }
        // Padding below the image.
        for (y, x) in [(208, 0), (415, 415)] {
            assert_eq!([v[[0, 0, y, x]], v[[0, 2, y, x]]], [PAD, PAD]);
        }
    }

    #[test]
    fn both_models_find_people_in_fixture() {
        // 480x360 crop of the 1927 Solvay conference photo (public domain): two rows of people,
        // eight of them at least partly in frame.
        let frame = read_pgm(include_bytes!("../tests/fixtures/people.pgm"));
        for model in [DetectorModel::Tiny, DetectorModel::Nano] {
            let cfg = DetectorConfig {
                model,
                ..DetectorConfig::default()
            };
            let d = PersonDetector::new(&cfg).unwrap().detect(&frame).unwrap();
            assert!(d.people >= 6, "{model:?}: {d:?}");
            let s = d.largest.unwrap();
            assert!((0.4..0.75).contains(&s), "{model:?}: {d:?}");
        }
    }

    #[test]
    fn blank_frame_has_no_people() {
        let frame = RgbFrame {
            width: 640,
            height: 480,
            data: vec![128; 640 * 480 * 3],
        };
        let det = PersonDetector::new(&DetectorConfig::default()).unwrap();
        assert_eq!(
            det.detect(&frame).unwrap(),
            Detection {
                people: 0,
                largest: None
            }
        );
    }
}
