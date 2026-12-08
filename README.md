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
- **`bongo-modulator lock`** starts the locker and watches the webcam while the screen is locked.
  - It finds the largest face (SeetaFace, pure Rust): a bigger face means a closer human.
  - It smooths that value and writes the target fps to `$XDG_RUNTIME_DIR/bongo-modulator/fps`.
  - The camera is released when the locker exits.
  - Frames are only processed in memory and never stored.

Linux only: it needs V4L2 and a Wayland compositor with `ext-session-lock-v1`, such as Hyprland.

## Why not SIGUSR2 + `reload_cmd`?

That was the previous approach, and it crashes hyprlock. hyprlock's SIGUSR2 handler runs timer
callbacks directly inside the signal handler: `spawnSync`, which forks, and `addTimer`, which takes
a mutex. Doing that ten times a second eventually interrupts the main thread while it holds one of
those locks or is in the middle of a fork. Every frame also went through a blocking process spawn
and a full async image reload.

## Setup (NixOS flake)

1. **Add the flake and the overlay** to your system flake:
   ```nix
   inputs.bongo-modulator = {
     url = "github:DmitriyNE/bongo-modulator";
     inputs.nixpkgs.follows = "nixpkgs";
   };

   # in nixosSystem { modules = [ ... ]; }
   { nixpkgs.overlays = [ inputs.bongo-modulator.overlays.default ]; }

   # in a module
   programs.hyprlock.package = pkgs.hyprlock-bongo;
   environment.systemPackages = [ pkgs.bongo-modulator ];
   ```
   The overlay patches *your* nixpkgs' hyprlock. The patch targets hyprlock 0.9.7.
2. **Rebuild**, and only then change the configs below. Stock hyprlock rejects the new keys, and
   hypridle needs `bongo-modulator` on PATH.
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
4. **Set up hypridle:**
   ```
   listener {
       timeout = 600
       on-timeout = pidof hyprlock || bongo-modulator lock
   }
   ```
5. **Optional config:** copy [`config.example.toml`](config.example.toml) to
   `~/.config/bongo-modulator/config.toml` to pick the camera and tune the response.
   - `bongo-modulator cameras` lists the devices and shows which one the config selects.
   - `bongo-modulator sense` prints face size, excitement and fps live, which helps when tuning
     `near` and `far`.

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

- `assets/seeta_fd_frontal_v1.0.bin` is the SeetaFace frontal face detection model. It is
  BSD-2-Clause, see [`assets/SEETAFACE-LICENSE`](assets/SEETAFACE-LICENSE).
- `tests/fixtures/faces.pgm` is a crop of the 1927 Solvay conference photograph, which is in the
  public domain.
