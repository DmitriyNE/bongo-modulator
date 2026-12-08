//! bongo-modulator: makes the hyprlock Bongo Cat tap faster as humans approach the webcam.

mod camera;
mod config;
mod detect;
mod modulator;
mod output;
mod sensor;
mod watch;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::config::{Config, LiveConfig};
use crate::output::FpsWriter;
use crate::sensor::Sample;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Config file [default: $XDG_CONFIG_HOME/bongo-modulator/config.toml]
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Camera to use, overriding camera.device (device path or name substring)
    #[arg(long, global = true, value_name = "DEVICE")]
    device: Option<String>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Watch the camera whenever the locker (hyprlock) runs, however it was started.
    /// Meant to run as a user service.
    Watch,
    /// Watch the camera and print what the modulator sees, without locking
    Sense {
        /// Also write the fps file, e.g. to drive a test hyprlock
        #[arg(long)]
        write: bool,
    },
    /// List video devices and show which one the config selects
    Cameras,
}

fn main() -> ExitCode {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("bongo_modulator=info"),
    )
    .init();

    match run(Cli::parse()) {
        Ok(code) => code,
        Err(e) => {
            log::error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let config_path = match cli.config {
        Some(p) => p,
        None => config::default_config_path(|k| std::env::var_os(k))?,
    };
    // Interactive commands fail on an invalid config, so the mistake is seen right away.
    let load = || -> Result<Config> {
        let mut cfg = Config::load(&config_path)?;
        if let Some(device) = &cli.device {
            cfg.camera.device = Some(device.clone());
        }
        Ok(cfg)
    };

    match cli.cmd {
        // The service follows the file instead: edits apply live, invalid ones are logged and
        // the settings in effect are kept.
        Cmd::Watch => watch::run(LiveConfig::open(config_path.clone(), cli.device.clone()))
            .map(|()| ExitCode::SUCCESS),
        Cmd::Sense { write } => sense(&load()?, write),
        Cmd::Cameras => cameras(&load()?, &config_path),
    }
}

fn sense(cfg: &Config, write: bool) -> Result<ExitCode> {
    let mut writer = if write {
        let path = cfg.fps_file()?;
        println!("writing fps to {}", path.display());
        Some(FpsWriter::new(path, cfg.output.min_change))
    } else {
        None
    };
    let stop = AtomicBool::new(false);
    let mut idle_ticks = 0u32;
    sensor::run(cfg, &stop, |s: &Sample| {
        if let Some(w) = writer.as_mut() {
            if let Err(e) = w.update(s.state.fps) {
                log::warn!("cannot write {}: {e}", w.path().display());
            }
        }
        match (s.detection, s.detect_time) {
            (Some(d), Some(t)) => println!(
                "people={} size={} target={:.2} excite={:.2} fps={:5.2} detect={}ms lum={}",
                d.people,
                d.largest
                    .map_or_else(|| "  -  ".into(), |w| format!("{w:.3}")),
                s.state.target,
                s.state.excitement,
                s.state.fps,
                t.as_millis(),
                s.brightness.unwrap_or(0)
            ),
            _ => {
                // Idle ticks come every 250 ms; print about once a second.
                if idle_ticks.is_multiple_of(4) {
                    println!("camera unavailable  fps={:5.2}", s.state.fps);
                }
                idle_ticks += 1;
                return;
            }
        }
        idle_ticks = 0;
    });
    Ok(ExitCode::SUCCESS)
}

fn cameras(cfg: &Config, config_path: &Path) -> Result<ExitCode> {
    println!("config: {}", config_path.display());
    let nodes = camera::list_nodes(Path::new(camera::SYSFS_V4L), Path::new("/dev"))
        .context("listing video devices")?;
    let selected = camera::resolve_device(cfg.camera.device.as_deref(), &nodes);
    let selected_canon = selected
        .as_ref()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok());
    let links = camera::by_id_links(Path::new(camera::DEV_BY_ID));

    for node in &nodes {
        let canon = std::fs::canonicalize(&node.dev_path).unwrap_or(node.dev_path.clone());
        let mark = if selected_canon.as_ref() == Some(&canon) {
            "  <- selected"
        } else {
            ""
        };
        println!(
            "{}  {:?}  index {}{}",
            node.dev_path.display(),
            node.name,
            node.index,
            mark
        );
        for link in links.get(&canon).into_iter().flatten() {
            println!("    by-id: {}", link.display());
        }
        match camera::describe_formats(&node.dev_path) {
            Ok(lines) => lines.iter().for_each(|l| println!("    {l}")),
            Err(e) => println!("    (cannot query: {e})"),
        }
    }
    match selected {
        Ok(p) => println!("camera.device = {:?} -> {}", cfg.camera.device, p.display()),
        Err(e) => println!("camera.device = {:?} -> error: {e:#}", cfg.camera.device),
    }
    println!("fps file: {}", cfg.fps_file()?.display());
    Ok(ExitCode::SUCCESS)
}
