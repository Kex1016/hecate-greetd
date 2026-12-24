{
  description = "hecate-greetd: greetd greeter that is hecate's own lock screen";

  # CakeOS's Attic cache, which this repository's CI pushes to (.github/workflows/ci.yml).
  # Only asked for when building this flake directly; cakeos ignores it and brings its own.
  nixConfig = {
    extra-substituters = [ "https://attic.haiiro.moe/cakeos" ];
    extra-trusted-public-keys = [ "cakeos:YT2vPHhA+R6JUREc4X8PYPgkzswRbCra2g/risqzCMI=" ];
  };

  inputs = {
    # The compositor and the native shell whose lock screen this is (`hecate-shell greeter`).
    hecate.url = "github:Kex1016/hecate";
    nixpkgs.follows = "hecate/nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      hecate,
    }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system} system);
    in
    {
      packages = forAllSystems (
        pkgs: system: rec {
          hecate-greetd = pkgs.callPackage ./nix/package.nix {
            hecate = hecate.packages.${system}.hecate;
            # The login screen is the native shell's `greeter`: no QuickShell, no Qt.
            hecate-shell = hecate.packages.${system}.hecate-shell-native;
          };
          default = hecate-greetd;
        }
      );

      nixosModules.default = import ./nix/nixos-module.nix { inherit self hecate; };

      checks = forAllSystems (
        pkgs: system: {
          inherit (self.packages.${system}) hecate-greetd;
          # Logging in through greetd and PAM: wrong, right and expired passwords, typed names.
          vm-login = import ./nix/tests/login.nix { inherit self pkgs; };
          # The module evaluates and its compositor config validates.
          module =
            (lib.nixosSystem {
              inherit system;
              modules = [
                hecate.nixosModules.default
                self.nixosModules.default
                {
                  programs.hecate.enable = true;
                  services.hecate-greetd.enable = true;
                  users.users.alice.isNormalUser = true;
                  fileSystems."/" = {
                    device = "/dev/null";
                    fsType = "ext4";
                  };
                  boot.loader.grub.enable = false;
                  system.stateVersion = "26.05";
                }
              ];
            }).config.system.build.toplevel;
        }
      );

      devShells = forAllSystems (
        pkgs: _: {
          default = pkgs.mkShell {
            packages = with pkgs; [
              cargo
              rustc
              clippy
              rustfmt
              rust-analyzer
            ];
          };
        }
      );

      formatter = forAllSystems (pkgs: _: pkgs.nixfmt);
    };
}
