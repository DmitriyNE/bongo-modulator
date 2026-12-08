# Changelog

## [Unreleased]

Rewritten from scratch. The previous design hammered hyprlock with SIGUSR2 so that `reload_cmd`
would swap frames, and that crashes hyprlock.

- Add a hyprlock patch for animated `image` widgets: `frames`, `fps` and `fps_file`.
- Add `bongo-modulator watch`, a user service that turns the camera on whenever hyprlock runs
  (however it was started) and maps the webcam face size to the animation frame rate. It never
  wraps the locker, so locking doesn't depend on it.
- Add `bongo-modulator sense` for live tuning, and `bongo-modulator cameras` to list devices.
- Read the configuration from `$XDG_CONFIG_HOME/bongo-modulator/config.toml`. The camera is
  selectable by path or by name.
- Add a flake with `overlays.default`, which provides `bongo-modulator` and `hyprlock-bongo`.
- Add `nixosModules.default` with `programs.bongo-modulator.enable`.
