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
#   policy.toml              the base egress policy (ADR-0006), byte-compatible
#                            with VmPolicy (crates/common/src/policy.rs) — the
#                            whole policy of a declared VM for now: the runtime
#                            editing verbs are refused with a pointer here,
#                            and `soda policy push` applies a new base to a
#                            running VM. `[gateway]` (ADR-0020) renders from
#                            sodabox.vms.<name>.gateway when it is enabled
#   guest/configuration.nix  generated from `packages` + `extraConfig`, with
#                            the hostname derived from the VM name
#   guest/nixpkgs            a symlink to the pinned nixpkgs source
#
#   providers/<name>.toml    host-wide provider files (ADR-0020), one per
#                            sodabox.providers.<name>, byte-compatible with
#                            ProviderSpec (crates/common/src/provider.rs)
#
# Providers, policy and the gateway are rendered because the CLI reads
# them (ADR-0022 commits 2–5): a VM declared here resolves its model
# aliases' providers from /etc/sodabox/providers/ — and, for now, from
# nowhere else — and its policy from the rendered policy.toml alone
# (including `[gateway]` and the `[[models]]` alias table), while user
# VMs keep using only their own dirs, exactly as before; `soda provider
# ls` marks which is which, and `soda policy show` prints a declared
# VM's base with its provenance. `autoStart` units are a later commit,
# so their options deliberately do not exist yet; adding them later is
# non-breaking.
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

  # `provider::validate_name` (crates/common/src/provider.rs) — the profile
  # name rules: the name becomes a file under /etc/sodabox/providers/, so it
  # must be a single path segment in that vocabulary.
  assertValidProviderName =
    name:
    lib.throwIf (builtins.match "^[a-z0-9][a-z0-9_-]*$" name == null || builtins.stringLength name > 64)
      (
        "sodabox.providers: '${name}' is not a valid provider name: use lowercase "
        + "letters, digits, '-' and '_' (it becomes /etc/sodabox/providers/${name}.toml)"
      )
      name;

  # The same rules `Provider::parse` applies (crates/common/src/provider.rs),
  # so a bad provider fails the *rebuild* with a pointer at the option — not
  # the first request that names it. Messages keep that file's wording.
  validateProvider =
    name: p:
    let
      err = msg: "sodabox.providers.${name}: ${msg}";
      a = p.auth;
      # `Auth`'s rule: exactly one credential source, and it must be non-empty.
      exactlyOne =
        (a.command != null && a.command != [ ] && a.env == null)
        || (a.env != null && a.env != "" && a.command == null);
    in
    lib.throwIf (!(lib.hasPrefix "http://" p.baseUrl || lib.hasPrefix "https://" p.baseUrl))
      (err "baseUrl must start with http:// or https://")
      (
        lib.throwIf (a != null && !exactlyOne) (err "auth needs exactly one of `command` or `env`") (
          lib.throwIf (
            a != null && (a.header == "" || !builtins.all isHeaderNameByte (lib.stringToCharacters a.header))
          ) (err "invalid auth header name") p
        )
      );

  # RFC 9110 token characters, the bytes a header name may have
  # (`is_header_name_byte`).
  isHeaderNameByte = c: builtins.match "[A-Za-z0-9!#$%&'*+.^_`|~-]" c != null;

  ###### Policy validation — the same rules the CLI applies (ADR-0006/0022) ######
  #
  # A policy is machine-rendered host config, so a rule the allowlist would
  # refuse to compile must fail the *rebuild* with a pointer at the option —
  # not the first connection it governs. The functions below mirror
  # `Rule::validate`, `BlocklistEntry::validate` and the parsers they use
  # (crates/common/src/policy.rs, allowlist.rs); their error messages keep
  # those files' wording.

  # `validate_domain`: control characters, then the name without its optional
  # `*.` prefix is a plausible hostname — not a URL, no whitespace, no
  # malformed labels — and within 253 bytes.
  validateDomain =
    opt: name:
    let
      err = msg: "sodabox.${opt}: ${msg}";
      n = if lib.hasPrefix "*." name then lib.removePrefix "*." name else name;
    in
    lib.throwIf (builtins.match ".*[[:cntrl:]].*" name != null)
      (err "invalid domain '${name}': contains control characters")
      (
        lib.throwIf (n == "" || builtins.stringLength n > 253)
          (err "invalid domain '${name}': empty or too long")
          (
            lib.throwIf (lib.hasInfix "://" n || lib.hasInfix "/" n)
              (err "invalid domain '${name}': looks like a URL, not a hostname")
              (
                lib.throwIf (builtins.match ".*[[:space:]].*" n != null)
                  (err "invalid domain '${name}': contains whitespace")
                  (
                    lib.throwIf (
                      lib.hasPrefix "." n || lib.hasSuffix "." n || lib.hasInfix ".." n
                    ) (err "invalid domain '${name}': malformed label") name
                  )
              )
          )
      );

  # An IPv4 octet as `std::net` parses it: 0–255, no leading zeros.
  ipv4Octet = "(25[0-5]|2[0-4][0-9]|1[0-9][0-9]|[1-9]?[0-9])";
  isIpv4 = s: builtins.match "(${ipv4Octet}\\.){3}${ipv4Octet}" s != null;

  # An IPv6 address as `std::net` parses it: colon-separated hex groups
  # with one optional `::` compression, optionally ending in an IPv4 dotted
  # quad (which stands for the last two groups, and is only valid at the
  # very end). No compression: exactly 8 groups; with one: at most 7 — the
  # compression expands to fill the rest.
  isIpv6 =
    s:
    let
      # `builtins.split` interleaves the non-matching parts with the matches,
      # so one `::` is three elements, two are five.
      m = builtins.split "::" s;
      occurrences = (builtins.length m - 1) / 2;
      # The group count of one colon-separated side, or null if malformed:
      # no empty groups (a stray single `:` shows up as one), each a hex
      # group, except that the last may be an IPv4 quad standing for two.
      sideGroups =
        allowQuad: side:
        let
          gs = lib.splitString ":" side;
          lastG = lib.last gs;
          quad = allowQuad && builtins.match ".*\\..*" lastG != null;
          ok =
            builtins.all (g: g != "") gs
            && builtins.all (g: builtins.match "[0-9A-Fa-f]{1,4}" g != null) (
              if quad then lib.take (builtins.length gs - 1) gs else gs
            )
            && (!quad || isIpv4 lastG);
        in
        if side == "" then
          0
        else if ok then
          builtins.length gs + (if quad then 1 else 0)
        else
          null;
    in
    if occurrences == 0 then
      sideGroups true s == 8
    else if occurrences == 1 then
      let
        left = sideGroups false (builtins.head m);
        right = sideGroups true (builtins.elemAt m 2);
      in
      left != null && right != null && left + right <= 7
    else
      false;

  # `allowlist::IpCidr::parse`: an address or address/prefix, the prefix
  # within the family's width (32 for IPv4, 128 for IPv6).
  validateCidr =
    opt: cidr:
    let
      err = msg: "sodabox.${opt}: ${msg}";
      parts = lib.splitString "/" cidr;
      addr = builtins.head parts;
      prefixText = if builtins.length parts == 2 then builtins.elemAt parts 1 else null;
      prefix = if prefixText == null then null else toInt10 prefixText;
      isV4 = isIpv4 addr;
      isV6 = isIpv6 addr;
    in
    lib.throwIf (builtins.length parts > 2) (err "bad CIDR '${cidr}'") (
      lib.throwIf (!isV4 && !isV6) (err "bad IP '${addr}'") (
        lib.throwIf (
          prefix != null && prefix > (if isV4 then 32 else 128)
        ) (err "prefix /${toString prefix} too large for ${addr}") cidr
      )
    );

  # `policy::SERVICES` (crates/common/src/policy.rs): the services sodabox
  # itself offers the guest. A `service` rule may only name one of these.
  services = [ "inference" ];

  # A run of decimal digits to an int, the way Rust's integer parsers read
  # them (leading zeros included — `"024"` is 24, unlike a JSON number).
  hexDigit =
    c:
    {
      "0" = 0;
      "1" = 1;
      "2" = 2;
      "3" = 3;
      "4" = 4;
      "5" = 5;
      "6" = 6;
      "7" = 7;
      "8" = 8;
      "9" = 9;
      "a" = 10;
      "b" = 11;
      "c" = 12;
      "d" = 13;
      "e" = 14;
      "f" = 15;
    }
    .${c};

  toInt10 =
    s:
    lib.throwIf (builtins.match "[0-9]+" s == null) "not a number: '${s}'" (
      lib.foldl' (acc: c: acc * 10 + hexDigit c) 0 (lib.stringToCharacters s)
    );

  # `allowlist::PortSpec::parse`: a comma-separated list of ports and lo-hi
  # ranges, each within u16, lo ≤ hi. An empty or whitespace-only list means
  # "any port", which nobody means by it — rejected here the way
  # `BlocklistEntry::validate` rejects it.
  validatePorts =
    opt: ports:
    let
      err = msg: "sodabox.${opt}: ${msg}";
      checkPart =
        part:
        let
          m = builtins.match "([0-9]+)(-([0-9]+))?" part;
        in
        if m == null then
          throw (err "bad port '${part}'")
        else
          let
            lo = toInt10 (builtins.head m);
            hi = if builtins.elemAt m 2 == null then lo else toInt10 (builtins.elemAt m 2);
          in
          lib.throwIf (lo > 65535 || hi > 65535) (err "bad port '${part}'") (
            lib.throwIf (lo > hi) (err "inverted port range '${part}'") true
          );
      parts = map (p: lib.strings.trim p) (lib.splitString "," ports);
      # Forces every part's check, so a bad one throws with its own message.
      _ = builtins.all checkPart parts;
    in
    lib.throwIf (lib.strings.trim ports == "") (err "empty port list") (builtins.seq _ ports);

  # `allowlist::Proto::parse`: tcp or udp, case-insensitively.
  validateProto =
    opt: proto:
    lib.throwIf (
      !builtins.elem (lib.toLower proto) [
        "tcp"
        "udp"
      ]
    ) ("sodabox.${opt}: unknown proto '${lib.toLower proto}'") proto;

  # One `[[rules]]` entry: the kind picks which fields the variant carries,
  # so a field the kind does not take is rejected — serde would drop it
  # silently — and a missing one is named, exactly like `Rule::validate`
  # judges the compiled form.
  validateRule =
    opt: rule:
    let
      err = msg: "sodabox.${opt}: ${msg}";
      # serde's shape per kind: which fields the variant takes.
      takes =
        {
          ip = {
            cidr = true;
            name = false;
            scope = false;
            ports = true;
            proto = true;
          };
          domain = {
            cidr = false;
            name = true;
            scope = true;
            ports = true;
            proto = true;
          };
          resolve = {
            cidr = false;
            name = true;
            scope = true;
            ports = false;
            proto = false;
          };
          service = {
            cidr = false;
            name = true;
            scope = false;
            ports = false;
            proto = false;
          };
        }
        .${rule.kind};
      fields = builtins.attrNames takes;
      # `scope` has a default, so only a non-default value counts as set.
      isSet = f: rule.${f} != null && !(f == "scope" && rule.${f} == "subdomains");
      forbidden = lib.filter (f: !takes.${f} && isSet f) fields;
      # Which of the carried fields must be present: the target itself.
      required = lib.filter (f: rule.${f} == null) (
        {
          ip = [ "cidr" ];
          domain = [ "name" ];
          resolve = [ "name" ];
          service = [ "name" ];
        }
        .${rule.kind}
      );
      content =
        if rule.kind == "ip" then
          validateCidr "${opt}.cidr" rule.cidr
          + (if rule.ports != null then validatePorts "${opt}.ports" rule.ports else "")
          + (if rule.proto != null then validateProto "${opt}.proto" rule.proto else "")
        else if rule.kind == "domain" then
          validateDomain "${opt}.name" rule.name
          + (if rule.ports != null then validatePorts "${opt}.ports" rule.ports else "")
          + (if rule.proto != null then validateProto "${opt}.proto" rule.proto else "")
        else if rule.kind == "resolve" then
          validateDomain "${opt}.name" rule.name
        else
          lib.throwIf (!builtins.elem rule.name services)
            (err "unknown service '${rule.name}' (known: ${lib.strings.concatStringsSep ", " services})")
            rule.name;
    in
    lib.throwIf (forbidden != [ ]) (err "kind '${rule.kind}' takes no ${toString forbidden}") (
      lib.throwIf (required != [ ]) (err "kind '${rule.kind}' requires ${toString required}") (
        builtins.seq content rule
      )
    );

  # One `[[blocklist]]` entry, judged like `BlocklistEntry::validate`.
  validateBlocklistEntry =
    opt: entry:
    let
      err = msg: "sodabox.${opt}: ${msg}";
      takes =
        {
          ip = {
            cidr = true;
            name = false;
            scope = false;
            ports = true;
            proto = true;
          };
          domain = {
            cidr = false;
            name = true;
            scope = true;
            ports = true;
            proto = true;
          };
        }
        .${entry.kind};
      fields = builtins.attrNames takes;
      isSet = f: entry.${f} != null && !(f == "scope" && entry.${f} == "exact");
      forbidden = lib.filter (f: !takes.${f} && isSet f) fields;
      required = lib.filter (f: entry.${f} == null) (
        if entry.kind == "ip" then [ "cidr" ] else [ "name" ]
      );
      content =
        if entry.kind == "ip" then
          validateCidr "${opt}.cidr" entry.cidr
          + (if entry.ports != null then validatePorts "${opt}.ports" entry.ports else "")
          + (if entry.proto != null then validateProto "${opt}.proto" entry.proto else "")
        else
          validateDomain "${opt}.name" entry.name
          + (if entry.ports != null then validatePorts "${opt}.ports" entry.ports else "")
          + (if entry.proto != null then validateProto "${opt}.proto" entry.proto else "");
    in
    lib.throwIf (forbidden != [ ]) (err "kind '${entry.kind}' takes no ${toString forbidden}") (
      lib.throwIf (required != [ ]) (err "kind '${entry.kind}' requires ${toString required}") (
        builtins.seq content entry
      )
    );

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

  # A TOML array of strings, the way the `toml` crate writes them. Only
  # ever rendered for a non-empty list (validated first), so the `[]` case
  # never occurs.
  tomlArray = xs: "[" + lib.concatStringsSep ", " (map tomlString xs) + "]";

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
    name: vm: providerNames:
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
      "sodabox/vms/${name}/policy.toml".source = pkgs.writeText "sodabox-policy-${name}.toml" (
        renderPolicy name vm providerNames
      );
      "sodabox/vms/${name}/guest/configuration.nix".source =
        pkgs.writeText "sodabox-guest-config-${name}.nix" (renderGuestConfig name vm);
      "sodabox/vms/${name}/guest/nixpkgs".source = pin;
    };

  # One declared provider → its file under /etc/sodabox/providers/. The same
  # symlink-into-store pattern as `renderVm`: read-only by construction,
  # GC-rooted by the host config, swapped atomically on `nixos-rebuild
  # switch` — and re-read by the gateway per request, so a switch reaches a
  # declared VM's running gateway without a restart.
  renderProvider =
    name: p:
    let
      # Forced so a bad provider fails the rebuild, not the first request.
      _name = assertValidProviderName name;
      _valid = validateProvider name p;
      line = k: v: "${k} = ${v}\n";
      # `ProviderSpec`'s field order; `None`s and the default header are
      # omitted — they parse back to the same values.
      a = p.auth;
      authSection = lib.optionalString (a != null) (
        "\n[auth]\n"
        + lib.optionalString (a.header != "authorization") (line "header" (tomlString a.header))
        + lib.optionalString (a.scheme != null) (line "scheme" (tomlString a.scheme))
        + lib.optionalString (a.command != null) (line "command" (tomlArray a.command))
        + lib.optionalString (a.env != null) (line "env" (tomlString a.env))
      );
    in
    builtins.seq _name (
      builtins.seq _valid {
        "sodabox/providers/${name}.toml".source = pkgs.writeText "sodabox-provider-${name}.toml" (
          lib.optionalString (p.description != null) (line "description" (tomlString p.description))
          + line "api" (tomlString p.api)
          + line "base_url" (tomlString p.baseUrl)
          + authSection
        );
      }
    );

  # The base's `version`: derived from the rendered rules, not a counter.
  # The supervisor does not order versions — what needs identifying is
  # content: after a switch, `soda policy show` reports a running VM's
  # version differing from its definition's until `policy push` applies
  # the new base. 28 bits of sha256, well inside u32.
  policyVersion =
    body: lib.fromHexString (builtins.substring 0 7 (builtins.hashString "sha256" body));

  # One `[[rules]]` table: `kind` first (serde's internally-tagged layout),
  # then the variant's fields in declaration order, `None`s omitted.
  renderRule =
    rule:
    let
      line = k: v: "${k} = ${v}\n";
      opt = k: lib.optionalString (rule.${k} != null) (line k (tomlString rule.${k}));
    in
    "\n[[rules]]\n"
    + line "kind" (tomlString rule.kind)
    + (
      if rule.kind == "ip" then
        line "cidr" (tomlString rule.cidr) + opt "ports" + opt "proto"
      else if rule.kind == "domain" then
        line "name" (tomlString rule.name)
        + line "scope" (tomlString rule.scope)
        + opt "ports"
        + opt "proto"
      else if rule.kind == "resolve" then
        line "name" (tomlString rule.name) + line "scope" (tomlString rule.scope)
      else
        line "name" (tomlString rule.name)
    );

  # One `[[blocklist]]` table, same layout. A domain entry's scope defaults
  # to `exact` — unlike a rule — so it is always rendered.
  renderBlocklistEntry =
    entry:
    let
      line = k: v: "${k} = ${v}\n";
      opt = k: lib.optionalString (entry.${k} != null) (line k (tomlString entry.${k}));
    in
    "\n[[blocklist]]\n"
    + line "kind" (tomlString entry.kind)
    + (
      if entry.kind == "ip" then
        line "cidr" (tomlString entry.cidr) + opt "ports" + opt "proto"
      else
        line "name" (tomlString entry.name)
        + line "scope" (tomlString entry.scope)
        + opt "ports"
        + opt "proto"
    );

  # `[gateway]` (ADR-0020) — the settings half of the gateway config,
  # rendered in `VmPolicy`'s field order: after the rules, before the
  # blocklist. An off gateway renders nothing — `enabled = false` is the
  # parse default — and `quota` mirrors `GatewayConfig`'s
  # skip_serializing_if: only "unlimited" is ever written. Both dead
  # shapes fail the rebuild instead: a quota for a gateway that is off,
  # and an enabled gateway no rule lets the guest reach — for a user VM
  # `soda gateway enable` prints a note about the missing service rule,
  # and a declared VM has no interactive moment to note it at.
  renderGateway =
    opt: gateway: rules:
    let
      err = msg: throw "sodabox.${opt}: ${msg}";
      reachable = builtins.any (r: r.kind == "service" && r.name == "inference") rules;
    in
    lib.throwIf (gateway.quota != "limited" && !gateway.enable)
      (err "quota = \"${gateway.quota}\" while enable is false — turn the gateway on or drop quota")
      (
        lib.throwIf (gateway.enable && !reachable)
          (err "the enabled gateway is unreachable — the guest needs a `service` rule for `inference` in policy.rules; add { kind = \"service\"; name = \"inference\"; } or drop enable")
          (
            if gateway.enable then
              "\n[gateway]\nenabled = true\n"
              + lib.optionalString (gateway.quota == "unlimited") "quota = \"unlimited\"\n"
            else
              ""
          )
      );

  # The `[[models]]` tables — the alias table (ADR-0020), after
  # `[gateway]` in `VmPolicy`'s field order. Validated with the same rules
  # the gateway applies at load (`ModelAlias::validate` +
  # `VmPolicy::validate_models`, crates/common/src/policy.rs — messages
  # keep that file's wording), plus the two the module owns: the table
  # needs the gateway on, and every `provider` must be declared in
  # sodabox.providers — a declared VM resolves providers from the host
  # config only (ADR-0022), so a user-only name would fail every request.
  # `initial_quota` and `quota` mirror ModelAlias's skip_serializing_if:
  # only set values are written.
  renderModels =
    opt: gateway: providerNames:
    let
      err = msg: throw "sodabox.${opt}: ${msg}";
      # `validate_alias`: 1–128 bytes, no whitespace. POSIX ERE classes —
      # `builtins.match` is not ECMAScript, `\S` is a hard error there.
      # Exotic Unicode whitespace slips past [:space:] and still fails the
      # gateway's own check at start, loudly.
      aliasOk = alias: builtins.match "^[^[:space:]]+$" alias != null;
      providerOk = name: builtins.match "^[a-z0-9][a-z0-9_-]*$" name != null;
      # Control characters, the way `validate_alias` refuses them —
      # [:cntrl:] is 0x00–0x1f and 0x7f, Rust's ASCII `is_control` set.
      # `builtins.match` must match the whole string, so the `.*`s make
      # this a containment test — tomlString's own idiom; without them
      # only a lone control character would match.
      hasControl = s: builtins.match ".*[[:cntrl:]].*" s != null;
      checkModel =
        m:
        lib.throwIf (m.alias == "" || builtins.stringLength m.alias > 128)
          (err "invalid model alias '${m.alias}': must be 1–128 bytes")
          (
            lib.throwIf (!aliasOk m.alias || hasControl m.alias)
              (err "invalid model alias '${m.alias}': no whitespace or control characters")
              (
                lib.throwIf (!providerOk m.provider || builtins.stringLength m.provider > 64)
                  (err "model '${m.alias}': provider: invalid profile name '${m.provider}': use lowercase letters, digits, '-' and '_'")
                  (
                    lib.throwIf (m.model == "" || hasControl m.model)
                      (err "model '${m.alias}': invalid upstream model name")
                      (
                        lib.throwIf (!builtins.elem m.provider providerNames)
                          (err "model '${m.alias}': no provider '${m.provider}' declared — add sodabox.providers.${m.provider}; a declared VM resolves providers from the host config only")
                          (
                            lib.throwIf (m.quota == "limited")
                              (err "model '${m.alias}': quota = \"limited\" is the default — per-alias quota can only turn metering off; drop it or use \"unlimited\"")
                              m
                          )
                      )
                  )
              )
          );
      checked = map checkModel gateway.models;
      # `VmPolicy::validate_models`: no alias twice.
      seen = lib.foldl' (
        acc: m:
        lib.throwIf (builtins.elem m.alias acc) (err "model alias '${m.alias}' is defined twice") (
          acc ++ [ m.alias ]
        )
      ) [ ] checked;
      renderModel =
        m:
        "\n[[models]]\n"
        + "alias = ${tomlString m.alias}\n"
        + "provider = ${tomlString m.provider}\n"
        + "model = ${tomlString m.model}\n"
        + lib.optionalString (m.initialQuota != null) "initial_quota = ${toString m.initialQuota}\n"
        + lib.optionalString (m.quota != null) "quota = \"${m.quota}\"\n";
    in
    lib.throwIf (gateway.models != [ ] && !gateway.enable)
      (err "models while the gateway is off — turn the gateway on or drop models")
      (builtins.seq (builtins.length seen) (lib.concatMapStrings renderModel checked));

  # `<definitions root>/vms/<name>/policy.toml` — the base policy
  # (ADR-0006/0022), byte-compatible with `VmPolicy`'s serde shape
  # (crates/common/src/policy.rs): `version`, then one `[[rules]]` table per
  # rule and one `[[blocklist]]` table per entry. Rendered for every
  # declared VM — an unset `policy` is a declared deny-by-default, not a
  # missing file — with a header saying where it comes from, the same
  # provenance convention `PolicyFile` writes for profile merges
  # (ADR-0015). Read-only like everything under the definitions root: the
  # runtime editing verbs are refused for a declared VM, `nixos-rebuild
  # switch` swaps this file, and `soda policy push` applies it to a
  # running VM.
  renderPolicy =
    name: vm: providerNames:
    let
      opt = "vms.${name}.policy";
      # Validated first: rendering from these forces every rule's check,
      # so a bad rule fails the rebuild, not the first connection.
      rules = map (validateRule "${opt}.rules") vm.policy.rules;
      blocklist = map (validateBlocklistEntry "${opt}.blocklist") vm.policy.blocklist;
      # `VmPolicy`'s field order — rules, `[gateway]`, `[[models]]`,
      # blocklist — so the render is byte-compatible with what the Rust
      # side writes.
      body =
        lib.concatMapStrings renderRule rules
        + renderGateway "vms.${name}.gateway" vm.gateway rules
        + renderModels "vms.${name}.gateway.models" vm.gateway providerNames
        + lib.concatMapStrings renderBlocklistEntry blocklist;
    in
    builtins.seq (policyVersion body) (
      ''
        # sodabox egress policy for a VM declared in the host config (ADR-0022),
        # rendered from sodabox.vms.${name}.policy — deny-by-default (ADR-0006).
        # Read-only: a symlink into the host's store. Runtime policy edits
        # are not available for declared VMs yet; `nixos-rebuild switch`
        # swaps this file, and `soda policy push --vm ${name}` applies it
        # to a running VM.
      ''
      + "version = ${toString (policyVersion body)}\n"
      + body
    );

  # The per-VM option surface — the resources + guest subset (commit 1)
  # plus the base policy and the gateway (ADR-0022). autoStart is a later
  # commit; it is absent on purpose so that adding it is non-breaking.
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

      policy = lib.mkOption {
        type = lib.types.submodule policyOptions;
        default = { };
        description = ''
          The VM's egress policy (ADR-0006), rendered read-only as the
          base `policy.toml` next to the definition (ADR-0022) — the whole
          policy of a declared VM for now: the runtime editing verbs
          (`soda allow`, `policy edit`, TUI approvals, …) are refused with
          a pointer here, and user VMs keep their own editable
          `policy.toml`, unchanged. An empty policy is a declared
          deny-by-default, not a missing file.
        '';
      };

      gateway = lib.mkOption {
        type = lib.types.submodule gatewayOptions;
        default = { };
        description = ''
          The inference gateway (ADR-0020), rendered into the base
          policy: `enable` is what `soda gateway enable` writes for a
          user VM, and it needs a `service` rule for `inference` in
          policy.rules — without one the rebuild fails, because nothing
          could ever reach the gateway. `models` is the alias table —
          what `soda model add` writes for a user VM, with every
          `provider` cross-checked against sodabox.providers. The
          runtime gateway/model verbs stay refused for a declared VM
          (see policy).
        '';
      };
    };
  };

  # One `[[rules]]` entry (ADR-0006). The `kind` picks which fields the
  # rule carries, mirroring the CLI's rule vocabulary exactly; a field the
  # kind does not take fails the rebuild rather than being dropped.
  ruleOptions = {
    options = {
      kind = lib.mkOption {
        type = lib.types.enum [
          "ip"
          "domain"
          "resolve"
          "service"
        ];
        description = ''
          `ip` permits a static address/CIDR; `domain` also permits the
          name's resolution and its resolved IPs (ADR-0005); `resolve`
          permits the resolution alone (ADR-0021); `service` grants access
          to a service sodabox itself offers the guest (`inference`).
        '';
      };

      cidr = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "For `kind = \"ip\"`: the IPv4/IPv6 address or CIDR to permit.";
      };

      name = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          For `kind = \"domain\"`/`\"resolve\"`: the hostname. For
          `kind = \"service\"`: the service name (`inference`).
        '';
      };

      scope = lib.mkOption {
        type = lib.types.enum [
          "subdomains"
          "exact"
          "wildcard"
        ];
        default = "subdomains";
        description = "For `domain`/`resolve` rules: how much of the name's subtree the rule covers.";
      };

      ports = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          Optional port list in the CLI's vocabulary, e.g. `"443"` or
          `"8000-9000"`; unset means every port.
        '';
      };

      proto = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional protocol, `tcp` or `udp`; unset means both.";
      };
    };
  };

  # One `[[blocklist]]` entry (ADR-0021): what never gets asked about —
  # an entry only answers a request no rule covers, so an allow rule wins
  # over it. A domain entry's scope defaults to `exact`, unlike a rule's.
  blocklistEntryOptions = {
    options = {
      kind = lib.mkOption {
        type = lib.types.enum [
          "ip"
          "domain"
        ];
        description = "Match requests to a static address/CIDR (`ip`) or to a domain name (`domain`).";
      };

      cidr = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "For `kind = \"ip\"`: the IPv4/IPv6 address or CIDR to refuse.";
      };

      name = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "For `kind = \"domain\"`: the hostname to refuse.";
      };

      scope = lib.mkOption {
        type = lib.types.enum [
          "exact"
          "subdomains"
          "wildcard"
        ];
        default = "exact";
        description = "For `kind = \"domain\"`: how much of the name's subtree to refuse.";
      };

      ports = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional port list, as for a rule.";
      };

      proto = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "Optional protocol, `tcp` or `udp`.";
      };
    };
  };

  # The per-VM policy option (ADR-0006/0022): the allowlist and the
  # blocklist, in the same vocabulary `soda allow`/`block` write. The
  # gateway and its model aliases live in their own option (see
  # `gatewayOptions`) — the settings `soda gateway enable` and
  # `soda model add` would write for a user VM.
  policyOptions = {
    options = {
      rules = lib.mkOption {
        type = lib.types.listOf (lib.types.submodule ruleOptions);
        default = [ ];
        description = ''
          The allowlist (ADR-0006): what the guest may reach. Validated
          with the same parsers the proxy compiles rules with, so a rule
          the proxy would refuse fails the rebuild.
        '';
      };

      blocklist = lib.mkOption {
        type = lib.types.listOf (lib.types.submodule blocklistEntryOptions);
        default = [ ];
        description = ''
          The blocklist (ADR-0021): what is refused without asking. An
          entry only answers a request no rule covers, so an allow rule
          wins over it.
        '';
      };
    };
  };

  # The gateway option surface (ADR-0020/0022): the settings `GatewayConfig`
  # owns (`enable`, the VM-wide `quota`) plus the `[[models]]` alias table
  # `soda model add` writes for a user VM.
  gatewayOptions = {
    options = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = false;
        description = ''
          Switch the inference gateway on for this VM. Configuring it
          does not grant access — the guest also needs a `service` rule
          for `inference` in policy.rules, and without one the rebuild
          fails rather than rendering a gateway nothing can reach.
        '';
      };

      quota = lib.mkOption {
        type = lib.types.enum [
          "limited"
          "unlimited"
        ];
        default = "limited";
        description = ''
          The VM-wide quota mode: `unlimited` turns the quota off for
          every alias (`quota unlimited` for a user VM). It only means
          something with `enable` — the rebuild fails on a quota for a
          gateway that is off.
        '';
      };

      models = lib.mkOption {
        type = lib.types.listOf (lib.types.submodule modelOptions);
        default = [ ];
        description = ''
          The alias table (ADR-0020): what the guest sends as `model`, and
          which provider and upstream model it stands for. Rendered into
          the base policy's `[[models]]` — the aliases are also the
          allowlist of models, so a name without one is rejected. Each
          `provider` must be declared in sodabox.providers: a declared VM
          resolves its providers from the host config only, and the
          rebuild fails on one it could never resolve.
        '';
      };
    };
  };

  # One `[[models]]` entry — the `ModelAlias` subset the host config can
  # own (ADR-0020/0022): the alias the guest sends, the provider file that
  # says how to reach the upstream, the upstream model's name, and the
  # quota knobs `soda model add`/`quota unlimited` would write.
  modelOptions = {
    options = {
      alias = lib.mkOption {
        type = lib.types.str;
        description = ''
          The name the guest sends as `model`, e.g. foo:13b — matched
          exactly, so it must be printable without whitespace, and at
          most 128 bytes.
        '';
      };

      provider = lib.mkOption {
        type = lib.types.str;
        description = ''
          A provider declared in sodabox.providers — a declared VM
          resolves providers from the host config only (ADR-0022), so a
          name that exists only in the user's dir fails the rebuild
          instead of failing every request.
        '';
      };

      model = lib.mkOption {
        type = lib.types.nonEmptyStr;
        description = "The upstream model name sent to the provider.";
      };

      initialQuota = lib.mkOption {
        # Nix integers cap below u64::MAX, so every value this accepts
        # fits the field the gateway parses it into.
        type = lib.types.nullOr lib.types.ints.unsigned;
        default = null;
        description = ''
          The token balance written to the ledger when the alias is
          first used (`soda model add --initial-quota`; default 0).
        '';
      };

      quota = lib.mkOption {
        type = lib.types.nullOr (
          lib.types.enum [
            "limited"
            "unlimited"
          ]
        );
        default = null;
        description = ''
          `unlimited` stops metering this alias alone (`quota
          unlimited <alias>` for a user VM). `limited` is the default
          everywhere — and a no-op here, since the VM-wide mode can only
          be turned off per alias — so the rebuild fails on it instead
          of rendering a setting that does nothing.
        '';
      };
    };
  };

  # The per-provider option surface — the `ProviderSpec` subset the host
  # config can own (ADR-0022): the *how* (endpoint, API kind, credential
  # reference). `auth` is `command` or `env` — there is deliberately no
  # option for a literal key, so nothing tempts a credential into the
  # store or the host config.
  authOptions = {
    options = {
      header = lib.mkOption {
        type = lib.types.str;
        default = "authorization";
        description = ''
          The header that carries the credential. The default is the
          `authorization` header (with the `Bearer` scheme); set e.g.
          `"x-api-key"` for a provider that wants its own.
        '';
      };

      scheme = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          The prefix written before the credential, e.g. `"Bearer"`.
          The default is `Bearer` for the `authorization` header and none
          for any other; set `""` explicitly for none on the
          `authorization` header.
        '';
      };

      command = lib.mkOption {
        type = lib.types.nullOr (lib.types.listOf lib.types.str);
        default = null;
        description = ''
          A command whose trimmed stdout is the credential, e.g.
          `[ "pass" "show" "llm/mistral" ]`. It runs as the VM's
          unprivileged user when the gateway first needs the credential;
          sodabox stores no secret itself.
        '';
      };

      env = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = ''
          An environment variable of the supervisor that holds the
          credential.
        '';
      };
    };
  };

  providerOptions = {
    options = {
      api = lib.mkOption {
        type = lib.types.enum [
          "openai"
          "mistral"
          "ollama"
        ];
        description = ''
          The API the provider speaks upstream: `openai`
          (OpenAI-compatible Chat Completions — OpenAI, OpenRouter, vLLM,
          Ollama's /v1; baseUrl ends in the version path, e.g. `…/v1`),
          `mistral` (Chat Completions with Mistral's own usage reporting),
          or `ollama` (the native API; baseUrl is the server root).
        '';
      };

      baseUrl = lib.mkOption {
        type = lib.types.str;
        description = "The provider's endpoint, starting with `http://` or `https://`.";
      };

      description = lib.mkOption {
        type = lib.types.nullOr lib.types.str;
        default = null;
        description = "A human-readable note, rendered into the provider file.";
      };

      auth = lib.mkOption {
        type = lib.types.nullOr (lib.types.submodule authOptions);
        default = null;
        description = ''
          How the gateway authenticates to the provider — a credential
          reference (`command` or `env`, exactly one), never a literal
          key. Leave unset for providers that need no auth (e.g. a local
          Ollama).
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

    providers = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule providerOptions);
      default = { };
      description = ''
        Host-wide inference providers (ADR-0020), declared in the host
        configuration (ADR-0022) and rendered read-only under
        /etc/sodabox/providers/. A VM declared here (sodabox.vms)
        resolves its model aliases' providers from there — for now it
        does not fall back to the user's own providers dir — while user
        VMs keep using only their own dir (unchanged). `soda provider ls`
        marks each row host/user.
      '';
    };
  };

  config = lib.mkIf (cfg.vms != { } || cfg.providers != { }) {
    environment.etc = lib.mkMerge (
      lib.mapAttrsToList (name: vm: renderVm name vm (lib.attrNames cfg.providers)) cfg.vms
      ++ lib.mapAttrsToList renderProvider cfg.providers
    );
  };
}
