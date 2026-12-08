//! Webcam discovery, selection and grayscale frame capture.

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

/// A downscaled 8-bit grayscale frame.
#[derive(Debug, Clone, Default)]
pub struct GrayFrame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl GrayFrame {
    pub fn mean(&self) -> u8 {
        if self.data.is_empty() {
            return 0;
        }
        let sum: u64 = self.data.iter().map(|&p| u64::from(p)).sum();
        (sum / self.data.len() as u64) as u8
    }
}

/// Extracts luma from packed YUYV (Y0 U Y1 V) and box-downscales it by `factor`.
pub fn yuyv_to_gray(
    src: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    factor: u32,
    out: &mut GrayFrame,
) -> Result<()> {
    let (w, h, stride, f) = (
        width as usize,
        height as usize,
        stride as usize,
        factor.max(1) as usize,
    );
    if stride < w * 2 || src.len() < stride * (h - 1) + w * 2 {
        bail!(
            "YUYV buffer too small: {} bytes for {width}x{height} stride {stride}",
            src.len()
        );
    }
    downscale(w, h, f, out, |x, y| src[y * stride + x * 2])
}

/// Box-downscales a plain 8-bit grayscale buffer by `factor`.
pub fn gray_downscale(
    src: &[u8],
    width: u32,
    height: u32,
    factor: u32,
    out: &mut GrayFrame,
) -> Result<()> {
    let (w, h) = (width as usize, height as usize);
    if src.len() < w * h {
        bail!(
            "gray buffer too small: {} bytes for {width}x{height}",
            src.len()
        );
    }
    downscale(w, h, factor.max(1) as usize, out, |x, y| src[y * w + x])
}

fn downscale(
    w: usize,
    h: usize,
    f: usize,
    out: &mut GrayFrame,
    px: impl Fn(usize, usize) -> u8,
) -> Result<()> {
    let (ow, oh) = (w / f, h / f);
    if ow == 0 || oh == 0 {
        bail!("frame {w}x{h} is too small to downscale by {f}");
    }
    out.width = ow as u32;
    out.height = oh as u32;
    out.data.clear();
    out.data.reserve(ow * oh);
    let area = (f * f) as u32;
    for oy in 0..oh {
        for ox in 0..ow {
            let mut sum = 0u32;
            for dy in 0..f {
                for dx in 0..f {
                    sum += u32::from(px(ox * f + dx, oy * f + dy));
                }
            }
            out.data.push(((sum + area / 2) / area) as u8);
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
    downscale: u32,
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
            downscale: cfg.downscale,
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
    pub fn next_frame(&mut self, want: bool, out: &mut GrayFrame) -> Result<bool> {
        let (enc, w, h, stride, f) = (
            self.encoding,
            self.width,
            self.height,
            self.stride,
            self.downscale,
        );
        self.stream
            .dequeue(|buf| {
                if !want || buf.is_error() {
                    return Ok(false);
                }
                let res = match enc {
                    Encoding::Yuyv => yuyv_to_gray(&buf, w, h, stride, f, out),
                    Encoding::Mjpeg => mjpeg_to_gray(&buf, f, out),
                };
                res.map(|()| true)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
            })
            .context("capturing frame")
    }
}

fn mjpeg_to_gray(data: &[u8], factor: u32, out: &mut GrayFrame) -> Result<()> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::Luma);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(Cursor::new(data), opts);
    let luma = dec.decode().map_err(|e| anyhow!("MJPEG decode: {e:?}"))?;
    let info = dec
        .info()
        .ok_or_else(|| anyhow!("MJPEG frame without header"))?;
    gray_downscale(
        &luma,
        u32::from(info.width),
        u32::from(info.height),
        factor,
        out,
    )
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

    #[test]
    fn yuyv_luma_extraction_and_downscale() {
        // 4x2 frame, stride 10 (2 bytes padding). Y values 10,20,30,40 / 50,60,70,80.
        let mut src = Vec::new();
        for row in [[10u8, 20, 30, 40], [50, 60, 70, 80]] {
            for y in row {
                src.extend_from_slice(&[y, 128]);
            }
            src.extend_from_slice(&[0, 0]);
        }
        let mut out = GrayFrame::default();
        yuyv_to_gray(&src, 4, 2, 10, 1, &mut out).unwrap();
        assert_eq!((out.width, out.height), (4, 2));
        assert_eq!(out.data, [10, 20, 30, 40, 50, 60, 70, 80]);

        yuyv_to_gray(&src, 4, 2, 10, 2, &mut out).unwrap();
        assert_eq!((out.width, out.height), (2, 1));
        assert_eq!(out.data, [35, 55]); // (10+20+50+60)/4, (30+40+70+80)/4

        assert!(yuyv_to_gray(&src[..15], 4, 2, 10, 1, &mut out).is_err());
        assert!(yuyv_to_gray(&src, 4, 2, 10, 4, &mut out).is_err());
    }

    #[test]
    fn gray_downscale_rounds() {
        let mut out = GrayFrame::default();
        gray_downscale(&[0, 1, 1, 1], 2, 2, 2, &mut out).unwrap();
        assert_eq!(out.data, [1]); // 3/4 rounds to 1
    }
}
