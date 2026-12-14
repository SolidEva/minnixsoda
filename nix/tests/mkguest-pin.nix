# Eval-only check for the guest nixpkgs pin (ADR-0022, chunk 4): mkGuest.nix
# must build a declared VM's guest from `<guestDir>/nixpkgs` — a symlink to a
# store path, as the NixOS host module renders it — with no npins and no
# fetching. Not a NixOS test: no KVM, no guest closure build, no VM — the
# guest is only evaluated, far enough to force the NixOS eval (the
# toplevel/kernel/initrd/store `.drvPath`s). Three things are proven, each by
# an eval that would throw otherwise:
#
#   1. the pin alone resolves — the fixture has no npins, so a guest dir
#      without a working pin cannot evaluate at all ("no nixpkgs");
#   2. the pinned eval is identical to one handed the same nixpkgs explicitly
#      (`--arg nixpkgs`), i.e. the symlink is the nixpkgs actually used;
#   3. the pin wins over npins (the ADR's "host definition wins" rule) — a
#      fixture with a bogus npins dir still evaluates from the pin, identically.
#
# `nix eval` runs inside the check's sandbox; the expression reads store
# paths only, so it needs no network — but it must run with `--impure`,
# because pure eval forbids access to absolute paths (the script below
# explains the store setup that goes with it).
#
# Run: nix build .#checks.x86_64-linux.mkguest-pin
{ nixpkgs, pkgs }:
let
  # The guest input of a declared VM, as the module renders it (ADR-0022):
  # generated configuration.nix plus the pinned source; no npins. The symlink
  # target is in the closure through the string context of the builder text.
  pinFixture = pkgs.runCommand "sodabox-mkguest-pin-fixture" { } ''
    mkdir -p $out
    cp ${./guest/configuration.nix} $out/configuration.nix
    ln -s ${nixpkgs.outPath} $out/nixpkgs
  '';

  # Same, plus an npins dir that would break the eval if it were preferred
  # over the pin (its nixpkgs does not exist): proves precedence, not just
  # presence.
  pinOverNpinsFixture = pkgs.runCommand "sodabox-mkguest-pin-over-npins-fixture" { } ''
    mkdir -p $out/npins
    cp ${./guest/configuration.nix} $out/configuration.nix
    ln -s ${nixpkgs.outPath} $out/nixpkgs
    echo '{ nixpkgs = "/nonexistent-nixpkgs"; }' > $out/npins/default.nix
  '';

  # The whole check as one expression, evaluated pure by `nix eval` below.
  # Store paths only: the fixtures, the pinned source and mkGuest itself.
  expr = pkgs.writeText "sodabox-mkguest-pin-expr.nix" ''
    let
      system = "${pkgs.stdenv.hostPlatform.system}";
      mkGuest = import ${../guest}/mkGuest.nix;
      pinOnly = mkGuest {
        guestDir = "${pinFixture}";
        inherit system;
      };
      pinOverNpins = mkGuest {
        guestDir = "${pinOverNpinsFixture}";
        inherit system;
      };
      explicit = mkGuest {
        guestDir = "${pinFixture}";
        inherit system;
        nixpkgs = "${nixpkgs.outPath}";
      };
      # Force the whole mkGuest surface, not just toplevel: kernel, initrd
      # and the erofs store image are what a boot consumes.
      force = g:
        builtins.seq g.toplevel.drvPath (
          builtins.seq g.kernel.drvPath (
            builtins.seq g.initrd.drvPath (
              builtins.seq g.store.drvPath g.kernelPath
            )
          )
        );
      dsc = builtins.unsafeDiscardStringContext;
    in
    # 2: the pin is the nixpkgs actually used…
    if dsc pinOnly.toplevel.drvPath != dsc explicit.toplevel.drvPath then
      throw "mkguest-pin: the pinned eval differs from the explicit --arg nixpkgs eval"
    # 3: …and it wins over npins (identical fixtures modulo the bogus npins).
    else if dsc pinOverNpins.toplevel.drvPath != dsc pinOnly.toplevel.drvPath then
      throw "mkguest-pin: npins won over the pinned nixpkgs"
    # 1: everything forces without throwing — including the pin-only case,
    # which has no other nixpkgs source. The drv path is the check's result.
    else
      builtins.seq (force pinOnly) (
        builtins.seq (force pinOverNpins) (dsc pinOnly.toplevel.drvPath)
      )
  '';
in
pkgs.runCommand "sodabox-mkguest-pin"
  {
    nativeBuildInputs = [ pkgs.nix ];
  }
  ''
    set -eu
    # Forcing `.drvPath` instantiates, so `nix eval` needs a store it can
    # write .drv files to — and the sandbox's /nix is read-only. A chroot
    # store under a temp dir solves both: its state lives under the root,
    # while the store directory stays *logically* /nix/store, so the drv
    # paths this check sees are the real ones.
    root=$(mktemp -d)
    mkdir -p "$root/home"
    # `--impure` only lifts pure eval's ban on absolute-path access (the
    # expression reads store paths, nothing else); `system` is passed
    # explicitly, so nothing impure is actually evaluated.
    drv=$(
      nix --store "local?root=$root/store" \
        --extra-experimental-features nix-command \
        eval --impure --raw --expr "$(cat ${expr})"
    )
    case "$drv" in
      /nix/store/*.drv) ;;
      *) echo "mkguest-pin: unexpected eval result: $drv" >&2; exit 1 ;;
    esac
    echo "mkguest-pin: pinned guest evaluates to $drv"
    touch $out
  ''
