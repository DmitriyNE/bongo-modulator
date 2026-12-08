//! `bongo-modulator watch`: watch the camera only while the locker is running.
//!
//! The locker is never started by us, so it doesn't matter how it was launched (hypridle,
//! a launcher, a keybind), and locking never depends on this process being healthy.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::config::{self, Config, LiveConfig};
use crate::output::FpsWriter;
use crate::sensor;

/// The kernel truncates process names in `/proc/<pid>/comm` to 15 bytes.
const COMM_LEN: usize = 15;
/// How long the sensor thread gets to let go of the camera after the locker exits.
const SENSOR_SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// Whether a live (non-zombie) process named `name` and owned by `uid` exists in the procfs
/// mounted at `proc_root`.
pub fn process_running(proc_root: &Path, name: &str, uid: u32) -> io::Result<bool> {
    let want = &name.as_bytes()[..name.len().min(COMM_LEN)];
    for entry in fs::read_dir(proc_root)? {
        let Ok(entry) = entry else { continue };
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        // Processes come and go while we scan; skip anything that can't be read.
        let Ok(meta) = entry.metadata() else { continue };
        if meta.uid() != uid {
            continue;
        }
        let Ok(comm) = fs::read(entry.path().join("comm")) else {
            continue;
        };
        if comm.strip_suffix(b"\n").unwrap_or(&comm) != want {
            continue;
        }
        if !is_zombie(&entry.path()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Reads the state field of `/proc/<pid>/stat`; the name before it may contain spaces and
/// parentheses, so parse from the last `)`.
fn is_zombie(pid_dir: &Path) -> bool {
    fs::read_to_string(pid_dir.join("stat"))
        .ok()
        .and_then(|stat| {
            let rest = &stat[stat.rfind(')')? + 1..];
            rest.split_whitespace().next().map(|state| state == "Z")
        })
        .unwrap_or(false)
}

/// Runs forever. Every `watch.poll_s` it picks up config edits (invalid ones are logged and
/// ignored) and checks whether the locker is running, starting or stopping the camera.
pub fn run(mut live: LiveConfig) -> Result<()> {
    let uid = config::current_uid().context("finding our uid")?;
    let mut cfg = Arc::new(live.current().clone());
    let mut fps_path = cfg.fps_file()?;

    // A crash may have left a stale value behind. Without the file, hyprlock uses its own fps.
    remove_fps_file(&fps_path);
    log::info!(
        "waiting for {:?}; fps file {}; config {}",
        cfg.watch.process,
        fps_path.display(),
        live.path().display()
    );

    let mut session: Option<Session> = None;
    let mut was_locked = false;
    loop {
        if live.refresh() {
            let new = Arc::new(live.current().clone());
            let new_fps_path = new.fps_file()?;
            if let Some(s) = session.take() {
                log::info!("restarting the camera with the new settings");
                s.stop();
            }
            if new_fps_path != fps_path {
                remove_fps_file(&fps_path);
                fps_path = new_fps_path;
            }
            cfg = new;
        }

        let name = &cfg.watch.process;
        let locked = process_running(Path::new("/proc"), name, uid).context("scanning /proc")?;
        if locked && session.is_none() {
            if !was_locked {
                log::info!("{name} is running: watching the camera");
            }
            session = Some(Session::start(Arc::clone(&cfg), fps_path.clone())?);
        } else if !locked {
            if let Some(s) = session.take() {
                log::info!("{name} exited: releasing the camera");
                s.stop();
                remove_fps_file(&fps_path);
            }
        }
        was_locked = locked;
        thread::sleep(Duration::from_secs_f32(cfg.watch.poll_s));
    }
}

fn remove_fps_file(path: &Path) {
    if let Err(e) = FpsWriter::new(path.to_owned(), 0.0).remove() {
        log::warn!("cannot remove {}: {e}", path.display());
    }
}

/// The sensor thread for one lock.
struct Session {
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<()>,
}

impl Session {
    fn start(cfg: Arc<Config>, fps_path: PathBuf) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (done_tx, done) = mpsc::channel();
        let thread_stop = Arc::clone(&stop);
        thread::Builder::new()
            .name("sensor".into())
            .spawn(move || {
                let res = panic::catch_unwind(AssertUnwindSafe(|| {
                    sense_until_stopped(&cfg, fps_path, &thread_stop)
                }));
                if res.is_err() {
                    // Exiting releases the camera; the service manager restarts us, and the next
                    // scan picks the still-running locker up again.
                    log::error!("sensor thread panicked; exiting");
                    std::process::exit(1);
                }
                let _ = done_tx.send(());
            })
            .context("spawning sensor thread")?;
        Ok(Self { stop, done })
    }

    fn stop(self) {
        self.stop.store(true, Ordering::Relaxed);
        match self.done.recv_timeout(SENSOR_SHUTDOWN_GRACE) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
            Err(RecvTimeoutError::Timeout) => {
                // Never keep the camera after unlock: exiting releases it.
                log::error!(
                    "sensor did not stop within {SENSOR_SHUTDOWN_GRACE:?}; exiting to free the camera"
                );
                std::process::exit(1);
            }
        }
    }
}

fn sense_until_stopped(cfg: &Config, fps_path: PathBuf, stop: &AtomicBool) {
    let mut writer = FpsWriter::new(fps_path, cfg.output.min_change);
    let mut write_failed = false;
    let mut write = |fps: f32, force: bool| {
        let res = if force {
            writer.force(fps)
        } else {
            writer.update(fps).map(drop)
        };
        if let Err(e) = res {
            if !write_failed {
                log::warn!("cannot write {}: {e}", writer.path().display());
            }
            write_failed = true;
        }
    };
    write(cfg.output.idle_fps, true);
    sensor::run(cfg, stop, |s| write(s.state.fps, false));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// Builds a fake procfs with `(pid, comm, state)` entries owned by the current user.
    fn fake_proc(procs: &[(&str, &str, char)]) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "bongo-modulator-proc-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("self")).unwrap();
        fs::write(root.join("self/comm"), "hyprlock\n").unwrap(); // not a pid: ignored
        for (pid, comm, state) in procs {
            let d = root.join(pid);
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join("comm"), format!("{comm}\n")).unwrap();
            fs::write(d.join("stat"), format!("{pid} ({comm}) {state} 1 2 3 4 5")).unwrap();
        }
        root
    }

    fn check(procs: &[(&str, &str, char)], name: &str) -> bool {
        let root = fake_proc(procs);
        let uid = config::current_uid().unwrap();
        let res = process_running(&root, name, uid).unwrap();
        fs::remove_dir_all(root).unwrap();
        res
    }

    #[test]
    fn finds_running_locker() {
        let procs = [("12", "fish", 'S'), ("345", "hyprlock", 'S')];
        assert!(check(&procs, "hyprlock"));
        assert!(!check(&procs, "swaylock"));
        assert!(!check(&[("12", "fish", 'S')], "hyprlock"));
    }

    #[test]
    fn ignores_non_pid_entries_and_zombies() {
        assert!(!check(&[], "hyprlock")); // only /proc/self says hyprlock
        assert!(!check(&[("345", "hyprlock", 'Z')], "hyprlock"));
        assert!(check(
            &[("345", "hyprlock", 'Z'), ("346", "hyprlock", 'R')],
            "hyprlock"
        ));
    }

    #[test]
    fn matches_truncated_names_and_tricky_comms() {
        // The kernel keeps only 15 bytes of the name.
        assert!(check(
            &[("7", "a-very-long-loc", 'S')],
            "a-very-long-locker-name"
        ));
        // Names with spaces and parentheses don't confuse the stat parser.
        assert!(check(&[("8", "x) Z (y", 'S')], "x) Z (y"));
        assert!(!check(&[("8", "x) S (y", 'Z')], "x) S (y"));
    }

    #[test]
    fn other_users_processes_are_ignored() {
        let root = fake_proc(&[("345", "hyprlock", 'S')]);
        let uid = config::current_uid().unwrap();
        assert!(!process_running(&root, "hyprlock", uid + 1).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn real_proc_has_no_unexpected_match() {
        // Sanity check against the real procfs: our own name is found, nonsense is not.
        let uid = config::current_uid().unwrap();
        let me = fs::read_to_string("/proc/self/comm").unwrap();
        assert!(process_running(Path::new("/proc"), me.trim(), uid).unwrap());
        assert!(!process_running(Path::new("/proc"), "no-such-proc-xyz", uid).unwrap());
    }
}
