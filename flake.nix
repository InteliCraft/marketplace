{
  description = "The Intelicraft plugin marketplace server";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forEachSystem = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forEachSystem (pkgs: rec {
        intelicraft-marketplace = pkgs.callPackage ./nix/package.nix { };
        default = intelicraft-marketplace;
      });

      nixosModules = rec {
        intelicraft-marketplace = import ./nix/module.nix;
        default = intelicraft-marketplace;
      };

      # `nix flake check`: the package builds, and the module evaluates into
      # a system with the service, its backup timer and the Caddy site.
      checks = forEachSystem (pkgs: {
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        module =
          let
            system = nixpkgs.lib.nixosSystem {
              inherit (pkgs.stdenv.hostPlatform) system;
              modules = [
                self.nixosModules.default
                {
                  services.intelicraft-marketplace.enable = true;
                  boot.loader.grub.device = "nodev";
                  fileSystems."/" = {
                    device = "none";
                    fsType = "tmpfs";
                  };
                  system.stateVersion = "26.05";
                }
              ];
            };
            units = system.config.systemd.units;
          in
          pkgs.runCommand "intelicraft-marketplace-module" { } ''
            test -e ${units."intelicraft-marketplace.service".unit}
            test -e ${units."intelicraft-marketplace-backup.service".unit}
            test -e ${units."intelicraft-marketplace-backup.timer".unit}
            grep -q MemoryDenyWriteExecute=true \
              ${units."intelicraft-marketplace.service".unit}/intelicraft-marketplace.service
            grep -q plugins.intelicraft.dev ${system.config.services.caddy.configFile}
            touch $out
          '';
      });
    };
}
