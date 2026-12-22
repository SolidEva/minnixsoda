# Adds `minnixsoda` to a nixpkgs package set, built against that set.
# Usable without flakes, e.g.:
#   nixpkgs.overlays = [ (import /path/to/minnixsoda/nix/overlay.nix) ];
final: _prev: {
  minnixsoda = final.callPackage ./package.nix { };
}
