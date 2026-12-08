{
  description = "bongo-modulator: a hyprlock Bongo Cat that bongos faster as humans approach";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      # Apply this to the system's nixpkgs so hyprlock-bongo patches exactly the hyprlock it ships.
      overlays.default = final: prev: {
        bongo-modulator = final.callPackage ./nix/package.nix { };

        # hyprlock with animated image frames (`frames`, `fps`, `fps_file` in `image { }`).
        # The patch targets hyprlock 0.9.7; a nixpkgs bump may need it refreshed.
        hyprlock-bongo = prev.hyprlock.overrideAttrs (old: {
          patches = (old.patches or [ ]) ++ [ ./nix/hyprlock-animated-image.patch ];
        });
      };

      packages = forAllSystems (
        pkgs:
        let
          p = pkgs.extend self.overlays.default;
        in
        {
          inherit (p) bongo-modulator hyprlock-bongo;
          default = p.bongo-modulator;
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.bongo-modulator ];
          packages = with pkgs; [
            clippy
            rustfmt
            rust-analyzer
          ];
          RUST_BACKTRACE = "1";
        };
      });

      checks = forAllSystems (pkgs: {
        inherit (self.packages.${pkgs.stdenv.hostPlatform.system}) bongo-modulator hyprlock-bongo;
      });
    };
}
