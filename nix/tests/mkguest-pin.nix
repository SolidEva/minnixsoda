# Eval-only check for the guest nixpkgs pin (ADR-0022, chunk 4): mkGuest.nix
# must build a declared VM's guest from `<guestDir>/nixpkgs` — a symlink to a
# store path, as the NixOS host module renders it — with no npins and no
# fetching. Not a NixOS test: no KVM, no guest closure build, no VM — the
# guest is only evaluated, far enough to force the NixOS eval (the
# toplevel/kernel/initrd/store `.drvPath`s). Four things are proven, each by
# an eval that would throw otherwise:
#
#   1. the pin alone resolves — the fixture has no npins, so a guest dir
#      without a working pin cannot evaluate at all ("no nixpkgs");
#   2. the pinned eval is identical to one handed the same nixpkgs explicitly
#      (`--arg nixpkgs`), i.e. the symlink is the nixpkgs actually used;
#   3. the pin wins over npins (the ADR's "host definition wins" rule) — a
#      fixture with a bogus npins dir still evaluates from the pin, identically;
#   4. the *module's own render* evaluates — the fourth fixture is not
#      hand-written but the NixOS module's output (the same declarations
#      module-render pins byte-wise). module-render pins the rendered
#      bytes; this check proves they parse and type-check, so a generated
#      configuration.nix that does not evaluate fails here, not at a user's
#      first `soda start`. Two levels, because of one sandbox limit:
#        - a packages-free render is pushed through the full mkGuest eval,
#          pin and all (proof 4 proper);
#        - the with-packages render is imported directly and its values
#          checked against the very option types that will receive them.
#          Packages render as bare store paths, which `types.package`
#          merges via `builtins.storePath` — a *realization* the
#          sandbox's chroot store cannot do, but the impure `nix-build`
#          of a real `soda start` can (the package is in the host closure
#          either way). What is checkable without realizing — that the
#          rendered file parses, carries the hostname from the VM name,
#          and that its package entries pass `types.package`'s own check
#          — is checked.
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
  pinFixture = pkgs.runCommand "minnixsoda-mkguest-pin-fixture" { } ''
    mkdir -p $out
    cp ${./guest/configuration.nix} $out/configuration.nix
    ln -s ${nixpkgs.outPath} $out/nixpkgs
  '';

  # Same, plus an npins dir that would break the eval if it were preferred
  # over the pin (its nixpkgs does not exist): proves precedence, not just
  # presence.
  pinOverNpinsFixture = pkgs.runCommand "minnixsoda-mkguest-pin-over-npins-fixture" { } ''
    mkdir -p $out/npins
    cp ${./guest/configuration.nix} $out/configuration.nix
    ln -s ${nixpkgs.outPath} $out/nixpkgs
    echo '{ nixpkgs = "/nonexistent-nixpkgs"; }' > $out/npins/default.nix
  '';

  # The module, evaluated standalone with a VM that exercises the
  # guest-generating options — the same declaration module-render pins
  # byte-wise. The environment.etc sources are the very store paths a
  # host's activation symlinks into /etc, so these are the guest inputs a
  # declared VM really carries under /etc/minnixsoda/vms/<name>/guest/.
  moduleEvalWith =
    packages:
    (import "${nixpkgs}/nixos/lib/eval-config.nix" {
      system = pkgs.stdenv.hostPlatform.system;
      modules = [
        ../nixos-module.nix
        {
          minnixsoda.vms.agent = {
            inherit packages;
            extraConfig.programs.git.enable = true;
          };
        }
      ];
    }).config.environment.etc;

  # The full-surface render (packages included), imported directly by the
  # check below: its bytes must parse, carry the hostname, and its package
  # entries must pass types.package's check.
  moduleConfigWithPackages =
    (moduleEvalWith [ pkgs.hello ])."minnixsoda/vms/agent/guest/configuration.nix".source;

  # The packages-free render, as a guest dir: this one is pushed through the
  # full mkGuest eval (see the header for why packages are left out there).
  moduleRenderedNoPackages = moduleEvalWith [ ];
  moduleFixture = pkgs.runCommand "minnixsoda-mkguest-module-fixture" { } ''
    mkdir -p $out
    cp ${
      moduleRenderedNoPackages."minnixsoda/vms/agent/guest/configuration.nix".source
    } $out/configuration.nix
    ln -s ${moduleRenderedNoPackages."minnixsoda/vms/agent/guest/nixpkgs".source} $out/nixpkgs
  '';

  # The whole check as one expression, evaluated pure by `nix eval` below.
  # Store paths only: the fixtures, the pinned source and mkGuest itself.
  expr = pkgs.writeText "minnixsoda-mkguest-pin-expr.nix" ''
    let
      system = "${pkgs.stdenv.hostPlatform.system}";
      lib = import "${nixpkgs.outPath}/lib";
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
      # Proof 4: the module's own render, evaluated through mkGuest from
      # its pin — no npins, so a guest dir whose generated configuration.nix
      # does not parse or type-check cannot get here at all.
      moduleRendered = mkGuest {
        guestDir = "${moduleFixture}";
        inherit system;
      };
      # The with-packages render, short of realization (see the header):
      # the generated file must parse, own the hostname, and its package
      # entries must be what `types.package` accepts.
      withPackages = import "${moduleConfigWithPackages}" { };
      packageOk = x: lib.types.package.check x;
      packagesOk = builtins.all packageOk withPackages.environment.systemPackages;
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
    # 4b: the with-packages render parses and carries what it must.
    if withPackages.networking.hostName != "agent" then
      throw "mkguest-pin: the generated configuration.nix lost the hostname from the VM name"
    else if withPackages.programs.git.enable != true then
      throw "mkguest-pin: the generated configuration.nix lost extraConfig"
    else if !packagesOk then
      throw "mkguest-pin: the rendered packages are not package values environment.systemPackages accepts"
    # 2: the pin is the nixpkgs actually used…
    else if dsc pinOnly.toplevel.drvPath != dsc explicit.toplevel.drvPath then
      throw "mkguest-pin: the pinned eval differs from the explicit --arg nixpkgs eval"
    # 3: …and it wins over npins (identical fixtures modulo the bogus npins).
    else if dsc pinOverNpins.toplevel.drvPath != dsc pinOnly.toplevel.drvPath then
      throw "mkguest-pin: npins won over the pinned nixpkgs"
    # 1 + 4a: everything forces without throwing — including the pin-only
    # case, which has no other nixpkgs source, and the module's own
    # render. The drv path is the check's result.
    else
      builtins.seq (force pinOnly) (
        builtins.seq (force pinOverNpins) (
          builtins.seq (force moduleRendered) (dsc pinOnly.toplevel.drvPath)
        )
      )
  '';
in
pkgs.runCommand "minnixsoda-mkguest-pin"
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
