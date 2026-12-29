# The NixOS module, at the root so a configuration without flakes can
# write `imports = [ (marketplace + "/module.nix") ];`.
import ./nix/module.nix
