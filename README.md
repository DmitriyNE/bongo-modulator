# bongo-modulator

Bongo Cat on the [hyprlock](https://github.com/hyprwm/hyprlock) screen, bongoing faster the
closer a human gets to the webcam.

There are two parts:

- **`hyprlock-bongo`** is hyprlock with a small patch
  ([`nix/hyprlock-animated-image.patch`](nix/hyprlock-animated-image.patch)) that gives the
  `image` widget animated frames.
  - The frames are preloaded once and cycled by hyprlock's own main-thread timer.
  - The frame rate comes from a small file that hyprlock polls every 250 ms.
  - There are no signals, process spawns or image reloads per frame.
  - Without the file, the cat taps at the configured `fps`.
- **`bongo-modulator watch`** is a user service that turns the webcam on whenever hyprlock is
  running, however hyprlock was started (hypridle, a launcher, a keybind).
  - It finds people with YOLOX, a COCO-trained detector (Apache-2.0), which tract runs in pure
    Rust. A bigger person box means a closer human, whether or not they face the camera.
  - It smooths that value and writes the target fps to `$XDG_RUNTIME_DIR/bongo-modulator/fps`.
  - The camera is released within about a second of unlocking.
  - Frames are only processed in memory and never stored.
  - It never starts or wraps the locker, so locking works even if this service is broken or
    stopped. The cat then just taps at the configured `fps`.

Linux only: it needs V4L2 and a Wayland compositor with `ext-session-lock-v1`, such as Hyprland.

## Why not SIGUSR2 + `reload_cmd`?

That was the previous approach, and it crashes hyprlock. hyprlock's SIGUSR2 handler runs timer
callbacks directly inside the signal handler: `spawnSync`, which forks, and `addTimer`, which takes
a mutex. Doing that ten times a second eventually interrupts the main thread while it holds one of
those locks or is in the middle of a fork. Every frame also went through a blocking process spawn
and a full async image reload.

## Setup (NixOS flake)

1. **Add the flake and enable the module** in your system flake:
   ```nix
   inputs.bongo-modulator = {
     url = "github:DmitriyNE/bongo-modulator";
     inputs.nixpkgs.follows = "nixpkgs";
   };

   # in nixosSystem { modules = [ ... ]; }
   inputs.bongo-modulator.nixosModules.default

   # in a module
   programs.bongo-modulator.enable = true;
   ```
   The module does the following:
   - Applies the overlay and sets `programs.hyprlock.package = pkgs.hyprlock-bongo`. The overlay
     patches *your* nixpkgs' hyprlock, and the patch targets hyprlock 0.9.7.
   - Installs `bongo-modulator`.
   - Adds the `bongo-modulator` user service, which is wanted by `graphical-session.target`.

   If you only want the packages, use `overlays.default` instead and wire things up yourself.
2. **Rebuild**, and only then change the hyprlock config. Stock hyprlock rejects the new keys.
   If the service isn't running yet, start it with `systemctl --user start bongo-modulator`.
3. **Set up the hyprlock `image` widget:**
   ```
   image {
       monitor  = DP-2
       frames   = ~/bongo-cat/paws-down.png, ~/bongo-cat/paws-up.png
       fps      = 2                                    # used while bongo-modulator isn't running
       fps_file = /run/user/1000/bongo-modulator/fps   # $XDG_RUNTIME_DIR of your user
       size     = 400
       position = 0, 0
       halign   = center
       valign   = center
   }
   ```
   Start hyprlock however you like. hypridle can keep `on-timeout = pidof hyprlock || hyprlock`.
4. **Optional config:** copy [`config.example.toml`](config.example.toml) to
   `~/.config/bongo-modulator/config.toml` to pick the camera and tune the response.
   - `bongo-modulator cameras` lists the devices and shows which one the config selects.
   - `bongo-modulator sense` prints person size, excitement and fps live, which helps when tuning
     `near` and `far`.
   - The service picks up edits within `watch.poll_s` (1 s by default), with no restart
     needed. If a lock is in progress, the camera restarts with the new settings. Invalid
     edits are logged and ignored, and the settings in effect stay as they are.
   - The service logs to `journalctl --user -u bongo-modulator`.

## hyprlock `image` options added by the patch

| key        | default | meaning                                                              |
|------------|---------|----------------------------------------------------------------------|
| `frames`   | `""`    | Comma-separated image paths. Non-empty turns on animation and `path` is ignored. |
| `fps`      | `4`     | Frame rate when there is no `fps_file` or the file is missing. `0` pauses the animation. |
| `fps_file` | `""`    | File holding a float fps, polled every 250 ms. Clamped to [0, 60]. Unparsable content keeps the last value. |

## Safe testing

Try the patched hyprlock in a nested or headless compositor before relying on it. Also set
`misc:allow_session_lock_restore = true` in Hyprland. If hyprlock ever dies while the screen is
locked, you can then run `hyprctl --instance 0 dispatch exec hyprlock` from a TTY.

## Third-party data

- `assets/yolox_tiny.onnx` and `assets/yolox_nano.onnx` are the YOLOX models from the
  [0.1.1rc0 release](https://github.com/Megvii-BaseDetection/YOLOX/releases/tag/0.1.1rc0). They
  are Apache-2.0, see [`assets/YOLOX-LICENSE`](assets/YOLOX-LICENSE).
- `tests/fixtures/people.pgm` is a crop of the 1927 Solvay conference photograph, which is in the
  public domain.
