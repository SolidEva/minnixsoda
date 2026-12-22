# minnixsoda-owned guest build function (ADR-0012). This defines *how* a guest is
# built; the user supplies only the inputs (a guest dir with `configuration.nix`
# plus a pinned nixpkgs). The Rust CLI invokes this with an impure
# `nix-build`, passing the guest dir.
#
#   nix-build nix/guest/mkGuest.nix --argstr guestDir <dir> -A kernel
#   nix-build nix/guest/mkGuest.nix --argstr guestDir <dir> -A store   # erofs image
#
# `nixpkgs` may be overridden (testing / `--override`); otherwise it comes from
# the guest dir, in this order (ADR-0022: the host definition wins, user files
# fill the gaps):
#
#   1. a `nixpkgs` entry — a symlink to a store path, as the NixOS host module
#      renders for a declared VM (GC-rooted by the host config; no npins, no
#      fetching — the guest build stays unchanged and lazy);
#   2. the guest's npins (a user VM, ADR-0012).
{
  guestDir,
  system ? builtins.currentSystem,
  nixpkgs ? null,
}:
let
  # A declared VM's pin: `<guestDir>/nixpkgs` → the pinned source. Used as-is —
  # path resolution follows the symlink, so `nixpkgsPath + "/nixos/..."` reads
  # through it and nothing is copied or fetched. A dangling symlink simply
  # counts as no pin (pathExists is false), falling through to npins.
  pinPath = guestDir + "/nixpkgs";
  npinsPath = guestDir + "/npins";
  sources = if nixpkgs == null && builtins.pathExists npinsPath then import npinsPath else { };
  nixpkgsPath =
    if nixpkgs != null then
      nixpkgs
    else if builtins.pathExists pinPath then
      pinPath
    else if sources ? nixpkgs then
      sources.nixpkgs
    else
      throw "mkGuest: no nixpkgs — provide the guest's npins, a pinned guest `nixpkgs`, or pass --arg nixpkgs";

  configuration = guestDir + "/configuration.nix";

  # minnixsoda owns the base module (the non-negotiable "how"); the user's
  # configuration.nix is layered on top.
  eval = import (nixpkgsPath + "/nixos/lib/eval-config.nix") {
    inherit system;
    modules = [
      ./base.nix
      configuration
    ];
  };

  cfg = eval.config;
  pkgs = eval.pkgs;

  toplevel = cfg.system.build.toplevel;
  kernel = cfg.system.build.kernel;
  initrd = cfg.system.build.initialRamdisk;

  # Read-only /nix/store image of the guest's closure (spike 0004). Built by a
  # minnixsoda-owned derivation so it is reproducible and cached.
  store = pkgs.callPackage ./erofs-store.nix { inherit toplevel; };
in
{
  inherit
    toplevel
    kernel
    initrd
    store
    ;

  kernelPath =
    if pkgs.stdenv.hostPlatform.isAarch64 then
      "${kernel}/Image"
    else if pkgs.stdenv.hostPlatform.isx86_64 then
      "${kernel}/bzImage"
    else
      throw "Unsupported architecture";
}
