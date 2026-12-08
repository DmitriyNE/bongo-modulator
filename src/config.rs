//! Configuration file handling.
//!
//! The config lives at `$XDG_CONFIG_HOME/bongo-modulator/config.toml` (falling back to
//! `~/.config/bongo-modulator/config.toml`). Every key is optional; a missing file means defaults.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

const APP: &str = "bongo-modulator";

#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub camera: CameraConfig,
    pub detector: DetectorConfig,
    pub proximity: ProximityConfig,
    pub output: OutputConfig,
    pub watch: WatchConfig,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct CameraConfig {
    /// Absolute device path (`/dev/video0`, `/dev/v4l/by-id/...`, `~/...`), or a substring of the
    /// camera name as reported by `/sys/class/video4linux/*/name`. `None` picks the first camera.
    pub device: Option<String>,
    pub width: u32,
    pub height: u32,
    /// How many frames per second are run through person detection.
    pub sample_hz: f32,
    /// Seconds to wait before retrying when the camera can't be opened or fails mid-stream.
    pub retry_s: f32,
}

impl Default for CameraConfig {
    fn default() -> Self {
        Self {
            device: None,
            width: 640,
            height: 480,
            sample_hz: 4.0,
            retry_s: 5.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DetectorModel {
    /// YOLOX-Tiny: more robust, about 85 ms per frame on a desktop CPU.
    #[default]
    Tiny,
    /// YOLOX-Nano: about a third of the cost, less confident on hard cases.
    Nano,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DetectorConfig {
    /// Which bundled YOLOX model to run.
    pub model: DetectorModel,
    /// Minimum person confidence (objectness x class score, 0-1). Lower finds more people but
    /// also more false positives.
    pub score_threshold: f32,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        Self {
            model: DetectorModel::default(),
            score_threshold: 0.35,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ProximityConfig {
    /// Person size, sqrt(box area / frame area), at which someone counts as "far away"
    /// (excitement 0).
    pub far: f32,
    /// Person size at which someone counts as "right in front" (excitement 1).
    pub near: f32,
    /// Keep the last value this long after a person disappears, to ride over missed detections.
    pub hold_s: f32,
    /// Time constant for ramping excitement up.
    pub attack_s: f32,
    /// Time constant for calming down.
    pub release_s: f32,
}

impl Default for ProximityConfig {
    fn default() -> Self {
        Self {
            far: 0.15,
            near: 0.6,
            hold_s: 1.0,
            attack_s: 0.3,
            release_s: 2.5,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// Animation frame rate when nobody is around.
    pub idle_fps: f32,
    /// Animation frame rate when someone is right in front of the camera.
    pub max_fps: f32,
    /// Only rewrite the fps file when the value moves by more than this.
    pub min_change: f32,
    /// Where to write the fps value. Defaults to `$XDG_RUNTIME_DIR/bongo-modulator/fps`.
    pub fps_file: Option<String>,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            idle_fps: 2.0,
            max_fps: 20.0,
            min_change: 0.2,
            fps_file: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct WatchConfig {
    /// Name of the locker process (as in `/proc/<pid>/comm`). While one runs as our user, the
    /// screen counts as locked and the camera is watched.
    pub process: String,
    /// How often to check whether the locker is running, in seconds.
    pub poll_s: f32,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            process: "hyprlock".into(),
            poll_s: 1.0,
        }
    }
}

impl Config {
    /// Loads the config from `path`. A missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                log::debug!("no config at {}, using defaults", path.display());
                return Ok(Self::default());
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        Self::parse(&text).with_context(|| format!("in config file {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let cfg: Self = toml::from_str(text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        let c = &self.camera;
        if c.width == 0 || c.height == 0 {
            bail!("camera.width and camera.height must be > 0");
        }
        if !(c.sample_hz > 0.0 && c.sample_hz <= 60.0) {
            bail!("camera.sample_hz must be in (0, 60], got {}", c.sample_hz);
        }
        if !positive(c.retry_s.into()) {
            bail!("camera.retry_s must be > 0");
        }
        let t = self.detector.score_threshold;
        if !(t > 0.0 && t <= 1.0) {
            bail!("detector.score_threshold must be in (0, 1], got {t}");
        }
        let p = &self.proximity;
        if !(p.far >= 0.0 && p.near > p.far && p.near <= 1.0) {
            bail!(
                "proximity needs 0 <= far < near <= 1, got far={} near={}",
                p.far,
                p.near
            );
        }
        if p.hold_s < 0.0 || !positive(p.attack_s.into()) || !positive(p.release_s.into()) {
            bail!("proximity.hold_s must be >= 0, attack_s and release_s must be > 0");
        }
        let o = &self.output;
        if !(o.idle_fps >= 0.0 && o.max_fps >= o.idle_fps && o.max_fps <= 60.0) {
            bail!(
                "output needs 0 <= idle_fps <= max_fps <= 60, got idle_fps={} max_fps={}",
                o.idle_fps,
                o.max_fps
            );
        }
        if o.min_change < 0.0 {
            bail!("output.min_change must be >= 0");
        }
        let w = &self.watch;
        if w.process.is_empty() || w.process.contains('/') {
            bail!("watch.process must be a process name, got {:?}", w.process);
        }
        if !(w.poll_s > 0.0 && w.poll_s <= 60.0) {
            bail!("watch.poll_s must be in (0, 60], got {}", w.poll_s);
        }
        Ok(())
    }

    /// Resolved path of the fps file shared with hyprlock.
    pub fn fps_file(&self) -> Result<PathBuf> {
        match &self.output.fps_file {
            Some(p) => Ok(expand_tilde(p, std::env::var_os("HOME"))),
            None => Ok(runtime_dir(|k| std::env::var_os(k))?.join(APP).join("fps")),
        }
    }
}

/// `x > 0`, and false for NaN (which TOML can express).
fn positive(x: f64) -> bool {
    x > 0.0
}

/// Identifies one version of a file on disk. Editors either rewrite in place (size and mtime
/// change) or save by renaming a new file over the old one (the inode changes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileStamp {
    fn of(path: &Path) -> Option<Self> {
        let m = fs::metadata(path).ok()?;
        Some(Self {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            mtime: m.mtime(),
            mtime_nsec: m.mtime_nsec(),
        })
    }
}

/// A config that follows its file, for long-running use: [`LiveConfig::refresh`] picks up
/// edits, while an invalid or vanished file keeps the settings already in effect.
pub struct LiveConfig {
    path: PathBuf,
    device_override: Option<String>,
    stamp: Option<FileStamp>,
    current: Config,
}

impl LiveConfig {
    /// Loads `path`. Unlike [`Config::load`], an invalid file is not fatal: it is logged and the
    /// defaults are used until the file is fixed. `device_override` replaces `camera.device` in
    /// every version of the file.
    pub fn open(path: PathBuf, device_override: Option<String>) -> Self {
        let mut live = Self {
            path,
            device_override,
            stamp: None,
            current: Config::default(),
        };
        live.current = live.with_override(Config::default());
        match live.read() {
            Ok(Some(cfg)) => live.current = cfg,
            Ok(None) => log::info!("no config at {}; using the defaults", live.path.display()),
            Err(e) => log::error!("invalid config, using the defaults until it is fixed: {e:#}"),
        }
        live
    }

    pub fn current(&self) -> &Config {
        &self.current
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Re-reads the file if it changed on disk since the last look. Returns whether the
    /// settings in effect changed.
    pub fn refresh(&mut self) -> bool {
        if FileStamp::of(&self.path) == self.stamp {
            return false;
        }
        let path = self.path.display().to_string();
        match self.read() {
            Ok(Some(cfg)) if cfg != self.current => {
                log::info!("reloaded {path}");
                self.current = cfg;
                true
            }
            Ok(Some(_)) => {
                log::debug!("{path} changed on disk, but not the settings");
                false
            }
            // Often just an editor between deleting and rewriting the file.
            Ok(None) => {
                log::warn!("{path} disappeared; keeping the current settings");
                false
            }
            Err(e) => {
                log::error!("invalid config, keeping the current settings: {e:#}");
                false
            }
        }
    }

    /// Reads and validates the file; `Ok(None)` if it doesn't exist.
    fn read(&mut self) -> Result<Option<Config>> {
        // Stamp first: if the file changes while we read it, the next refresh reads it again.
        self.stamp = FileStamp::of(&self.path);
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let cfg = Config::parse(&text)
            .with_context(|| format!("in config file {}", self.path.display()))?;
        let cfg = self.with_override(cfg);
        cfg.fps_file()?;
        Ok(Some(cfg))
    }

    fn with_override(&self, mut cfg: Config) -> Config {
        if let Some(device) = &self.device_override {
            cfg.camera.device = Some(device.clone());
        }
        cfg
    }
}

/// `$XDG_CONFIG_HOME/bongo-modulator/config.toml`, else `$HOME/.config/bongo-modulator/config.toml`.
///
/// Per the XDG spec, a relative `XDG_CONFIG_HOME` is invalid and ignored.
pub fn default_config_path(env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    let base = match env("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => match env("HOME").map(PathBuf::from) {
            Some(home) if home.is_absolute() => home.join(".config"),
            _ => bail!("neither XDG_CONFIG_HOME nor HOME is set to an absolute path"),
        },
    };
    Ok(base.join(APP).join("config.toml"))
}

/// `$XDG_RUNTIME_DIR`, falling back to a per-user directory in the system temp dir.
pub fn runtime_dir(env: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    match env("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(p) if p.is_absolute() => Ok(p),
        _ => {
            let uid = current_uid().context("XDG_RUNTIME_DIR is unset")?;
            log::warn!("XDG_RUNTIME_DIR is not set; falling back to the temp dir");
            Ok(std::env::temp_dir().join(format!("{APP}-{uid}")))
        }
    }
}

/// The real uid of this process (owner of `/proc/self`), without needing libc.
pub fn current_uid() -> io::Result<u32> {
    Ok(fs::metadata("/proc/self")?.uid())
}

/// Expands a leading `~` or `~/` to `home`.
pub fn expand_tilde(path: &str, home: Option<OsString>) -> PathBuf {
    match (path.strip_prefix('~'), home) {
        (Some(""), Some(home)) => PathBuf::from(home),
        (Some(rest), Some(home)) if rest.starts_with('/') => {
            PathBuf::from(home).join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn empty_file_gives_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn example_config_is_valid_and_matches_defaults() {
        let cfg = Config::parse(include_str!("../config.example.toml")).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn partial_file_keeps_other_defaults() {
        let cfg = Config::parse(
            r#"
            [camera]
            device = "Poly Studio P5"
            [detector]
            model = "nano"
            [output]
            max_fps = 24.0
            "#,
        )
        .unwrap();
        assert_eq!(cfg.camera.device.as_deref(), Some("Poly Studio P5"));
        assert_eq!(cfg.camera.width, 640);
        assert_eq!(cfg.output.max_fps, 24.0);
        assert_eq!(cfg.output.idle_fps, 2.0);
        assert_eq!(cfg.detector.model, DetectorModel::Nano);
        assert_eq!(cfg.detector.score_threshold, 0.35);
        assert_eq!(cfg.proximity, ProximityConfig::default());
    }

    #[test]
    fn unknown_keys_are_rejected_with_their_name() {
        let err = Config::parse("[camera]\ndevcie = \"x\"\n").unwrap_err();
        assert!(format!("{err:#}").contains("devcie"), "{err:#}");
        let err = Config::parse("[cmaera]\n").unwrap_err();
        assert!(format!("{err:#}").contains("cmaera"), "{err:#}");
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(Config::parse("[proximity]\nfar = 0.5\nnear = 0.4\n").is_err());
        assert!(Config::parse("[output]\nidle_fps = 30.0\nmax_fps = 10.0\n").is_err());
        assert!(Config::parse("[camera]\nsample_hz = 0.0\n").is_err());
        assert!(Config::parse("[detector]\nmodel = \"huge\"\n").is_err());
        assert!(Config::parse("[detector]\nscore_threshold = 1.5\n").is_err());
        assert!(Config::parse("[watch]\nprocess = \"\"\n").is_err());
        assert!(Config::parse("[watch]\nprocess = \"/bin/hyprlock\"\n").is_err());
        assert!(Config::parse("[watch]\npoll_s = 0.0\n").is_err());
        assert!(Config::parse("[camera]\nwidth = \"wide\"\n").is_err());
    }

    #[test]
    fn missing_file_gives_defaults() {
        let cfg = Config::load(Path::new("/nonexistent/bongo/config.toml")).unwrap();
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn config_path_prefers_xdg_config_home() {
        let p = default_config_path(env_of(&[
            ("XDG_CONFIG_HOME", "/x/cfg"),
            ("HOME", "/home/u"),
        ]));
        assert_eq!(
            p.unwrap(),
            PathBuf::from("/x/cfg/bongo-modulator/config.toml")
        );
    }

    #[test]
    fn config_path_falls_back_to_home() {
        let want = PathBuf::from("/home/u/.config/bongo-modulator/config.toml");
        let p = default_config_path(env_of(&[("HOME", "/home/u")]));
        assert_eq!(p.unwrap(), want);
        // Relative XDG_CONFIG_HOME is invalid per spec and must be ignored.
        let p = default_config_path(env_of(&[("XDG_CONFIG_HOME", "rel"), ("HOME", "/home/u")]));
        assert_eq!(p.unwrap(), want);
        assert!(default_config_path(env_of(&[])).is_err());
    }

    #[test]
    fn runtime_dir_uses_xdg_runtime_dir() {
        let p = runtime_dir(env_of(&[("XDG_RUNTIME_DIR", "/run/user/1000")])).unwrap();
        assert_eq!(p, PathBuf::from("/run/user/1000"));
        let p = runtime_dir(env_of(&[])).unwrap();
        assert!(p.starts_with(std::env::temp_dir()));
    }

    #[test]
    fn tilde_expansion() {
        let home = || Some(OsString::from("/home/u"));
        assert_eq!(expand_tilde("~/a/b", home()), PathBuf::from("/home/u/a/b"));
        assert_eq!(expand_tilde("~", home()), PathBuf::from("/home/u"));
        assert_eq!(expand_tilde("/abs", home()), PathBuf::from("/abs"));
        assert_eq!(expand_tilde("~other/x", home()), PathBuf::from("~other/x"));
        assert_eq!(expand_tilde("~/a", None), PathBuf::from("~/a"));
    }

    /// A fresh directory per test; tests run in parallel.
    fn live_dir() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d =
            std::env::temp_dir().join(format!("bongo-modulator-live-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Writes `text` with modification time `t` seconds after the epoch, so every write is
    /// detectable regardless of timestamp granularity.
    fn write_at(path: &Path, text: &str, t: u64) {
        fs::write(path, text).unwrap();
        let f = fs::File::options().write(true).open(path).unwrap();
        f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(t))
            .unwrap();
    }

    fn far(f: f32) -> String {
        format!("[proximity]\nfar = {f}\n")
    }

    #[test]
    fn live_config_follows_valid_edits() {
        let dir = live_dir();
        let path = dir.join("config.toml");
        write_at(&path, &far(0.1), 1);
        let mut live = LiveConfig::open(path.clone(), None);
        assert_eq!(live.current().proximity.far, 0.1);
        assert!(!live.refresh(), "nothing changed yet");

        write_at(&path, &far(0.2), 2);
        assert!(live.refresh());
        assert_eq!(live.current().proximity.far, 0.2);
        assert!(!live.refresh());

        // Rewritten, but with the same settings: not a change.
        write_at(&path, &format!("# comment\n{}", far(0.2)), 3);
        assert!(!live.refresh());

        // Saved by renaming a new file over the old one (new inode), as many editors do.
        let tmp = dir.join("config.toml.new");
        write_at(&tmp, &far(0.3), 3);
        fs::rename(&tmp, &path).unwrap();
        assert!(live.refresh());
        assert_eq!(live.current().proximity.far, 0.3);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_config_keeps_settings_on_bad_or_missing_file() {
        let dir = live_dir();
        let path = dir.join("config.toml");
        write_at(&path, &far(0.1), 1);
        let mut live = LiveConfig::open(path.clone(), None);

        for (t, bad) in [
            (2, "[proximity]\nfar = 0.9\nnear = 0.5\n"),
            (3, "[proximty]\n"),
            (4, "far = "),
        ] {
            write_at(&path, bad, t);
            assert!(!live.refresh(), "{bad:?}");
            assert_eq!(live.current().proximity.far, 0.1, "{bad:?}");
        }
        fs::remove_file(&path).unwrap();
        assert!(!live.refresh());
        assert_eq!(live.current().proximity.far, 0.1);

        write_at(&path, &far(0.25), 5);
        assert!(live.refresh());
        assert_eq!(live.current().proximity.far, 0.25);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_config_starts_with_defaults_and_keeps_device_override() {
        let dir = live_dir();
        let path = dir.join("config.toml");
        write_at(&path, "[camera]\ndevice = \"from-file\"\nbogus = 1\n", 1);
        let mut live = LiveConfig::open(path.clone(), Some("from-cli".into()));
        // Invalid at startup: defaults, but the override still applies.
        assert_eq!(live.current().proximity, ProximityConfig::default());
        assert_eq!(live.current().camera.device.as_deref(), Some("from-cli"));

        write_at(
            &path,
            "[camera]\ndevice = \"from-file\"\n[proximity]\nfar = 0.2\n",
            2,
        );
        assert!(live.refresh());
        assert_eq!(live.current().proximity.far, 0.2);
        assert_eq!(live.current().camera.device.as_deref(), Some("from-cli"));

        // No file at all is fine too: defaults.
        let live = LiveConfig::open(dir.join("absent.toml"), None);
        assert_eq!(live.current(), &Config::default());
        fs::remove_dir_all(dir).unwrap();
    }
}
