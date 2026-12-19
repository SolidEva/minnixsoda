# Render-only NixOS test for the host module (ADR-0022, chunk 8): a plain
# VM — no nested KVM, no guest build, so it runs on every system — declares
# VMs and providers through the module and asserts what was rendered under
# /etc/sodabox:
#
#   - exactly the three files per VM exist — definition.toml,
#     guest/configuration.nix, guest/nixpkgs — and the one file per
#     provider, providers/<name>.toml — and nothing else: no policy.toml
#     is rendered (nothing reads a base yet; rendering one would be silent
#     drift);
#   - definition.toml is byte-compatible with the CLI's file contract:
#     crates/common/src/definition.rs pins the Rust side of the same bytes,
#     so two independent renderers have to keep agreeing. One VM exercises
#     the ADR-0022 example's full surface, one exercises the defaults
#     (including the omitted homeDisk), and one exercises `B`/`iB`-suffixed
#     sizes: `storage::parse_size` accepts them, so the module's validation
#     must too (both unit-stripping branches), rendered as-is;
#   - providers/<name>.toml is byte-compatible with `ProviderSpec`
#     (crates/common/src/provider.rs, whose test pins the same bytes from
#     the Rust side): the `[auth]` section form, `None`s and the default
#     header omitted. Three providers cover the surface — command auth,
#     env auth with a custom header, and no auth — and the negative cases
#     in the let block prove the module rejects at *eval* what
#     `Provider::parse` rejects at load, so a bad host config fails the
#     rebuild, never a first request;
#   - the generated configuration.nix carries the hostname (from the VM
#     name), the packages as store paths and the extraConfig — and nothing
#     for a VM that sets none of those;
#   - every file is a symlink into the store — read-only by construction,
#     GC-rooted by the host config — and the default nixpkgs pin is the
#     host's own source.
#
# The module is imported by path the way a non-flake host does (the
# tarball), and evaluated standalone below to pin the option surface: the
# per-VM deferred options (policy, gateway, autoStart) must not exist yet
# — adding them in later commits is non-breaking — and sodabox.providers
# exposes exactly the provider options this commit renders.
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
  # the option-surface pin: getSubOptions lists what sodabox.vms.<name> and
  # sodabox.providers.<name> actually declare.
  moduleEval = import "${nixpkgs}/nixos/lib/eval-config.nix" {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [ module ];
  };
  vmOptionNames = builtins.attrNames (moduleEval.options.sodabox.vms.type.getSubOptions [ ]);
  # `_module` is the submodule machinery's own entry, not an option.
  providerOptionNames = builtins.filter (o: o != "_module") (
    builtins.attrNames (moduleEval.options.sodabox.providers.type.getSubOptions [ ])
  );

  surfaceAssertions =
    let
      # Later commits (ADR-0022): base ∪ overlay policy, gateway, autoStart
      # units. Their per-VM options must not exist yet.
      deferred = [
        "policy"
        "gateway"
        "autoStart"
      ];
      # The resources + guest subset commit 1 renders.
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
      # The provider surface this commit renders (ADR-0022).
      commit2 = [
        "api"
        "auth"
        "baseUrl"
        "description"
      ];
    in
    [
      {
        assertion = builtins.all (o: !builtins.elem o vmOptionNames) deferred;
        message = "sodabox.vms.<name> exposes a deferred option — base policy/gateway/autoStart are later commits (ADR-0022): ${toString vmOptionNames}";
      }
      {
        assertion = builtins.all (o: builtins.elem o vmOptionNames) commit1;
        message = "sodabox.vms.<name> lost a commit-1 option: ${toString vmOptionNames}";
      }
      {
        assertion = moduleEval.options.sodabox ? providers;
        message = "sodabox.providers is missing — this commit renders host-declared providers (ADR-0022)";
      }
      {
        assertion =
          builtins.all (o: builtins.elem o providerOptionNames) commit2
          && builtins.all (o: builtins.elem o commit2) providerOptionNames;
        message = "sodabox.providers.<name> must expose exactly ${toString commit2}: ${toString providerOptionNames}";
      }
    ];

  # Providers that must fail evaluation, each with the error it must fail
  # with — the same rules `Provider::parse` applies (crates/common/src/
  # provider.rs), checked at rebuild so a bad host config never reaches a
  # first request. Forcing the rendered file is the same force a rebuild
  # does; tryEval catches the throw.
  badProviders = [
    {
      name = "not-url";
      def = {
        api = "openai";
        baseUrl = "file:///x";
      };
      why = "baseUrl must start with http:// or https://";
    }
    {
      name = "both-sources";
      def = {
        api = "openai";
        baseUrl = "https://x.test";
        auth.command = [
          "pass"
          "show"
          "llm/x"
        ];
        auth.env = "KEY";
      };
      why = "auth needs exactly one of `command` or `env`";
    }
    {
      name = "no-source";
      def = {
        api = "openai";
        baseUrl = "https://x.test";
        auth.header = "x-api-key";
      };
      why = "auth needs exactly one of `command` or `env`";
    }
    {
      name = "bad-header";
      def = {
        api = "openai";
        baseUrl = "https://x.test";
        auth = {
          header = "a b";
          env = "KEY";
        };
      };
      why = "invalid auth header name";
    }
    {
      name = "Bad_Name";
      def = {
        api = "openai";
        baseUrl = "https://x.test";
      };
      why = "not a valid provider name";
    }
  ];
  badRenders = map (
    bad:
    let
      eval = import "${nixpkgs}/nixos/lib/eval-config.nix" {
        system = pkgs.stdenv.hostPlatform.system;
        modules = [
          module
          { sodabox.providers.${bad.name} = bad.def; }
        ];
      };
    in
    {
      inherit (bad) name why;
      ok = builtins.tryEval eval.config.environment.etc."sodabox/providers/${bad.name}.toml".source;
    }
  ) badProviders;
  badAssertions = map (bad: {
    assertion = !bad.ok.success;
    message = "sodabox.providers.${bad.name} must fail the rebuild (${bad.why})";
  }) badRenders;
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

      # Host-declared providers (ADR-0022): the full surface, an env
      # credential with a custom header, and the minimal no-auth shape.
      sodabox.providers = {
        mistral = {
          description = "Mistral La Plateforme";
          api = "mistral";
          baseUrl = "https://api.mistral.ai/v1";
          auth.command = [
            "pass"
            "show"
            "llm/mistral"
          ];
        };
        vector = {
          api = "openai";
          baseUrl = "https://vector.example/v1";
          auth = {
            header = "x-api-key";
            env = "VECTOR_KEY";
          };
        };
        local = {
          api = "ollama";
          baseUrl = "http://127.0.0.1:11434";
        };
      };
    };

  # Forced while the test builds, before the VM ever boots: the option
  # surface is pinned at eval time, not by poking at the booted system.
  testScript =
    lib.throwIf (lib.any (a: !a.assertion) (surfaceAssertions ++ badAssertions))
      "sodabox module-render: ${
        (lib.findFirst (a: !a.assertion) null (surfaceAssertions ++ badAssertions)).message
      }"
      ''
        machine.wait_for_unit("multi-user.target")

        with subtest("the definitions root holds exactly the rendered files"):
            listing = machine.succeed("find /etc/sodabox | sort")
            expected = "\n".join([
                "/etc/sodabox",
                "/etc/sodabox/providers",
                "/etc/sodabox/providers/local.toml",
                "/etc/sodabox/providers/mistral.toml",
                "/etc/sodabox/providers/vector.toml",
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

        with subtest("provider files are byte-compatible with ProviderSpec"):
            # The Rust side of the same contract:
            # crates/common/src/provider.rs, parses_the_module_rendered_shape.
            # `None`s and the default header are omitted — they parse back
            # to the same values — and auth renders as an `[auth]` section in
            # the struct's field order.
            expected_mistral = (
                'description = "Mistral La Plateforme"\n'
                'api = "mistral"\n'
                'base_url = "https://api.mistral.ai/v1"\n'
                '\n'
                '[auth]\n'
                'command = ["pass", "show", "llm/mistral"]\n'
            )
            assert machine.succeed(
                "cat /etc/sodabox/providers/mistral.toml") == expected_mistral
            expected_vector = (
                'api = "openai"\n'
                'base_url = "https://vector.example/v1"\n'
                '\n'
                '[auth]\n'
                'header = "x-api-key"\n'
                'env = "VECTOR_KEY"\n'
            )
            assert machine.succeed(
                "cat /etc/sodabox/providers/vector.toml") == expected_vector
            # The minimal shape: no auth section at all.
            expected_local = (
                'api = "ollama"\n'
                'base_url = "http://127.0.0.1:11434"\n'
            )
            assert machine.succeed(
                "cat /etc/sodabox/providers/local.toml") == expected_local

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
            for p in ["local", "mistral", "vector"]:
                target = machine.succeed(
                    "readlink -f /etc/sodabox/providers/{}.toml".format(p)).strip()
                assert target.startswith("/nix/store/"), (p, target)
            # The default pin is the host's own nixpkgs source (ADR-0022).
            assert machine.succeed(
                "readlink -f /etc/sodabox/vms/beta/guest/nixpkgs").strip() == "${nixpkgs.outPath}"
      '';
}
