//! Webcam discovery, selection and RGB frame capture.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Cursor};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use linuxvideo::format::{PixFormat, PixelFormat};
use linuxvideo::stream::ReadStream;
use linuxvideo::{BufType, CapabilityFlags, Device, Fract};

use crate::config::{expand_tilde, CameraConfig};

pub const SYSFS_V4L: &str = "/sys/class/video4linux";
pub const DEV_BY_ID: &str = "/dev/v4l/by-id";

/// A V4L2 video node as described by sysfs.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Kernel name, e.g. `video0`.
    pub kernel: String,
    pub dev_path: PathBuf,
    pub name: String,
    /// The node's index within its physical device. UVC exposes capture on index 0 and
    /// metadata on index 1.
    pub index: u32,
}

impl Node {
    fn number(&self) -> u32 {
        self.kernel
            .trim_start_matches("video")
            .parse()
            .unwrap_or(u32::MAX)
    }
}

/// Lists `video*` nodes from a sysfs-like directory, sorted by number.
pub fn list_nodes(sysfs: &Path, dev: &Path) -> io::Result<Vec<Node>> {
    let mut nodes = Vec::new();
    for entry in fs::read_dir(sysfs)? {
        let entry = entry?;
        let kernel = entry.file_name().to_string_lossy().into_owned();
        if !kernel.starts_with("video") {
            continue;
        }
        let read = |f: &str| fs::read_to_string(entry.path().join(f)).map(|s| s.trim().to_owned());
        let name = read("name").unwrap_or_default();
        let index = read("index").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        nodes.push(Node {
            dev_path: dev.join(&kernel),
            kernel,
            name,
            index,
        });
    }
    nodes.sort_by_key(Node::number);
    Ok(nodes)
}

/// Picks the device path for a `camera.device` setting.
///
/// - An absolute path (or `~/...`) is used as-is.
/// - Any other string is a case-insensitive substring of the camera name; the capture node
///   (sysfs index 0) of the first match is used.
/// - `None` picks the first capture node.
pub fn resolve_device(spec: Option<&str>, nodes: &[Node]) -> Result<PathBuf> {
    let capture_nodes = || nodes.iter().filter(|n| n.index == 0);
    match spec.map(str::trim) {
        Some(s) if s.starts_with('/') || s.starts_with('~') => {
            Ok(expand_tilde(s, std::env::var_os("HOME")))
        }
        Some(s) if !s.is_empty() => {
            let needle = s.to_lowercase();
            capture_nodes()
                .find(|n| n.name.to_lowercase().contains(&needle))
                .map(|n| n.dev_path.clone())
                .ok_or_else(|| {
                    let names: Vec<_> = capture_nodes().map(|n| n.name.as_str()).collect();
                    anyhow!("no camera name contains {s:?}; available: {names:?}")
                })
        }
        _ => capture_nodes()
            .next()
            .map(|n| n.dev_path.clone())
            .ok_or_else(|| anyhow!("no video capture devices found")),
    }
}

/// Maps canonical device paths to their `/dev/v4l/by-id` symlinks.
pub fn by_id_links(dir: &Path) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    let mut map: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(target) = fs::canonicalize(entry.path()) {
                map.entry(target).or_default().push(entry.path());
            }
        }
    }
    map
}

/// An 8-bit RGB frame, pixels interleaved row by row.
#[derive(Debug, Clone, Default)]
pub struct RgbFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl RgbFrame {
    /// Builds a color frame from 8-bit grayscale (each value copied to R, G and B).
    #[cfg(test)]
    pub fn from_gray(width: u32, height: u32, gray: &[u8]) -> Self {
        Self {
            width,
            height,
            data: gray.iter().flat_map(|&v| [v, v, v]).collect(),
        }
    }

    /// Mean brightness (0-255); handy to spot a closed shutter or a dark room.
    pub fn mean(&self) -> u8 {
        if self.data.is_empty() {
            return 0;
        }
        let sum: u64 = self.data.iter().map(|&p| u64::from(p)).sum();
        (sum / self.data.len() as u64) as u8
    }
}

/// Converts packed YUYV (Y0 U Y1 V, BT.601 limited range as UVC cameras send it) to RGB.
pub fn yuyv_to_rgb(
    src: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    out: &mut RgbFrame,
) -> Result<()> {
    let (w, h, stride) = (width as usize, height as usize, stride as usize);
    if w % 2 != 0 || stride < w * 2 || h == 0 || src.len() < stride * (h - 1) + w * 2 {
        bail!(
            "bad YUYV buffer: {} bytes for {width}x{height} stride {stride}",
            src.len()
        );
    }
    out.width = width;
    out.height = height;
    out.data.clear();
    out.data.reserve(w * h * 3);
    for row in src.chunks(stride).take(h) {
        for px in row[..w * 2].as_chunks::<4>().0 {
            let (u, v) = (i32::from(px[1]) - 128, i32::from(px[3]) - 128);
            for y in [px[0], px[2]] {
                let c = 298 * (i32::from(y) - 16) + 128;
                let clamp = |x: i32| (x >> 8).clamp(0, 255) as u8;
                out.data.extend_from_slice(&[
                    clamp(c + 409 * v),
                    clamp(c - 100 * u - 208 * v),
                    clamp(c + 516 * u),
                ]);
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Encoding {
    Yuyv,
    Mjpeg,
}

/// An open, streaming camera.
pub struct Camera {
    stream: ReadStream,
    encoding: Encoding,
    width: u32,
    height: u32,
    stride: u32,
}

impl Camera {
    pub fn open(path: &Path, cfg: &CameraConfig) -> Result<Self> {
        let device = Device::open(path).with_context(|| format!("opening {}", path.display()))?;
        let caps = device.capabilities()?;
        if !caps
            .device_capabilities()
            .contains(CapabilityFlags::VIDEO_CAPTURE)
        {
            bail!(
                "{} ({}) is not a video capture node",
                path.display(),
                caps.card()
            );
        }

        let offered: Vec<PixelFormat> = device
            .formats(BufType::VIDEO_CAPTURE)
            .filter_map(|f| f.ok().map(|f| f.pixel_format()))
            .collect();
        let pixel_format = [PixelFormat::YUYV, PixelFormat::MJPG]
            .into_iter()
            .find(|pf| offered.contains(pf))
            .ok_or_else(|| anyhow!("camera offers neither YUYV nor MJPG (has {offered:?})"))?;

        let capture = device
            .video_capture(PixFormat::new(cfg.width, cfg.height, pixel_format))
            .context("negotiating capture format")?;
        let fmt = capture.format();
        let (width, height, stride, pf) = (
            fmt.width(),
            fmt.height(),
            fmt.bytes_per_line(),
            fmt.pixel_format(),
        );
        let encoding = match pf {
            PixelFormat::YUYV => Encoding::Yuyv,
            PixelFormat::MJPG | PixelFormat::JPEG => Encoding::Mjpeg,
            other => bail!("driver switched to unsupported pixel format {other}"),
        };

        // Ask for a frame rate near the sample rate to save USB bandwidth. Cameras only offer
        // discrete rates, and some refuse entirely; either way capture still works.
        let want = (cfg.sample_hz.ceil() as u32).max(5);
        match capture.set_frame_interval(Fract::new(1, want)) {
            Ok(got) => log::debug!("frame interval: asked 1/{want}, got {got:?}"),
            Err(e) => log::debug!("could not set frame interval: {e}"),
        }

        log::info!(
            "camera {} ({}): {}x{} {}",
            path.display(),
            caps.card(),
            width,
            height,
            pf
        );

        Ok(Self {
            stream: capture.into_stream().context("starting capture stream")?,
            encoding,
            width,
            height,
            stride,
        })
    }

    /// Waits up to `timeout` for a captured frame. Returns `Ok(false)` on timeout, and an error
    /// if the device reports a problem (e.g. it was unplugged).
    pub fn wait_frame(&self, timeout: Duration) -> Result<bool> {
        let mut pfd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
        loop {
            // SAFETY: `pfd` is a valid pollfd for the duration of the call, and nfds is 1.
            let n = unsafe { libc::poll(&mut pfd, 1, ms) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err).context("waiting for a camera frame");
            }
            if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                bail!("camera reported an error (poll revents {:#x})", pfd.revents);
            }
            return Ok(n > 0);
        }
    }

    /// Blocks for the next frame. When `want` is true the frame is converted into `out` and
    /// `Ok(true)` is returned; otherwise the frame is just recycled. Dequeuing every frame keeps
    /// the driver's queue fresh, so the frame we do convert is never stale.
    pub fn next_frame(&mut self, want: bool, out: &mut RgbFrame) -> Result<bool> {
        let (enc, w, h, stride) = (self.encoding, self.width, self.height, self.stride);
        self.stream
            .dequeue(|buf| {
                if !want || buf.is_error() {
                    return Ok(false);
                }
                let res = match enc {
                    Encoding::Yuyv => yuyv_to_rgb(&buf, w, h, stride, out),
                    Encoding::Mjpeg => mjpeg_to_rgb(&buf, out),
                };
                res.map(|()| true)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
            })
            .context("capturing frame")
    }
}

fn mjpeg_to_rgb(data: &[u8], out: &mut RgbFrame) -> Result<()> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(data), opts);
    out.data = dec.decode().map_err(|e| anyhow!("MJPEG decode: {e:?}"))?;
    let info = dec
        .info()
        .ok_or_else(|| anyhow!("MJPEG frame without header"))?;
    out.width = u32::from(info.width);
    out.height = u32::from(info.height);
    if out.data.len() != out.width as usize * out.height as usize * 3 {
        bail!("MJPEG frame decoded to an unexpected size");
    }
    Ok(())
}

/// Supported formats and frame sizes of a device, for `bongo-modulator cameras`.
pub fn describe_formats(path: &Path) -> Result<Vec<String>> {
    let device = Device::open(path)?;
    if !device
        .capabilities()?
        .device_capabilities()
        .contains(CapabilityFlags::VIDEO_CAPTURE)
    {
        return Ok(vec!["(not a capture node)".into()]);
    }
    let mut lines = Vec::new();
    for desc in device.formats(BufType::VIDEO_CAPTURE) {
        let desc = desc?;
        let sizes = match device.frame_sizes(desc.pixel_format()) {
            Ok(linuxvideo::format::FrameSizes::Discrete(sizes)) => sizes
                .iter()
                .map(|s| format!("{}x{}", s.width(), s.height()))
                .collect::<Vec<_>>()
                .join(" "),
            Ok(_) => "stepwise".into(),
            Err(e) => format!("? ({e})"),
        };
        lines.push(format!(
            "{} ({}): {}",
            desc.pixel_format(),
            desc.description(),
            sizes
        ));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_sysfs(nodes: &[(&str, &str, u32)]) -> PathBuf {
        // Tests run in parallel: every call needs its own directory.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("bongo-modulator-sysfs-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (kernel, name, index) in nodes {
            let d = root.join(kernel);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("name"), format!("{name}\n")).unwrap();
            fs::write(d.join("index"), format!("{index}\n")).unwrap();
        }
        fs::create_dir_all(root.join("not-video")).unwrap();
        root
    }

    fn sample_nodes() -> Vec<Node> {
        let root = fake_sysfs(&[
            ("video10", "Integrated IR Camera", 0),
            ("video3", "Poly Studio P5 webcam", 1),
            ("video2", "Poly Studio P5 webcam", 0),
            ("video11", "Integrated IR Camera", 1),
        ]);
        let nodes = list_nodes(&root, Path::new("/dev")).unwrap();
        fs::remove_dir_all(root).unwrap();
        nodes
    }

    #[test]
    fn nodes_are_sorted_numerically() {
        let kernels: Vec<_> = sample_nodes().into_iter().map(|n| n.kernel).collect();
        assert_eq!(kernels, ["video2", "video3", "video10", "video11"]);
    }

    #[test]
    fn resolve_by_name_picks_capture_node() {
        let nodes = sample_nodes();
        assert_eq!(
            resolve_device(Some("poly studio"), &nodes).unwrap(),
            PathBuf::from("/dev/video2")
        );
        assert_eq!(
            resolve_device(Some("IR Camera"), &nodes).unwrap(),
            PathBuf::from("/dev/video10")
        );
        let err = resolve_device(Some("Logitech"), &nodes).unwrap_err();
        assert!(err.to_string().contains("Poly Studio P5 webcam"), "{err}");
    }

    #[test]
    fn resolve_default_and_paths() {
        let nodes = sample_nodes();
        assert_eq!(
            resolve_device(None, &nodes).unwrap(),
            PathBuf::from("/dev/video2")
        );
        assert_eq!(
            resolve_device(Some(""), &nodes).unwrap(),
            PathBuf::from("/dev/video2")
        );
        assert_eq!(
            resolve_device(Some("/dev/v4l/by-id/usb-x-video-index0"), &nodes).unwrap(),
            PathBuf::from("/dev/v4l/by-id/usb-x-video-index0")
        );
        assert!(resolve_device(None, &[]).is_err());
    }

    /// One YUYV macropixel (two pixels sharing U and V).
    fn yuyv(y0: u8, u: u8, y1: u8, v: u8) -> [u8; 4] {
        [y0, u, y1, v]
    }

    #[test]
    fn yuyv_converts_bt601_limited_range() {
        let mut out = RgbFrame::default();
        // Black (Y=16) and white (Y=235) with neutral chroma.
        yuyv_to_rgb(&yuyv(16, 128, 235, 128), 2, 1, 4, &mut out).unwrap();
        assert_eq!(out.data, [0, 0, 0, 255, 255, 255]);
        // BT.601 primaries: red (81, 90, 240), green (145, 54, 34), blue (41, 240, 110).
        let close =
            |got: &[u8], want: [u8; 3]| got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= 3);
        for (y, u, v, want) in [
            (81, 90, 240, [255, 0, 0]),
            (145, 54, 34, [0, 255, 0]),
            (41, 240, 110, [0, 0, 255]),
        ] {
            yuyv_to_rgb(&yuyv(y, u, y, v), 2, 1, 4, &mut out).unwrap();
            assert!(close(&out.data[..3], want), "{y},{u},{v} -> {:?}", out.data);
            assert_eq!(out.data[..3], out.data[3..]);
        }
    }

    #[test]
    fn yuyv_honours_stride_and_rejects_bad_buffers() {
        // 2x2 frame with 2 bytes of padding per row.
        let mut src = Vec::new();
        src.extend_from_slice(&yuyv(16, 128, 16, 128));
        src.extend_from_slice(&[9, 9]);
        src.extend_from_slice(&yuyv(235, 128, 235, 128));
        src.extend_from_slice(&[9, 9]);
        let mut out = RgbFrame::default();
        yuyv_to_rgb(&src, 2, 2, 6, &mut out).unwrap();
        assert_eq!((out.width, out.height), (2, 2));
        assert_eq!(out.data, [0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255]);
        assert_eq!(out.mean(), 127);

        assert!(yuyv_to_rgb(&src[..9], 2, 2, 6, &mut out).is_err()); // truncated
        assert!(yuyv_to_rgb(&src, 3, 1, 6, &mut out).is_err()); // odd width
        assert!(yuyv_to_rgb(&src, 2, 2, 3, &mut out).is_err()); // stride too small
    }
}
