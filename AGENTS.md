# Contribution guidelines

See `README.md` for what this is and how it is wired into hyprlock and hypridle.

## Conventions

- Run `cargo fmt` before committing.
- Commit messages are in the imperative mood, with a subject under 72 characters.
- Run `cargo clippy --all-targets -- -D warnings` and `cargo test` before committing.
- Prefer property tests with `proptest` where they fit.
- Use the tools from `nix develop`: either enter the dev shell, or prefix commands with
  `nix develop -c`.
- Linux only, because the project relies on V4L2 and hyprlock. Keep the Rust code pure Rust (no
  bindgen, no system libraries) so that the Nix build stays trivial.
- Locking must never depend on bongo-modulator: it observes the locker and never starts or wraps
  it. The camera must be released promptly on unlock, so no blocking without a timeout in the
  sensor path.
- Tunables belong in the XDG config file (`src/config.rs`). Every new key needs a default, an
  entry in `config.example.toml`, and validation. A test checks that the example matches the
  defaults.

## Layout

- `src/`: the Rust binary.
  - `config.rs`: XDG config file. `LiveConfig` reloads it for the service, keeping the last
    good settings when an edit is invalid.
  - `camera.rs`: V4L2 capture via `linuxvideo`, delivering RGB frames.
  - `detect.rs`: YOLOX person detection, run by `tract` (pure-Rust ONNX), on frames letterboxed
    to 416x416. The bundled weights expect raw 0-255 BGR input without mean/std
    normalization, despite what the demo at their release tag does.
  - `modulator.rs`: person size → fps.
  - `output.rs`: atomic fps file writer.
  - `sensor.rs`: the sampling loop.
  - `watch.rs`: finds the locker in `/proc` and runs the sensor while it is up.
  - `main.rs`: CLI with `watch`, `sense` and `cameras`.
- `assets/`: the YOLOX-Tiny and YOLOX-Nano ONNX models (Apache-2.0), embedded with
  `include_bytes!`.
- `tests/fixtures/`: test images.
- `nix/hyprlock-animated-image.patch`: a hyprlock patch that adds `frames`, `fps` and `fps_file` to
  `image`.
- `nix/package.nix`: the Rust package.
- `flake.nix`: provides `nixosModules.default` (`programs.bongo-modulator.enable`: patched
  hyprlock, CLI and user service), `overlays.default` (`bongo-modulator` and `hyprlock-bongo`),
  packages, a dev shell and checks.

## Building and checking

```bash
nix build .#bongo-modulator   # result/bin/bongo-modulator
nix build .#hyprlock-bongo    # patched hyprlock
nix flake check               # builds both and runs the Rust tests
```

A flake only sees git-tracked files, so `git add` new files before running `nix build`.

## Updating

- `cargo update` updates the Cargo dependencies. `nix/package.nix` reads `Cargo.lock` directly,
  so nothing needs regenerating.
- `nix flake update` updates nixpkgs. Consumers apply the overlay to their own nixpkgs, so the
  patch must apply to whatever hyprlock they ship. After a hyprlock release, rebase the patch onto
  the new tag and check that `nix build .#hyprlock-bongo` still works.
