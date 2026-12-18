# Render-only NixOS test for the host module (ADR-0022, chunk 8): a plain
# VM — no nested KVM, no guest build, so it runs on every system — declares
# VMs through the module and asserts what was rendered under /etc/sodabox:
#
#   - exactly the three files per VM exist — definition.toml,
#     guest/configuration.nix, guest/nixpkgs — and nothing else: commit 1
#     renders no policy.toml (nothing reads a base yet; rendering one would
#     be silent drift) and no providers/;
#   - definition.toml is byte-compatible with the CLI's file contract:
#     crates/common/src/definition.rs pins the Rust side of the same bytes,
#     so two independent renderers have to keep agreeing. One VM exercises
#     the ADR-0022 example's full surface, one exercises the defaults
#     (including the omitted homeDisk), and one exercises `B`/`iB`-suffixed
#     sizes: `storage::parse_size` accepts them, so the module's validation
#     must too (both unit-stripping branches), rendered as-is;
#   - the generated configuration.nix carries the hostname (from the VM
#     name), the packages as store paths and the extraConfig — and nothing
#     for a VM that sets none of those;
#   - every file is a symlink into the store — read-only by construction,
#     GC-rooted by the host config — and the default nixpkgs pin is the
#     host's own source.
#
# The module is imported by path the way a non-flake host does (the
# tarball), and evaluated standalone below to pin the option surface to
# commit 1's: the deferred options (policy, gateway, providers, autoStart)
# must not exist yet — adding them in later commits is non-breaking.
#
# Run: nix build .#checks.x86_64-linux.module-render
{ nixpkgs }:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  module = import ../nixos-module.nix;

  # The module on its own, the way a non-flake host imports it. Doubles as
  # the option-surface pin: getSubOptions lists what sodabox.vms.<name>
  # actually declares.
  moduleEval = import "${nixpkgs}/nixos/lib/eval-config.nix" {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [ module ];
  };
  vmOptionNames = builtins.attrNames (moduleEval.options.sodabox.vms.type.getSubOptions [ ]);

  surfaceAssertions =
    let
      # Later commits (ADR-0022): base ∪ overlay policy, gateway, providers,
      # autoStart units. Their options must not exist yet.
      deferred = [
        "policy"
        "gateway"
        "autoStart"
      ];
      # The resources + guest subset this commit renders.
      commit1 = [
        "user"
        "cpus"
        "mem"
        "disk"
        "homeDisk"
        "persist"
        "nixpkgs"
        "packages"
        "extraConfig"
      ];
    in
    [
      {
        assertion = builtins.all (o: !builtins.elem o vmOptionNames) deferred;
        message = "sodabox.vms.<name> exposes a deferred option — commit 1 renders resources + guest inputs only (ADR-0022): ${toString vmOptionNames}";
      }
      {
        assertion = builtins.all (o: builtins.elem o vmOptionNames) commit1;
        message = "sodabox.vms.<name> lost a commit-1 option: ${toString vmOptionNames}";
      }
      {
        assertion = !(moduleEval.options.sodabox ? providers);
        message = "sodabox.providers must not exist yet — providers are a later commit (ADR-0022)";
      }
    ];
in
{
  name = "sodabox-module-render";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ module ];

      sodabox.vms = {
        # The ADR-0022 example VM: the full option surface.
        agent = {
          user = "alice";
          cpus = 12;
          mem = "4G";
          disk = "8G";
          homeDisk = "1G";
          persist = "home";
          packages = [ pkgs.hello ];
          extraConfig = {
            programs.git.enable = true;
          };
        };
        # Everything but the required user is default.
        beta.user = "bob";
        # `B`/`iB`-suffixed sizes, as `storage::parse_size` writes and reads
        # them: the module's validation must strip the suffix exactly like
        # the CLI does, and the definition carries the sizes as-is.
        gamma = {
          user = "carol";
          mem = "2048MB";
          disk = "8GiB";
          homeDisk = "512MiB";
        };
      };
    };

  # Forced while the test builds, before the VM ever boots: the option
  # surface is pinned at eval time, not by poking at the booted system.
  testScript =
    lib.throwIf (lib.any (a: !a.assertion) surfaceAssertions)
      "sodabox module-render: ${(lib.findFirst (a: !a.assertion) null surfaceAssertions).message}"
      ''
        machine.wait_for_unit("multi-user.target")

        with subtest("the definitions root holds exactly the rendered files"):
            listing = machine.succeed("find /etc/sodabox | sort")
            expected = "\n".join([
                "/etc/sodabox",
                "/etc/sodabox/vms",
                "/etc/sodabox/vms/agent",
                "/etc/sodabox/vms/agent/definition.toml",
                "/etc/sodabox/vms/agent/guest",
                "/etc/sodabox/vms/agent/guest/configuration.nix",
                "/etc/sodabox/vms/agent/guest/nixpkgs",
                "/etc/sodabox/vms/beta",
                "/etc/sodabox/vms/beta/definition.toml",
                "/etc/sodabox/vms/beta/guest",
                "/etc/sodabox/vms/beta/guest/configuration.nix",
                "/etc/sodabox/vms/beta/guest/nixpkgs",
                "/etc/sodabox/vms/gamma",
                "/etc/sodabox/vms/gamma/definition.toml",
                "/etc/sodabox/vms/gamma/guest",
                "/etc/sodabox/vms/gamma/guest/configuration.nix",
                "/etc/sodabox/vms/gamma/guest/nixpkgs",
            ]) + "\n"
            assert listing == expected, listing

        with subtest("definition.toml is byte-compatible with the CLI contract"):
            # The Rust side of the same contract:
            # crates/common/src/definition.rs, roundtrip_pins_the_file_contract.
            expected_agent = (
                'name = "agent"\n'
                'user = "alice"\n'
                'cpus = 12\n'
                'mem = "4G"\n'
                'disk = "8G"\n'
                'homeDisk = "1G"\n'
                'persist = "home"\n'
            )
            assert machine.succeed(
                "cat /etc/sodabox/vms/agent/definition.toml") == expected_agent
            # Defaults render as `create` would record them; an unset homeDisk
            # is omitted, not defaulted in the file.
            expected_beta = (
                'name = "beta"\n'
                'user = "bob"\n'
                'cpus = 2\n'
                'mem = "2048M"\n'
                'disk = "8G"\n'
                'persist = "full"\n'
            )
            assert machine.succeed(
                "cat /etc/sodabox/vms/beta/definition.toml") == expected_beta
            # B/iB-suffixed sizes pass the module's validation and render
            # as-is — the very strings `storage::parse_size` accepts on the
            # CLI side of the contract (crates/common/src/storage.rs pins
            # `8GB`/`8GiB` == `8G`).
            expected_gamma = (
                'name = "gamma"\n'
                'user = "carol"\n'
                'cpus = 2\n'
                'mem = "2048MB"\n'
                'disk = "8GiB"\n'
                'homeDisk = "512MiB"\n'
                'persist = "full"\n'
            )
            assert machine.succeed(
                "cat /etc/sodabox/vms/gamma/definition.toml") == expected_gamma

        with subtest("the guest configuration is generated from the definition"):
            conf = machine.succeed("cat /etc/sodabox/vms/agent/guest/configuration.nix")
            assert conf.startswith(
                "# Generated by the sodabox NixOS module"), conf
            assert 'networking.hostName = "agent";' in conf, conf
            assert "programs.git.enable = true;" in conf, conf
            assert "environment.systemPackages = [" in conf, conf
            # The package renders as a store path — and that path is really in
            # the host closure, i.e. GC-rooted by the host config.
            pkg_lines = [
                l for l in conf.splitlines()
                if l.lstrip().startswith("/nix/store/")
            ]
            assert len(pkg_lines) == 1, conf
            assert "-hello-" in pkg_lines[0], conf
            machine.succeed("test -e {}".format(pkg_lines[0].strip()))
            # A VM without packages or extraConfig gets just the owned keys.
            conf = machine.succeed("cat /etc/sodabox/vms/beta/guest/configuration.nix")
            assert 'networking.hostName = "beta";' in conf, conf
            assert "environment.systemPackages = [ ];" in conf, conf
            assert "programs.git" not in conf, conf

        with subtest("everything is a symlink into the store"):
            # /etc/<path> → /etc/static/<path> → the store (NixOS's classic
            # indirection), so resolve the whole chain.
            for vm in ["agent", "beta", "gamma"]:
                for f in ["definition.toml", "guest/configuration.nix"]:
                    target = machine.succeed(
                        "readlink -f /etc/sodabox/vms/{}/{}".format(vm, f)).strip()
                    assert target.startswith("/nix/store/"), (vm, f, target)
            for vm in ["agent", "beta", "gamma"]:
                pin = machine.succeed(
                    "readlink -f /etc/sodabox/vms/{}/guest/nixpkgs".format(vm)).strip()
                assert pin.startswith("/nix/store/"), (vm, pin)
            # The default pin is the host's own nixpkgs source (ADR-0022).
            assert machine.succeed(
                "readlink -f /etc/sodabox/vms/beta/guest/nixpkgs").strip() == "${nixpkgs.outPath}"
      '';
}
