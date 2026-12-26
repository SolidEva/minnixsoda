# Render-only NixOS test for the host module (ADR-0022, chunk 8): a plain
# VM — no nested KVM, no guest build, so it runs on every system — declares
# VMs and providers through the module and asserts what was rendered under
# /etc/minnixsoda:
#
#   - exactly the four files per VM exist — definition.toml, policy.toml,
#     guest/configuration.nix, guest/nixpkgs — and the one file per
#     provider, providers/<name>.toml — and nothing else: the gateway
#     and model-alias parts of a policy render from
#     minnixsoda.vms.<name>.gateway (ADR-0020/0022);
#   - definition.toml is byte-compatible with the CLI's file contract:
#     crates/common/src/definition.rs pins the Rust side of the same bytes,
#     so two independent renderers have to keep agreeing. One VM exercises
#     the ADR-0022 example's full surface, one exercises the defaults
#     (homeDisk at its never-null 1G default), and one exercises `B`/`iB`-suffixed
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
#   - policy.toml is byte-compatible with `VmPolicy` (crates/common/src/
#     policy.rs, whose test pins the same bytes from the Rust side): the
#     provenance header, a content-derived `version`, `[[rules]]` tables
#     with `kind` first, then `[[blocklist]]`. One VM exercises every rule
#     kind and both blocklist kinds, one exercises the declared
#     deny-by-default (an unset policy is an empty file, not a missing
#     one) — and the negative cases prove the module rejects at *eval*
#     what `Rule::validate`/`BlocklistEntry::validate` and the allowlist
#     parsers reject at load;
#   - the generated configuration.nix carries the hostname (from the VM
#     name), the packages as store paths and the extraConfig — and nothing
#     for a VM that sets none of those;
#   - every file is a symlink into the store — read-only by construction,
#     GC-rooted by the host config — and the default nixpkgs pin is the
#     host's own source.
#
# The module is imported by path the way a non-flake host does (the
# tarball), and evaluated standalone below to pin the option surface: the
# per-VM deferred options (gateway, autoStart) must not exist yet — adding
# them in later commits is non-breaking — and minnixsoda.providers exposes
# exactly the provider options this commit renders.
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
  # the option-surface pin: getSubOptions lists what minnixsoda.vms.<name> and
  # minnixsoda.providers.<name> actually declare.
  moduleEval = import "${nixpkgs}/nixos/lib/eval-config.nix" {
    system = pkgs.stdenv.hostPlatform.system;
    modules = [ module ];
  };
  vmOptionNames = builtins.attrNames (moduleEval.options.minnixsoda.vms.type.getSubOptions [ ]);
  # `_module` is the submodule machinery's own entry, not an option.
  providerOptionNames = builtins.filter (o: o != "_module") (
    builtins.attrNames (moduleEval.options.minnixsoda.providers.type.getSubOptions [ ])
  );
  # The gateway submodule's own surface, the same way.
  gatewayOptionNames = builtins.filter (o: o != "_module") (
    builtins.attrNames (
      (moduleEval.options.minnixsoda.vms.type.getSubOptions [ ]).gateway.type.getSubOptions [ ]
    )
  );
  # The policy submodule's own surface, the same way — this commit adds
  # `allowRuntimeOverlays` to it (ADR-0022's base ∪ overlay).
  policyOptionNames = builtins.filter (o: o != "_module") (
    builtins.attrNames (
      (moduleEval.options.minnixsoda.vms.type.getSubOptions [ ]).policy.type.getSubOptions [ ]
    )
  );

  surfaceAssertions =
    let
      # Later commits (ADR-0022): the model-alias table and autoStart
      # units. Their per-VM options must not exist yet.
      deferred = [
        "autoStart"
      ];
      # The resources + guest subset commit 1 renders.
      commit1 = [
        "cpus"
        "mem"
        "disk"
        "homeDisk"
        "persist"
        "nixpkgs"
        "packages"
        "extraConfig"
      ];
      # The base-policy surface this commit renders (ADR-0022).
      commit2 = [
        "policy"
      ];
      # The provider surface this commit renders (ADR-0022).
      commit3 = [
        "api"
        "auth"
        "baseUrl"
        "description"
      ];
      # The gateway surface this commit renders (ADR-0020/0022).
      commit4 = [
        "gateway"
      ];
    in
    [
      {
        assertion = builtins.all (o: !builtins.elem o vmOptionNames) deferred;
        message = "minnixsoda.vms.<name> exposes a deferred option — gateway/autoStart are later commits (ADR-0022): ${toString vmOptionNames}";
      }
      {
        # `user` is gone: a declared VM is host-wide (ADR-0022) — no
        # per-user filtering, so no per-user option.
        assertion = !builtins.elem "user" vmOptionNames;
        message = "minnixsoda.vms.<name> still exposes the removed user option: ${toString vmOptionNames}";
      }
      {
        assertion = builtins.all (o: builtins.elem o vmOptionNames) commit1;
        message = "minnixsoda.vms.<name> lost a commit-1 option: ${toString vmOptionNames}";
      }
      {
        assertion = builtins.all (o: builtins.elem o vmOptionNames) commit2;
        message = "minnixsoda.vms.<name> lost its policy option: ${toString vmOptionNames}";
      }
      {
        # The policy surface this commit renders (ADR-0022): the base
        # rules/blocklist/profiles, plus the overlay switch.
        assertion =
          policyOptionNames == [
            "allowRuntimeOverlays"
            "blocklist"
            "profiles"
            "rules"
          ];
        message = "minnixsoda.vms.<name>.policy must expose exactly allowRuntimeOverlays+blocklist+profiles+rules: ${toString policyOptionNames}";
      }
      {
        assertion = builtins.all (o: builtins.elem o vmOptionNames) commit4;
        message = "minnixsoda.vms.<name> lost its gateway option: ${toString vmOptionNames}";
      }
      {
        # `autoStart` is the remaining later commit; the gateway surface is
        # the settings half of `[gateway]` plus the alias table.
        assertion =
          gatewayOptionNames == [
            "enable"
            "models"
            "quota"
          ];
        message = "minnixsoda.vms.<name>.gateway must expose exactly enable+quota+models (autoStart is a later commit): ${toString gatewayOptionNames}";
      }
      {
        assertion = moduleEval.options.minnixsoda ? providers;
        message = "minnixsoda.providers is missing — this commit renders host-declared providers (ADR-0022)";
      }
      {
        assertion =
          builtins.all (o: builtins.elem o providerOptionNames) commit3
          && builtins.all (o: builtins.elem o commit3) providerOptionNames;
        message = "minnixsoda.providers.<name> must expose exactly ${toString commit3}: ${toString providerOptionNames}";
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
          { minnixsoda.providers.${bad.name} = bad.def; }
        ];
      };
    in
    {
      inherit (bad) name why;
      ok = builtins.tryEval eval.config.environment.etc."minnixsoda/providers/${bad.name}.toml".source;
    }
  ) badProviders;

  # Policies that must fail evaluation, each with the error it must fail
  # with — the same rules `Rule::validate`, `BlocklistEntry::validate` and
  # the allowlist parsers apply (crates/common/src/policy.rs, allowlist.rs),
  # checked at rebuild so a bad host config never reaches a first
  # connection. Same tryEval-on-the-rendered-file pattern as the providers.
  badPolicies = [
    {
      why = "looks like a URL, not a hostname";
      rules = [
        {
          kind = "domain";
          name = "https://x.example";
        }
      ];
    }
    {
      why = "malformed label";
      rules = [
        {
          kind = "domain";
          name = "a..b";
        }
      ];
    }
    {
      why = "bad IP";
      rules = [
        {
          kind = "ip";
          cidr = "999.1.1.1";
        }
      ];
    }
    {
      why = "prefix /40 too large";
      rules = [
        {
          kind = "ip";
          cidr = "10.0.0.0/40";
        }
      ];
    }
    {
      why = "two :: compressions";
      rules = [
        {
          kind = "ip";
          cidr = "1::2::3";
        }
      ];
    }
    {
      why = "inverted port range";
      rules = [
        {
          kind = "ip";
          cidr = "1.2.3.4";
          ports = "500-100";
        }
      ];
    }
    {
      why = "unknown proto";
      rules = [
        {
          kind = "ip";
          cidr = "1.2.3.4";
          proto = "sctp";
        }
      ];
    }
    {
      why = "empty port list";
      rules = [
        {
          kind = "ip";
          cidr = "1.2.3.4";
          ports = "  ";
        }
      ];
    }
    {
      why = "unknown service";
      rules = [
        {
          kind = "service";
          name = "ollama";
        }
      ];
    }
    {
      why = "kind 'domain' takes no cidr";
      rules = [
        {
          kind = "domain";
          name = "a.example";
          cidr = "1.2.3.4";
        }
      ];
    }
    {
      why = "kind 'ip' requires cidr";
      rules = [ { kind = "ip"; } ];
    }
    {
      why = "a blocklist entry's domain is a URL";
      rules = [ ];
      blocklist = [
        {
          kind = "domain";
          name = "https://x.example";
        }
      ];
    }
  ];
  # Dead gateway shapes (ADR-0020/0022): the rebuild fails on them
  # instead of rendering a gateway that can never serve. An enabled
  # gateway is not one — it renders the `service` rule for `inference`
  # itself (see gwd below).
  badGateways = [
    {
      why = "a quota for a gateway that is off";
      gateway.quota = "unlimited";
      rules = [
        {
          kind = "service";
          name = "inference";
        }
      ];
    }
    {
      why = "unknown quota mode";
      gateway = {
        enable = true;
        quota = "bogus";
      };
      rules = [
        {
          kind = "service";
          name = "inference";
        }
      ];
    }
    {
      why = "enable is not a boolean";
      gateway.enable = "yes";
      rules = [
        {
          kind = "service";
          name = "inference";
        }
      ];
    }
  ];
  # Dead or invalid model shapes (ADR-0020/0022): the rebuild fails on
  # them instead of rendering aliases the gateway would refuse at load
  # — or that could never resolve a provider.
  badModels = [
    {
      why = "a model whose provider is not declared in minnixsoda.providers";
      gateway.enable = true;
      gateway.models = [
        {
          alias = "big";
          provider = "missing";
          model = "mistral-large-latest";
        }
      ];
    }
    {
      why = "models while the gateway is off";
      gateway.enable = false;
      gateway.models = [
        {
          alias = "big";
          provider = "ok";
          model = "mistral-large-latest";
        }
      ];
    }
    {
      why = "the same alias twice";
      gateway.enable = true;
      gateway.models = [
        {
          alias = "big";
          provider = "ok";
          model = "mistral-large-latest";
        }
        {
          alias = "big";
          provider = "ok";
          model = "mistral-small-latest";
        }
      ];
    }
    {
      why = "an alias with whitespace";
      gateway.enable = true;
      gateway.models = [
        {
          alias = "a b";
          provider = "ok";
          model = "mistral-large-latest";
        }
      ];
    }
    {
      why = "an alias with a control character";
      gateway.enable = true;
      gateway.models = [
        {
          alias = "a\nb";
          provider = "ok";
          model = "mistral-large-latest";
        }
      ];
    }
    {
      why = "a provider name outside the profile-name vocabulary";
      gateway.enable = true;
      gateway.models = [
        {
          alias = "big";
          provider = "Not-Ok";
          model = "mistral-large-latest";
        }
      ];
    }
    {
      why = "an upstream model name with a control character";
      gateway.enable = true;
      gateway.models = [
        {
          alias = "big";
          provider = "ok";
          model = "mistral\tlarge";
        }
      ];
    }
    {
      why = "a per-alias quota of limited, the default and a no-op";
      gateway.enable = true;
      gateway.models = [
        {
          alias = "big";
          provider = "ok";
          model = "mistral-large-latest";
          quota = "limited";
        }
      ];
    }
  ];
  badPolicyRenders = map (
    bad:
    let
      eval = import "${nixpkgs}/nixos/lib/eval-config.nix" {
        system = pkgs.stdenv.hostPlatform.system;
        modules = [
          module
          {
            minnixsoda.vms.bad = {
              policy = {
                inherit (bad) rules;
                blocklist = bad.blocklist or [ ];
              };
            };
          }
        ];
      };
    in
    {
      inherit (bad) why;
      ok = builtins.tryEval eval.config.environment.etc."minnixsoda/vms/bad/policy.toml".source;
    }
  ) badPolicies;
  badGatewayRenders = map (
    bad:
    let
      eval = import "${nixpkgs}/nixos/lib/eval-config.nix" {
        system = pkgs.stdenv.hostPlatform.system;
        modules = [
          module
          {
            minnixsoda.vms.bad = {
              gateway = bad.gateway;
              policy.rules = bad.rules;
            };
          }
        ];
      };
    in
    {
      inherit (bad) why;
      ok = builtins.tryEval eval.config.environment.etc."minnixsoda/vms/bad/policy.toml".source;
    }
  ) badGateways;
  # The model negatives need a provider the membership check accepts —
  # `ok` is declared, each case's models reference it (or don't).
  badModelRenders = map (
    bad:
    let
      eval = import "${nixpkgs}/nixos/lib/eval-config.nix" {
        system = pkgs.stdenv.hostPlatform.system;
        modules = [
          module
          {
            minnixsoda.providers.ok = {
              api = "ollama";
              baseUrl = "http://127.0.0.1:11434";
            };
            minnixsoda.vms.bad = {
              inherit (bad) gateway;
              policy.rules = [
                {
                  kind = "service";
                  name = "inference";
                }
              ];
            };
          }
        ];
      };
    in
    {
      inherit (bad) why;
      ok = builtins.tryEval eval.config.environment.etc."minnixsoda/vms/bad/policy.toml".source;
    }
  ) badModels;
  badAssertions =
    (map (bad: {
      assertion = !bad.ok.success;
      message = "minnixsoda.providers.${bad.name} must fail the rebuild (${bad.why})";
    }) badRenders)
    ++ (map (bad: {
      assertion = !bad.ok.success;
      message = "minnixsoda.vms.bad.policy must fail the rebuild (${bad.why})";
    }) badPolicyRenders)
    ++ (map (bad: {
      assertion = !bad.ok.success;
      message = "minnixsoda.vms.bad.gateway must fail the rebuild (${bad.why})";
    }) badGatewayRenders)
    ++ (map (bad: {
      assertion = !bad.ok.success;
      message = "minnixsoda.vms.bad.gateway.models must fail the rebuild (${bad.why})";
    }) badModelRenders);
in
{
  name = "minnixsoda-module-render";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ module ];

      minnixsoda.vms = {
        # The ADR-0022 example VM: the full option surface.
        agent = {
          cpus = 12;
          mem = "4G";
          disk = "8G";
          homeDisk = "1G";
          persist = "home";
          packages = [ pkgs.hello ];
          extraConfig = {
            programs.git.enable = true;
          };
          # The ADR-0022 example's gateway half: `enable` on while the
          # `service` rule is also declared in policy.rules below — the
          # declared rule wins and no duplicate is rendered (the byte-exact
          # body carries exactly one).
          gateway.enable = true;
          # The full policy surface: one rule of every kind, both blocklist
          # kinds (ADR-0006/0021).
          policy = {
            rules = [
              {
                kind = "ip";
                cidr = "10.0.2.99";
                ports = "8099";
                proto = "tcp";
              }
              {
                kind = "domain";
                name = "api.anthropic.com";
                scope = "exact";
                ports = "443";
                proto = "tcp";
              }
              {
                kind = "resolve";
                name = "example.org";
              }
              {
                kind = "service";
                name = "inference";
              }
            ];
            blocklist = [
              {
                kind = "ip";
                cidr = "10.0.2.99";
                ports = "8098";
              }
              {
                kind = "domain";
                name = "telemetry.example";
                scope = "subdomains";
              }
            ];
          };
        };
        # Everything is default.
        beta = { };
        # The gateway surface (ADR-0020/0022): `enable` + the VM-wide
        # `quota`, rendered into `[gateway]` — and the `service` rule the
        # guest needs to reach it, rendered by `enable` itself:
        # policy.rules declares none here — and the `[[models]]` alias
        # table, with every field `ModelAlias` owns.
        gwd = {
          gateway = {
            enable = true;
            quota = "unlimited";
            models = [
              {
                alias = "big";
                provider = "mistral";
                model = "mistral-large-latest";
                initialQuota = 1000000;
              }
              {
                alias = "raw";
                provider = "local";
                model = "llama3.2";
                quota = "unlimited";
              }
            ];
          };
        };
        # `B`/`iB`-suffixed sizes, as `storage::parse_size` writes and reads
        # them: the module's validation must strip the suffix exactly like
        # the CLI does, and the definition carries the sizes as-is.
        gamma = {
          mem = "2048MB";
          disk = "8GiB";
          homeDisk = "512MiB";
        };
        # The nixos profile (built-in bundles of allowlist rules):
        # cache.nixos.org, channels.nixos.org, tarballs.nixos.org,
        # releases.nixos.org on port 443. Profiles render before
        # declared rules, so a declared rule always wins on overlap.
        nixed = {
          policy = {
            profiles.nixos = true;
            rules = [
              {
                kind = "domain";
                name = "example.com";
                scope = "exact";
                ports = "443";
              }
            ];
          };
        };
        # Runtime policy overlays allowed (ADR-0022's base ∪ overlay): the
        # definition carries `allowRuntimeOverlays = true`, and the base is
        # otherwise the declared deny-by-default.
        ovd.policy.allowRuntimeOverlays = true;
      };

      # Host-declared providers (ADR-0022): the full surface, an env
      # credential with a custom header, and the minimal no-auth shape.
      minnixsoda.providers = {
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
      "minnixsoda module-render: ${
        (lib.findFirst (a: !a.assertion) null (surfaceAssertions ++ badAssertions)).message
      }"
      ''
        machine.wait_for_unit("multi-user.target")

        with subtest("the definitions root holds exactly the rendered files"):
            listing = machine.succeed("find /etc/minnixsoda | sort")
            expected = "\n".join([
                "/etc/minnixsoda",
                "/etc/minnixsoda/providers",
                "/etc/minnixsoda/providers/local.toml",
                "/etc/minnixsoda/providers/mistral.toml",
                "/etc/minnixsoda/providers/vector.toml",
                "/etc/minnixsoda/vms",
                "/etc/minnixsoda/vms/agent",
                "/etc/minnixsoda/vms/agent/definition.toml",
                "/etc/minnixsoda/vms/agent/guest",
                "/etc/minnixsoda/vms/agent/guest/configuration.nix",
                "/etc/minnixsoda/vms/agent/guest/nixpkgs",
                "/etc/minnixsoda/vms/agent/policy.toml",
                "/etc/minnixsoda/vms/beta",
                "/etc/minnixsoda/vms/beta/definition.toml",
                "/etc/minnixsoda/vms/beta/guest",
                "/etc/minnixsoda/vms/beta/guest/configuration.nix",
                "/etc/minnixsoda/vms/beta/guest/nixpkgs",
                "/etc/minnixsoda/vms/beta/policy.toml",
                "/etc/minnixsoda/vms/gamma",
                "/etc/minnixsoda/vms/gamma/definition.toml",
                "/etc/minnixsoda/vms/gamma/guest",
                "/etc/minnixsoda/vms/gamma/guest/configuration.nix",
                "/etc/minnixsoda/vms/gamma/guest/nixpkgs",
                "/etc/minnixsoda/vms/gamma/policy.toml",
                "/etc/minnixsoda/vms/gwd",
                "/etc/minnixsoda/vms/gwd/definition.toml",
                "/etc/minnixsoda/vms/gwd/guest",
                "/etc/minnixsoda/vms/gwd/guest/configuration.nix",
                "/etc/minnixsoda/vms/gwd/guest/nixpkgs",
                "/etc/minnixsoda/vms/gwd/policy.toml",
                "/etc/minnixsoda/vms/nixed",
                "/etc/minnixsoda/vms/nixed/definition.toml",
                "/etc/minnixsoda/vms/nixed/guest",
                "/etc/minnixsoda/vms/nixed/guest/configuration.nix",
                "/etc/minnixsoda/vms/nixed/guest/nixpkgs",
                "/etc/minnixsoda/vms/nixed/policy.toml",
                "/etc/minnixsoda/vms/ovd",
                "/etc/minnixsoda/vms/ovd/definition.toml",
                "/etc/minnixsoda/vms/ovd/guest",
                "/etc/minnixsoda/vms/ovd/guest/configuration.nix",
                "/etc/minnixsoda/vms/ovd/guest/nixpkgs",
                "/etc/minnixsoda/vms/ovd/policy.toml",
            ]) + "\n"
            assert listing == expected, listing

        with subtest("definition.toml is byte-compatible with the CLI contract"):
            # The Rust side of the same contract:
            # crates/common/src/definition.rs, roundtrip_pins_the_file_contract.
            expected_agent = (
                'name = "agent"\n'
                'cpus = 12\n'
                'mem = "4G"\n'
                'disk = "8G"\n'
                'homeDisk = "1G"\n'
                'persist = "home"\n'
                'allowRuntimeOverlays = false\n'
            )
            assert machine.succeed(
                "cat /etc/minnixsoda/vms/agent/definition.toml") == expected_agent
            # Defaults render as `create` would record them; homeDisk is never
            # null (default 1G), so it renders explicitly — the CLI omits it and
            # applies the same default on read. An unset policy leaves
            # allowRuntimeOverlays at its false default.
            expected_beta = (
                'name = "beta"\n'
                'cpus = 2\n'
                'mem = "2048M"\n'
                'disk = "8G"\n'
                'homeDisk = "1G"\n'
                'persist = "full"\n'
                'allowRuntimeOverlays = false\n'
            )
            assert machine.succeed(
                "cat /etc/minnixsoda/vms/beta/definition.toml") == expected_beta
            # B/iB-suffixed sizes pass the module's validation and render
            # as-is — the very strings `storage::parse_size` accepts on the
            # CLI side of the contract (crates/common/src/storage.rs pins
            # `8GB`/`8GiB` == `8G`).
            expected_gamma = (
                'name = "gamma"\n'
                'cpus = 2\n'
                'mem = "2048MB"\n'
                'disk = "8GiB"\n'
                'homeDisk = "512MiB"\n'
                'persist = "full"\n'
                'allowRuntimeOverlays = false\n'
            )
            assert machine.succeed(
                "cat /etc/minnixsoda/vms/gamma/definition.toml") == expected_gamma
            # The overlay switch renders as the boolean the CLI's definition
            # contract pins (crates/common/src/definition.rs,
            # roundtrip_pins_the_file_contract).
            expected_ovd = (
                'name = "ovd"\n'
                'cpus = 2\n'
                'mem = "2048M"\n'
                'disk = "8G"\n'
                'homeDisk = "1G"\n'
                'persist = "full"\n'
                'allowRuntimeOverlays = true\n'
            )
            assert machine.succeed(
                "cat /etc/minnixsoda/vms/ovd/definition.toml") == expected_ovd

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
                "cat /etc/minnixsoda/providers/mistral.toml") == expected_mistral
            expected_vector = (
                'api = "openai"\n'
                'base_url = "https://vector.example/v1"\n'
                '\n'
                '[auth]\n'
                'header = "x-api-key"\n'
                'env = "VECTOR_KEY"\n'
            )
            assert machine.succeed(
                "cat /etc/minnixsoda/providers/vector.toml") == expected_vector
            # The minimal shape: no auth section at all.
            expected_local = (
                'api = "ollama"\n'
                'base_url = "http://127.0.0.1:11434"\n'
            )
            assert machine.succeed(
                "cat /etc/minnixsoda/providers/local.toml") == expected_local

        def check_policy(text, body):
            """Assert a rendered policy.toml: the provenance header and the
            body byte-exactly, the content-derived version as a number
            (its value is the hash of the body — pinned as a shape, not a
            constant)."""
            head, sep, rest = text.partition("version = ")
            assert sep, text
            assert head.startswith(
                "# minnixsoda egress policy for a VM declared in the host config"), text
            assert head.endswith("to a running VM.\n"), text
            version_line, nl, body_text = rest.partition("\n")
            assert nl and version_line.isdigit(), text
            assert int(version_line) < 2**32, text
            assert body_text == body, body_text

        with subtest("policy.toml is byte-compatible with VmPolicy"):
            # The Rust side of the same contract:
            # crates/common/src/policy.rs, parses_the_module_rendered_shape.
            # `kind` comes first (serde's internally-tagged layout), fields
            # follow in declaration order, `None`s are omitted, and a
            # `resolve`/`service` rule carries only what its kind takes.
            # agent's gateway is on with the rule also declared: exactly
            # one service rule renders — a declared one wins.
            expected_body = (
                '\n[[rules]]\n'
                'kind = "ip"\n'
                'cidr = "10.0.2.99"\n'
                'ports = "8099"\n'
                'proto = "tcp"\n'
                '\n[[rules]]\n'
                'kind = "domain"\n'
                'name = "api.anthropic.com"\n'
                'scope = "exact"\n'
                'ports = "443"\n'
                'proto = "tcp"\n'
                '\n[[rules]]\n'
                'kind = "resolve"\n'
                'name = "example.org"\n'
                'scope = "subdomains"\n'
                '\n[[rules]]\n'
                'kind = "service"\n'
                'name = "inference"\n'
                '\n[gateway]\n'
                'enabled = true\n'
                '\n[[blocklist]]\n'
                'kind = "ip"\n'
                'cidr = "10.0.2.99"\n'
                'ports = "8098"\n'
                '\n[[blocklist]]\n'
                'kind = "domain"\n'
                'name = "telemetry.example"\n'
                'scope = "subdomains"\n'
            )
            check_policy(
                machine.succeed("cat /etc/minnixsoda/vms/agent/policy.toml"),
                expected_body,
            )
            # A VM with no policy renders a declared deny-by-default — the
            # header and a version, nothing else, and no missing-file case
            # for the CLI to handle.
            check_policy(
                machine.succeed("cat /etc/minnixsoda/vms/beta/policy.toml"),
                "",
            )
            # The gateway half (ADR-0020/0022): `[gateway]` between the
            # rules and the blocklist — `VmPolicy`'s field order — with
            # `quota` written only when it is "unlimited", mirroring
            # `GatewayConfig`'s skip_serializing_if. The `service` rule is
            # the one `enable` rendered — policy.rules declares none. The
            # Rust side of the same contract:
            # parses_the_module_rendered_gateway_shape.
            expected_gwd_body = (
                '\n[[rules]]\n'
                'kind = "service"\n'
                'name = "inference"\n'
                '\n[gateway]\n'
                'enabled = true\n'
                'quota = "unlimited"\n'
                '\n[[models]]\n'
                'alias = "big"\n'
                'provider = "mistral"\n'
                'model = "mistral-large-latest"\n'
                'initial_quota = 1000000\n'
                '\n[[models]]\n'
                'alias = "raw"\n'
                'provider = "local"\n'
                'model = "llama3.2"\n'
                'quota = "unlimited"\n'
            )
            check_policy(
                machine.succeed("cat /etc/minnixsoda/vms/gwd/policy.toml"),
                expected_gwd_body,
            )
            # The nixos profile: built-in rules render before declared
            # rules, so the policy carries both — profile first, then
            # the VM's own rules.
            expected_nixed_body = (
                '\n[[rules]]\n'
                'kind = "domain"\n'
                'name = "cache.nixos.org"\n'
                'scope = "subdomains"\n'
                'ports = "443"\n'
                '\n[[rules]]\n'
                'kind = "domain"\n'
                'name = "channels.nixos.org"\n'
                'scope = "subdomains"\n'
                'ports = "443"\n'
                '\n[[rules]]\n'
                'kind = "domain"\n'
                'name = "tarballs.nixos.org"\n'
                'scope = "subdomains"\n'
                'ports = "443"\n'
                '\n[[rules]]\n'
                'kind = "domain"\n'
                'name = "releases.nixos.org"\n'
                'scope = "subdomains"\n'
                'ports = "443"\n'
                '\n[[rules]]\n'
                'kind = "domain"\n'
                'name = "example.com"\n'
                'scope = "exact"\n'
                'ports = "443"\n'
            )
            check_policy(
                machine.succeed("cat /etc/minnixsoda/vms/nixed/policy.toml"),
                expected_nixed_body,
            )

        with subtest("the guest configuration is generated from the definition"):
            conf = machine.succeed("cat /etc/minnixsoda/vms/agent/guest/configuration.nix")
            assert conf.startswith(
                "# Generated by the minnixsoda NixOS module"), conf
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
            conf = machine.succeed("cat /etc/minnixsoda/vms/beta/guest/configuration.nix")
            assert 'networking.hostName = "beta";' in conf, conf
            assert "environment.systemPackages = [ ];" in conf, conf
            assert "programs.git" not in conf, conf

        with subtest("everything is a symlink into the store"):
            # /etc/<path> → /etc/static/<path> → the store (NixOS's classic
            # indirection), so resolve the whole chain.
            for vm in ["agent", "beta", "gamma", "gwd", "nixed", "ovd"]:
                for f in ["definition.toml", "policy.toml", "guest/configuration.nix"]:
                    target = machine.succeed(
                        "readlink -f /etc/minnixsoda/vms/{}/{}".format(vm, f)).strip()
                    assert target.startswith("/nix/store/"), (vm, f, target)
            for vm in ["agent", "beta", "gamma", "gwd", "ovd"]:
                pin = machine.succeed(
                    "readlink -f /etc/minnixsoda/vms/{}/guest/nixpkgs".format(vm)).strip()
                assert pin.startswith("/nix/store/"), (vm, pin)
            for p in ["local", "mistral", "vector"]:
                target = machine.succeed(
                    "readlink -f /etc/minnixsoda/providers/{}.toml".format(p)).strip()
                assert target.startswith("/nix/store/"), (p, target)
            # The default pin is the host's own nixpkgs source (ADR-0022).
            assert machine.succeed(
                "readlink -f /etc/minnixsoda/vms/beta/guest/nixpkgs").strip() == "${nixpkgs.outPath}"
      '';
}
