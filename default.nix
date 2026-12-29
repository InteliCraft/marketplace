# For a NixOS configuration without flakes:
#
#   let marketplace = builtins.fetchTarball { url = "…"; sha256 = "…"; };
#   in (import marketplace { inherit pkgs; }).package
#
# See docs/deployment.md.
{
  pkgs ? import <nixpkgs> { },
}:

rec {
  package = pkgs.callPackage ./nix/package.nix { };
  default = package;
  module = import ./nix/module.nix;
}
