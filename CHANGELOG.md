# Changelog

## [Unreleased]

Rewritten from scratch. The previous design hammered hyprlock with SIGUSR2 so that `reload_cmd`
would swap frames, and that crashes hyprlock.

- Add a hyprlock patch for animated `image` widgets: `frames`, `fps` and `fps_file`.
- Add `bongo-modulator lock`. It wraps the locker and turns the webcam face size into the
  animation frame rate.
- Add `bongo-modulator sense` for live tuning, and `bongo-modulator cameras` to list devices.
- Read the configuration from `$XDG_CONFIG_HOME/bongo-modulator/config.toml`. The camera is
  selectable by path or by name.
- Add a flake with `overlays.default`, which provides `bongo-modulator` and `hyprlock-bongo`.
