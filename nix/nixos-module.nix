# sodabox NixOS host module (ADR-0022): declare VMs in the host configuration
# and render them as read-only definitions the unchanged rootless CLI boots.
#
# The module is a renderer only — no daemon, no root at runtime, no second
# enforcement path (ADR-0007/0022). For each `sodabox.vms.<name>` it renders
# three files under /etc/sodabox/vms/<name>/ as environment.etc symlinks into
# the store: read-only by construction, GC-rooted by the host config, and
# swapped atomically on `nixos-rebuild switch`. The CLI picks them up from
# there (`SODABOX_SYSTEM_DIR`, default /etc/sodabox — crates/common/src/
# paths.rs): `soda ls` labels the VM `declared`, the first `soda start <name>`
# materializes its mutable state in the running user's XDG dirs, and the guest
# is built lazily from the pinned nixpkgs (mkGuest.nix reads `<guestDir>/nixpkgs`).
#
#   definition.toml          the VM's shape, byte-compatible with the CLI's
#                            file contract (crates/common/src/definition.rs)
#   guest/configuration.nix  generated from `packages` + `extraConfig`, with
#                            the hostname derived from the VM name
#   guest/nixpkgs            a symlink to the pinned nixpkgs source
#
# Commit 1 renders no `policy.toml` and no `providers/`: nothing reads a base
# policy yet, and rendering one that nothing consumes would be silent drift —
# the thing the ADR exists to prevent. Base ∪ overlay policy, providers and
# `autoStart` units are later commits, so their options deliberately do not
# exist yet; adding them later is non-breaking.
#
# Import it from a flake:
#   inputs.sodabox.url = "github:mguentner/sodabox";
#   imports = [ sodabox.nixosModules.sodabox ];
# or from a checkout/tarball, no flakes involved:
#   imports = [ (import /path/to/sodabox/nix/nixos-module.nix) ];
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.sodabox;

  ###### Validation — the same rules `soda create` applies (ADR-0022) ######
  #
  # A definition is machine-rendered host config, not user state, so a bad
  # name or size must fail the *rebuild* with a pointer at the option — not
  # the first boot, and never a definition the CLI would silently skip. The
  # functions below mirror crates/common/src/storage.rs and
  # crates/cli/src/guest.rs; their error messages keep that file's wording.

  # `storage::parse_size`: a leading number, then an optional unit (K/M/G/T,
  # case-insensitively, optionally with a B or iB suffix; whitespace allowed
  # around it). Returns the size in bytes.
  parseSizeBytes =
    opt: s:
    let
      t = lib.strings.trim s;
      err = msg: throw "sodabox.${opt}: ${msg}";
      parts = builtins.match "^([0-9]+)(.*)$" t;
      numStr = if parts == null then "" else builtins.head parts;
      # Nix ints are 64-bit signed, so anything longer than 18 digits would
      # overflow on the way to the u64 the CLI parses.
      num = lib.toInt numStr;
      unitRaw = if parts == null then "" else builtins.elemAt parts 1;
      unitUpper = lib.strings.trim (lib.toUpper unitRaw);
      unit =
        if lib.hasSuffix "IB" unitUpper then
          lib.removeSuffix "IB" unitUpper
        else if lib.hasSuffix "B" unitUpper then
          lib.removeSuffix "B" unitUpper
        else
          unitUpper;
      mult =
        {
          "" = 1;
          K = 1024;
          M = 1024 * 1024;
          G = 1024 * 1024 * 1024;
          T = 1024 * 1024 * 1024 * 1024;
        }
        .${unit} or null;
    in
    if t == "" then
      err "empty size"
    else if parts == null then
      err "invalid size '${s}': expected a leading number"
    else if builtins.stringLength numStr > 18 then
      err "invalid size '${s}': number too large"
    else if mult == null then
      err "invalid size '${s}': unknown unit '${unit}'"
    else if num > 9223372036854775807 / mult then
      err "size '${s}' overflows u64"
    else if num * mult == 0 then
      err "size '${s}': must be greater than zero"
    else
      num * mult;

  # `storage::parse_mem_mib`: a bare number is MiB directly (the common
  # `--mem 8192` case); anything unit-carrying is bytes, floored to whole
  # MiB. Returns the size in MiB.
  parseMemMib =
    opt: s:
    let
      t = lib.strings.trim s;
      check = cond: msg: lib.throwIf cond "sodabox.${opt}: ${msg}";
    in
    if builtins.match "^[0-9]+$" t != null then
      let
        mib = check (builtins.stringLength t > 18) "invalid memory '${s}': number too large" (lib.toInt t);
      in
      check (mib == 0) "invalid memory '${s}': must be greater than zero" mib
    else
      let
        mib = (parseSizeBytes opt s) / (1024 * 1024);
      in
      check (mib == 0) "invalid memory '${s}': must be at least 1 MiB" mib;

  # `soda create` accepts any non-empty name; a *declared* one additionally
  # becomes a directory under /etc/sodabox/vms/, so it must be a single path
  # segment.
  assertValidName =
    name:
    lib.throwIf (name == "" || lib.hasInfix "/" name || name == "." || name == "..") (
      "sodabox.vms: '${name}' is not a valid VM name: it must be a non-empty "
      + "single path segment (it becomes /etc/sodabox/vms/${name}/)"
    ) name;

  # `guest::hostname_from_name`, the default of `create --hostname name`:
  # lowercase, map everything outside [a-z0-9-] to '-', trim '-' at the
  # edges, cap at 63. `create` falls back to --hostname static|random when
  # that yields nothing; the module has no such flag, so a name that
  # sanitizes to nothing is a host-config error.
  hostnameFromName =
    name:
    let
      dashed = lib.concatMapStrings (c: if builtins.match "[a-z0-9-]" c != null then c else "-") (
        lib.stringToCharacters (lib.toLower name)
      );
      trimmed =
        let
          m = builtins.match "^-*(.*[^-])-*$" dashed;
        in
        if m == null then "" else builtins.head m;
      capped = lib.substring 0 63 trimmed;
      label =
        let
          m = builtins.match "^(.*[^-])-*$" capped;
        in
        if m == null then "" else builtins.head m;
    in
    lib.throwIf (label == "") (
      "sodabox.vms.${name}: the VM name does not make a valid guest hostname — "
      + "use only [a-z0-9-] (the same rule as `soda create --hostname name`)"
    ) label;

  ###### Rendering ######

  # A TOML basic string, escaped the way the `toml` crate escapes them.
  # Control characters cannot appear in a name, user or size in practice, and
  # silently rendering invalid TOML would defeat the byte contract below.
  tomlString =
    s:
    lib.throwIf (
      builtins.match ".*[[:cntrl:]].*" s != null
    ) "cannot render a value containing control characters as TOML" "\""
    + lib.escape [ "\\" "\"" ] s
    + "\"";

  # `<definitions root>/vms/<name>/definition.toml` — byte-compatible with
  # `VmDefinition`'s serde serialization (crates/common/src/definition.rs),
  # whose roundtrip test pins the same bytes from the Rust side: field order
  # name, user, cpus, mem, disk, homeDisk (only when set), persist, one
  # `key = value` line each. Sizes are rendered as-is, in the CLI's
  # vocabulary (ADR-0022); the parses above only validate them.
  renderDefinition =
    name: vm:
    let
      line = k: v: "${k} = ${v}\n";
      # Forced below so a bad size fails the rebuild, not the first boot.
      _mem = parseMemMib "vms.${name}.mem" vm.mem;
      _disk = parseSizeBytes "vms.${name}.disk" vm.disk;
      _home = if vm.homeDisk == null then null else parseSizeBytes "vms.${name}.homeDisk" vm.homeDisk;
    in
    builtins.seq _mem (
      builtins.seq _disk (
        builtins.seq _home (
          line "name" (tomlString (assertValidName name))
          + line "user" (tomlString vm.user)
          + line "cpus" (toString vm.cpus)
          + line "mem" (tomlString vm.mem)
          + line "disk" (tomlString vm.disk)
          + lib.optionalString (vm.homeDisk != null) (line "homeDisk" (tomlString vm.homeDisk))
          + line "persist" (tomlString vm.persist)
        )
      )
    );

  # A Nix value as Nix expression text, for the generated guest
  # configuration.nix. Plain data only: a lambda cannot live in a file, so
  # it is an eval-time error pointing at the ADR. Derivations and paths
  # render as unquoted store paths — what `environment.systemPackages`
  # accepts — and everything else follows lib.generators.toPretty's shapes.
  renderNix =
    indent: v:
    let
      inner = indent + "  ";
      go = renderNix inner;
      intro = "\n${inner}";
      outro = "\n${indent}";
    in
    if v == null then
      "null"
    else if lib.isBool v then
      (if v then "true" else "false")
    else if lib.isInt v then
      toString v
    else if lib.isFloat v then
      builtins.toJSON v
    else if lib.isString v then
      "\""
      + lib.concatStringsSep "\\n" (
        map (lib.escape [
          "\\"
          "\""
          "\${"
        ]) (lib.filter (x: !lib.isList x) (builtins.split "\n" v))
      )
      + "\""
    else if lib.isPath v then
      toString v
    else if lib.isDerivation v then
      toString v
    else if lib.isList v then
      (if v == [ ] then "[ ]" else "[" + intro + lib.concatMapStringsSep intro go v + outro + "]")
    else if lib.isAttrs v then
      (
        if v == { } then
          "{ }"
        else
          "{"
          + intro
          + lib.concatStringsSep intro (
            lib.mapAttrsToList (k: x: "${lib.strings.escapeNixIdentifier k} = ${go x};") v
          )
          + outro
          + "}"
      )
    else if lib.isFunction v then
      throw "sodabox.vms: extraConfig values must be plain data — a function cannot be rendered into the guest's configuration.nix (ADR-0022)"
    else
      throw "sodabox.vms: cannot render a value of type ${builtins.typeOf v} into the guest's configuration.nix";

  # A config attrset as `a.b.c = value;` lines — the shape of hand-written
  # NixOS configuration and of the ADR's `extraConfig` example. Attrsets
  # are descended into; derivations and `_type`-carrying values
  # (mkDefault and friends) are leaves, so they roundtrip through the file
  # exactly as the module system expects. Keys are escaped per segment, so
  # a literal dot in a key cannot change the path.
  renderConfig =
    attrs:
    let
      indent = "  ";
      walk =
        path: v:
        if lib.isAttrs v && !lib.isDerivation v && !v ? _type then
          (
            if v == { } then
              [
                {
                  inherit path;
                  value = v;
                }
              ]
            else
              lib.concatMap (n: walk (path ++ [ n ]) v.${n}) (lib.attrNames v)
          )
        else
          [
            {
              inherit path;
              value = v;
            }
          ];
      entries = walk [ ] attrs;
      entry =
        e:
        "${indent}${lib.concatStringsSep "." (map lib.strings.escapeNixIdentifier e.path)} = ${renderNix indent e.value};";
    in
    if entries == [ ] then "{ }" else "{\n" + lib.concatStringsSep "\n" (map entry entries) + "\n}";

  # `…/guest/configuration.nix` — generated from `packages` + `extraConfig`
  # (ADR-0022). The module owns two keys — the hostname (from the VM name)
  # and the package list (the `packages` option) — so extraConfig cannot
  # clobber either: it would be silent drift, and both have a dedicated
  # option. The sodabox base module (the non-negotiable how: kernel, store
  # share, ssh bring-up) is layered under this file by mkGuest.nix —
  # deliberately no options for it.
  renderGuestConfig =
    name: vm:
    let
      owned = {
        networking.hostName = hostnameFromName name;
        environment.systemPackages = vm.packages;
      };
      guestConfig =
        lib.throwIf (vm.extraConfig ? networking.hostName)
          (
            "sodabox.vms.${name}: extraConfig cannot set networking.hostName — "
            + "the guest hostname comes from the VM name (ADR-0022)"
          )
          (
            lib.throwIf (vm.extraConfig ? environment.systemPackages)
              (
                "sodabox.vms.${name}: extraConfig cannot set environment.systemPackages — "
                + "use the packages option"
              )
              (
                lib.throwIf (vm.extraConfig ? networking && !lib.isAttrs vm.extraConfig.networking)
                  (
                    "sodabox.vms.${name}: extraConfig sets 'networking' to a non-attrset, "
                    + "which would clobber the generated hostname"
                  )
                  (
                    lib.throwIf (vm.extraConfig ? environment && !lib.isAttrs vm.extraConfig.environment) (
                      "sodabox.vms.${name}: extraConfig sets 'environment' to a non-attrset, "
                      + "which would clobber the generated package list"
                    ) (lib.recursiveUpdate owned vm.extraConfig)
                  )
              )
          );
    in
    ''
      # Generated by the sodabox NixOS module (ADR-0022) from
      # sodabox.vms.${name} — the host configuration is authoritative for
      # what runs inside this guest; edits are overwritten at the next
      # `nixos-rebuild switch`. The sodabox base module (kernel, store
      # share, ssh bring-up) is layered under this file by mkGuest.nix.
      { ... }:
      ${renderConfig guestConfig}
    '';

  # One declared VM → its three files under /etc/sodabox/vms/<name>/.
  # environment.etc's default symlink mode is the point: /etc/sodabox is a
  # tree of symlinks into the store, so a definition is read-only by
  # construction and a switch swaps it atomically.
  renderVm =
    name: vm:
    let
      # The pinned nixpkgs source: a path, a store-path string, or a flake
      # input (its outPath) — `toString` handles the first two. Its context
      # keeps the source in the host closure, i.e. GC-rooted by the host
      # config (ADR-0022).
      pin =
        if lib.isAttrs vm.nixpkgs && vm.nixpkgs ? outPath then vm.nixpkgs.outPath else toString vm.nixpkgs;
    in
    {
      "sodabox/vms/${name}/definition.toml".source = pkgs.writeText "sodabox-definition-${name}.toml" (
        renderDefinition name vm
      );
      "sodabox/vms/${name}/guest/configuration.nix".source =
        pkgs.writeText "sodabox-guest-config-${name}.nix" (renderGuestConfig name vm);
      "sodabox/vms/${name}/guest/nixpkgs".source = pin;
    };

  # The per-VM option surface — the resources + guest subset only (ADR-0022
  # commit 1). policy/gateway/providers/autoStart are later commits; they
  # are absent on purpose so that adding them is non-breaking.
  vmOptions = {
    options = {
      user = lib.mkOption {
        type = lib.types.nonEmptyStr;
        description = ''
          The unprivileged user the VM belongs to and runs as (required).
          The module does not manage users: this one must exist
          (users.users), and nothing adds it to the kvm group —
          `soda preflight` still applies (ADR-0010/0022).
        '';
      };

      cpus = lib.mkOption {
        type = lib.types.ints.positive;
        default = 2;
        description = "Guest vCPUs (`soda create --cpus` default).";
      };

      mem = lib.mkOption {
        type = lib.types.str;
        default = "2048M";
        description = ''
          Guest RAM, in the CLI's size vocabulary, rendered as-is into the
          definition (`soda create --mem` default; a bare number is MiB).
        '';
      };

      disk = lib.mkOption {
        type = lib.types.str;
        default = "8G";
        description = "Data disk size, sparse (ADR-0008) — `soda create --disk` default.";
      };

      homeDisk = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          Home disk size (ADR-0014). Unset means the CLI default (1G), and
          the key is omitted from the definition — the same contract as
          `create --home-disk`.
        '';
      };

      persist = lib.mkOption {
        type = lib.types.enum [
          "full"
          "home"
          "none"
        ];
        default = "full";
        description = "What survives a stop (ADR-0014) — `soda create --persist` vocabulary.";
      };

      nixpkgs = lib.mkOption {
        type = lib.types.oneOf [
          lib.types.path
          lib.types.attrs
        ];
        default = pkgs.path;
        description = ''
          The nixpkgs the guest is built against: a path, a store-path
          string, or a flake input (its outPath). Defaults to the host's
          own pkgs.path, so one pin moves host and guests together; pin it
          per VM to run a guest on stable while the host tracks unstable
          (ADR-0022).
        '';
      };

      packages = lib.mkOption {
        type = lib.types.listOf lib.types.package;
        default = [ ];
        description = ''
          Guest packages, rendered into the generated configuration.nix's
          environment.systemPackages.
        '';
      };

      extraConfig = lib.mkOption {
        type = lib.types.attrs;
        default = { };
        description = ''
          Raw guest NixOS configuration, rendered as-is into the generated
          configuration.nix. Plain data only (attrsets, lists, strings,
          numbers, booleans, derivations) — a lambda cannot be rendered
          into a file. The module owns networking.hostName (from the VM
          name) and environment.systemPackages (the packages option).
        '';
      };
    };
  };
in
{
  options.sodabox = {
    # Used by the later autoStart units (ADR-0022 commit 4); nothing forces
    # it in commit 1, so a host that declares only VMs does not need the
    # overlay (nix/overlay.nix) — the default is forced by whatever uses it.
    package = lib.mkOption {
      type = lib.types.package;
      default = pkgs.sodabox;
      description = ''
        The sodabox package this host's declared VMs run. The default needs
        the sodabox overlay (nix/overlay.nix); set it explicitly if you do
        not add the overlay.
      '';
    };

    vms = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule vmOptions);
      default = { };
      description = ''
        VMs declared in the host configuration (ADR-0022). Each renders a
        read-only definition under /etc/sodabox/vms/<name>/ that the
        unchanged rootless CLI picks up: `soda ls` labels it `declared`,
        `soda create` refuses the name, and the first `soda start <name>`
        materializes its state in the declared user's XDG dirs. Mutable
        state never leaves the data dir; `nixos-rebuild switch` never
        touches a running VM — the new generation is picked up at the next
        `start`.
      '';
    };
  };

  config = lib.mkIf (cfg.vms != { }) {
    environment.etc = lib.mkMerge (lib.mapAttrsToList renderVm cfg.vms);
  };
}
